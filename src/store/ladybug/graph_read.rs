use super::active_generation_of_source;
use super::active_generations_of;
use super::escape_ladybug_string;
use super::is_archived;
use super::is_mesh_conflicting;
use super::is_registry_row;
use super::is_retired_at;
use super::parse_metadata_or_warn;
use super::rows_by_id;
use super::LadybugStore;
use super::MemoriesForFileRequest;
use super::OntologyStore;
use super::RelatedRequest;
use super::RowResult;
use super::TaskStore;
use super::TaskSummaryRow;
use super::QUARANTINE_NAMESPACE;
use crate::traits::{GraphRead, VectorStore};
use crate::traits::{MemoryHit, MemoryPayload};
use anyhow::Result;
use async_trait::async_trait;
use lbug::Connection;
use serde_json::Value;
use std::collections::HashSet;

/// Whether an id is reachable under the active generation set: a
/// generation-scoped id is reachable only when its generation is active, while
/// a non-scoped id (a rule/fact/procedure id, or a pre-generation stub) is
/// always reachable.
pub(super) fn is_active_id(id: &str, active_gens: &std::collections::HashSet<u64>) -> bool {
    match crate::parser::ingest::split_scoped_id(id) {
        Some((_, generation_no, _)) => active_gens.contains(&generation_no),
        None => true,
    }
}

#[async_trait]
impl TaskStore for LadybugStore {
    async fn load_task_row(&self, namespace: &str, task_id: &str) -> Result<Option<MemoryPayload>> {
        self.get(namespace, task_id)
            .await
            .map(|opt| opt.map(|(_, payload)| payload))
    }

    async fn list_task_rows(&self, namespace: &str) -> Result<Vec<TaskSummaryRow>> {
        let rows = self.list(namespace, None, Some("task")).await?;
        Ok(rows
            .into_iter()
            .map(|r| TaskSummaryRow {
                id: r.id,
                payload: r.payload,
            })
            .collect())
    }

    async fn count_extracted_memories_for_task(
        &self,
        namespace: &str,
        task_id: &str,
    ) -> Result<usize> {
        // The id as it appears inside the stored metadata JSON text: the
        // engine narrows the scan to rows mentioning it, and the exact field
        // check below still decides. `list_metadata_containing` goes through
        // `list_rows_where`, so generation/dedup/active-row rules match `list`.
        let encoded = serde_json::to_string(task_id).map_err(|e| {
            anyhow::anyhow!(
                "could not encode task id '{}' for the metadata lookup: {}",
                task_id,
                e
            )
        })?;
        let rows = self.list_metadata_containing(namespace, &encoded).await?;
        let now = chrono::Utc::now().timestamp();
        Ok(rows
            .into_iter()
            .filter(|r| {
                r.id != task_id
                    && !is_retired_at(&r.payload.metadata, now)
                    && r.payload
                        .metadata
                        .get("extracted_from")
                        .and_then(|v| v.as_array())
                        .map(|arr| arr.iter().any(|t| t.as_str() == Some(task_id)))
                        .unwrap_or(false)
            })
            .count())
    }
}

#[async_trait]
impl OntologyStore for LadybugStore {
    async fn list_memories_by_types(
        &self,
        namespace: &str,
        memory_types: &[&str],
    ) -> Result<Vec<(String, MemoryPayload)>> {
        if memory_types.is_empty() {
            return Ok(Vec::new());
        }
        let allowed: std::collections::HashSet<&str> = memory_types.iter().copied().collect();
        let rows = self.list(namespace, None, None).await?;
        Ok(rows
            .into_iter()
            .filter(|r| allowed.contains(r.payload.memory_type.as_str()))
            .map(|r| (r.id, r.payload))
            .collect())
    }

    async fn get_memory_by_id(&self, namespace: &str, id: &str) -> Result<Option<MemoryPayload>> {
        self.get(namespace, id)
            .await
            .map(|opt| opt.map(|(_, payload)| payload))
    }

    async fn put_scoped_memory(
        &self,
        namespace: &str,
        id: &str,
        payload: &MemoryPayload,
    ) -> Result<()> {
        // A zero vector is a metadata-only pointer, not embedder output:
        // `upsert` detects it and records no producer identity.
        self.upsert(namespace, id, vec![0.0; self.dimensions], payload.clone())
            .await
            .map(|_| ())
    }
}

#[async_trait::async_trait]
impl GraphRead for LadybugStore {
    async fn memories_for_file(
        &self,
        request: MemoriesForFileRequest<'_>,
    ) -> Result<Vec<MemoryHit>> {
        let MemoriesForFileRequest {
            namespace,
            source,
            path,
            symbol,
            include_ancestors,
            memory_types,
            exclude_ids,
            limit,
        } = request;
        self.memories_for_file_forms(
            namespace,
            source,
            &[path.to_string()],
            symbol,
            include_ancestors,
            memory_types,
            exclude_ids,
            limit,
        )
        .await
        .map(|r| r.hits)
    }

    async fn related(
        &self,
        request: RelatedRequest<'_>,
    ) -> Result<crate::graph_read::related::RelatedResult> {
        let RelatedRequest {
            namespace,
            seed,
            relations,
            direction,
            max_hops,
            memory_types,
            limit,
            cursor,
            cross_namespace,
        } = request;
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(crate::graph_read::related::RelatedResult {
                nodes: Vec::new(),
                edges: Vec::new(),
                evidence: Vec::new(),
                total: 0,
                truncated: false,
                next_cursor: None,
            });
        }
        let namespace = namespace.to_string();
        let seed = seed.to_string();
        // Spec §6: `related` consumes the ontology's relation expansion — each
        // caller-named relation is widened through the subPropertyOf* chain,
        // direct subproperties, and inverses before the subgraph fetch, so
        // variant relations (e.g. a strict-governs subproperty) are present in
        // the fetched edges. No ontology loaded → caller relations pass
        // through unchanged.
        let mut expanded_set: std::collections::HashSet<String> = std::collections::HashSet::new();
        let relations: Vec<String> = if relations.is_empty() {
            relations.to_vec()
        } else {
            match self.ontology.load().get(namespace.as_str()).cloned() {
                Some(index) => {
                    let adapter = crate::rdf::reasoning::ReasoningAdapter::new();
                    let mut expanded: Vec<String> = Vec::new();
                    for rel in relations {
                        for r in adapter.expand_relations_for_search(&index, rel) {
                            expanded_set.insert(r.clone());
                            expanded.push(r);
                        }
                    }
                    expanded
                }
                None => relations.to_vec(),
            }
        };
        let memory_types = memory_types.to_vec();
        let max_hops = crate::graph_read::related::clamp_max_hops(max_hops);
        let limit = crate::graph_read::related::clamp_limit(limit);
        let policy = cross_namespace.clone();

        let ns = namespace.clone();
        let seed_c = seed.clone();
        let rels = relations.clone();

        let (nodes, edges, generation, resolved_seed_id) = self
            .with_conn(move |conn| {
                fetch_related_subgraph(conn, &ns, &seed_c, &rels, max_hops, &policy, &expanded_set)
            })
            .await?;

        Ok(crate::graph_read::related::graph_read_related(
            &resolved_seed_id,
            &nodes,
            &edges,
            &relations,
            direction,
            max_hops,
            &memory_types,
            limit,
            generation,
            cursor,
        ))
    }
}

impl LadybugStore {
    /// Resolve a caller-supplied file-path seed (expanded into every spelling
    /// it may be stored under) to exactly one active node id in `namespace`.
    /// Deterministic: form order first, then priority rank, then id lexical.
    pub async fn resolve_canonical_file_seed_id(
        &self,
        namespace: &str,
        forms: &[String],
    ) -> Result<Option<String>> {
        // `#8`: nothing in the recovery namespace resolves as a file seed.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(None);
        }
        let namespace = namespace.to_string();
        let forms = forms.to_vec();
        self.with_conn(move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);
            let active_gens = active_generations_of(conn, &namespace);
            let now = chrono::Utc::now().timestamp();

            let parse_meta = |raw: &str| -> Value { parse_metadata_or_warn(raw, "metadata") };

            let visible = |id: &str, metadata: &Value| -> bool {
                is_active_id(id, &active_gens)
                    && !is_archived(metadata)
                    && !is_retired_at(metadata, now)
                    && !is_mesh_conflicting(metadata)
                    && !crate::registry::is_registry_row(metadata)
            };

            let location_matches = |metadata: &Value, norm: &str| -> bool {
                if norm.is_empty() {
                    return false;
                }
                let matches_path = |p: &str| {
                    crate::parser::ingest::normalize_node_path(p) == norm
                };
                metadata
                    .get("relative_path")
                    .and_then(|v| v.as_str())
                    .map(matches_path)
                    .unwrap_or(false)
                    || metadata
                        .get("path")
                        .and_then(|v| v.as_str())
                        .map(matches_path)
                        .unwrap_or(false)
                    || metadata
                        .get("locations")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter().any(|loc| {
                                loc.get("path")
                                    .and_then(|v| v.as_str())
                                    .map(matches_path)
                                    .unwrap_or(false)
                            })
                        })
                        .unwrap_or(false)
            };

            for form in &forms {
                let norm = crate::parser::ingest::normalize_node_path(form);
                let mut rows: Vec<(String, String, Value)> = Vec::new();

                // (a) exact id / file:-prefixed id / location matches.
                let direct_q = format!(
                    "MATCH (m:Memory) WHERE m.namespace = '{ns}' AND (m.id = '{form}' OR m.id = '{norm}' OR m.id = 'file:{form}' OR m.id = 'file:{norm}' OR m.location = '{form}' OR m.location = '{norm}') RETURN m.id, m.memory_type, m.location, m.metadata",
                    ns = safe_ns,
                    form = escape_ladybug_string(form),
                    norm = escape_ladybug_string(&norm),
                );
                let result = conn.query(&direct_q)?;
                for row in result {
                    let row = row.row_result()?;
                    let id = format!("{}", row[0]);
                    let memory_type = format!("{}", row[1]);
                    let metadata = parse_meta(&format!("{}", row[3]));
                    rows.push((id, memory_type, metadata));
                }

                // (b) memories storing the path only in metadata (empty
                // `location` column): narrow the CONTAINS prefilter to rows
                // whose parsed metadata actually carries the normalized path.
                if !norm.is_empty() {
                    let meta_q = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{ns}' AND m.metadata CONTAINS '{norm}' RETURN m.id, m.memory_type, m.location, m.metadata",
                        ns = safe_ns,
                        norm = escape_ladybug_string(&norm),
                    );
                    let result = conn.query(&meta_q)?;
                    for row in result {
                        let row = row.row_result()?;
                        let id = format!("{}", row[0]);
                        let memory_type = format!("{}", row[1]);
                        let metadata = parse_meta(&format!("{}", row[3]));
                        if location_matches(&metadata, &norm) {
                            rows.push((id, memory_type, metadata));
                        }
                    }
                }

                let mut seen = std::collections::HashSet::new();
                let candidates: Vec<(String, u8)> = rows
                    .into_iter()
                    .filter(|(id, _, metadata)| visible(id, metadata))
                    .filter_map(|(id, memory_type, _)| {
                        if !seen.insert(id.clone()) {
                            return None;
                        }
                        let rank = if id.as_str() == form.as_str() || id.as_str() == norm.as_str() {
                            0
                        } else if memory_type == "file" {
                            1
                        } else if memory_type == "structural"
                            || id.as_str() == format!("file:{}", form).as_str()
                            || id.as_str() == format!("file:{}", norm).as_str()
                        {
                            2
                        } else if memory_type == "code_ast" || memory_type == "symbol" {
                            3
                        } else {
                            4
                        };
                        Some((id, rank))
                    })
                    .collect();

                if let Some((best, _)) = candidates
                    .into_iter()
                    .min_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
                {
                    return Ok(Some(best));
                }
            }
            Ok(None)
        })
        .await
    }
}

/// How many edge rows one traversal level may fetch (bounding the Cypher read;
/// the in-memory traversal applies the tighter `MAX_NODES`/`MAX_EDGES` budget).
pub(super) const RELATED_FETCH_LIMIT: usize = 500;

pub(super) fn related_links_query(
    link: &str,
    start: &str,
    ns_filter: &str,
    row_columns: &str,
    limit: usize,
) -> String {
    format!(
        "MATCH (a:Memory){link}(b:Memory) WHERE {start}{ns_filter} RETURN a.id, label(e), b.id, b.namespace, b.memory_type, e.valid_from, e.valid_to{row_columns} LIMIT {limit}"
    )
}

/// Fetch the bounded subgraph within `max_hops` of `seed`: the seed node plus
/// its neighbours out to the hop limit, each row-class-filtered (retired /
/// archived / mesh-conflicting / registry / superseded generation). Returns the
/// in-memory `NodeSpec`/`EdgeSpec` lists the pure traversal consumes, plus the
/// active generation the cursor fingerprint must match.
pub(super) fn fetch_related_subgraph(
    conn: &Connection,
    namespace: &str,
    seed: &str,
    relations: &[String],
    max_hops: usize,
    cross_namespace: &crate::graph_read::traversal::CrossNamespacePolicy,
    expanded_set: &std::collections::HashSet<String>,
) -> Result<(
    Vec<crate::graph_read::related::NodeSpec>,
    Vec<crate::graph_read::related::EdgeSpec>,
    u64,
    String,
)> {
    use crate::graph_read::related::{EdgeSpec, NodeSpec};

    // `#8`: quarantine rows are invisible to every ordinary graph read,
    // including a traversal rooted directly at the reserved namespace.
    if namespace == QUARANTINE_NAMESPACE {
        return Ok((Vec::new(), Vec::new(), 0, seed.to_string()));
    }

    let safe_ns = escape_ladybug_string(namespace);
    let now = chrono::Utc::now().timestamp();
    let active_gens = active_generations_of(conn, namespace);
    let generation = active_gens.iter().copied().max().unwrap_or(0);

    let allowed: std::collections::HashSet<&str> = if relations.is_empty() {
        crate::graph_read::related::DEFAULT_RELATIONS
            .iter()
            .copied()
            .collect()
    } else {
        relations
            .iter()
            .map(String::as_str)
            .filter(|r| {
                crate::graph_read::related::is_allowed_relation(r) || expanded_set.contains(*r)
            })
            .collect()
    };

    let to_node_spec =
        |id: String, memory_type: String, content: String, metadata: &Value| -> NodeSpec {
            let visible = is_active_id(&id, &active_gens)
                && !is_archived(metadata)
                && !is_retired_at(metadata, now)
                && !is_mesh_conflicting(metadata)
                && !crate::registry::is_registry_row(metadata);
            NodeSpec {
                id,
                memory_type,
                content,
                domain: metadata
                    .get("domain")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                freshness: metadata
                    .get("verification")
                    .and_then(|v| v.get("status"))
                    .and_then(|s| s.as_str())
                    .map(str::to_string),
                lifecycle: metadata
                    .get("superseded_by")
                    .and_then(|v| v.as_str())
                    .map(|_| "superseded".to_string()),
                visible,
            }
        };

    let mut nodes: std::collections::HashMap<String, NodeSpec> = std::collections::HashMap::new();
    let mut edges: Vec<EdgeSpec> = Vec::new();

    // Resolve the seed: an exact id first (memory/task/qualified id), then a
    // normalized path against `location` (file/symbol nodes).
    let mut seed_id: Option<String> = None;
    let exact_q = format!(
        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' RETURN m.id, m.memory_type, m.content, m.metadata",
        safe_ns,
        escape_ladybug_string(seed)
    );
    let mut rows = conn.query(&exact_q)?;
    if let Some(row) = rows.next().map(|r| r.row_result()).transpose()? {
        let id = format!("{}", row[0]);
        let memory_type = format!("{}", row[1]);
        let content = format!("{}", row[2]);
        let metadata_str = format!("{}", row[3]);
        let metadata: Value = parse_metadata_or_warn(&metadata_str, "metadata");
        seed_id = Some(id.clone());
        nodes.insert(
            id.clone(),
            to_node_spec(id, memory_type, content, &metadata),
        );
    }

    if seed_id.is_none() {
        let normalized = crate::parser::ingest::normalize_node_path(seed);
        let loc_q = format!(
            "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.location = '{}' RETURN m.id, m.memory_type, m.content, m.metadata ORDER BY m.memory_type ASC",
            safe_ns,
            escape_ladybug_string(&normalized)
        );
        let rows = conn.query(&loc_q)?;
        // Prefer the file node over a symbol over any other row.
        let mut candidate: Option<(String, String, String, Value)> = None;
        for row in rows {
            let row = row.row_result()?;
            let id = format!("{}", row[0]);
            let memory_type = format!("{}", row[1]);
            let content = format!("{}", row[2]);
            let metadata_str = format!("{}", row[3]);
            let metadata: Value = parse_metadata_or_warn(&metadata_str, "metadata");
            let prefer = match (
                candidate.as_ref().map(|c| c.1.as_str()),
                memory_type.as_str(),
            ) {
                (_, "file") => true,
                (Some("file"), _) => false,
                (Some("symbol"), "directory") => false,
                _ => candidate.is_none(),
            };
            if prefer || candidate.is_none() {
                candidate = Some((id, memory_type, content, metadata));
            }
        }
        if let Some((id, memory_type, content, metadata)) = candidate {
            seed_id = Some(id.clone());
            nodes.insert(
                id.clone(),
                to_node_spec(id, memory_type, content, &metadata),
            );
        }
    }

    let Some(seed_id) = seed_id else {
        return Ok((Vec::new(), Vec::new(), generation, seed.to_string()));
    };
    // The seed may have matched by `location`; pass the resolved node id on so
    // the pure traversal's `node_map.get(seed)` still finds its own root node.
    let resolved_seed_id = seed_id.clone();

    // BFS out to `max_hops`, fetching both orientations (the pure traversal
    // reapplies the direction allowlist). Only same-namespace neighbours are
    // ever read, so the traversal can never leak across namespaces.
    let mut frontier: Vec<String> = vec![seed_id.clone()];
    let mut seen: std::collections::HashSet<String> = [seed_id].into_iter().collect();

    for _hop in 0..max_hops {
        if frontier.is_empty() {
            break;
        }
        let id_list = frontier
            .iter()
            .map(|id| format!("'{}'", escape_ladybug_string(id)))
            .collect::<Vec<_>>()
            .join(", ");

        let mut next_frontier = Vec::new();

        // `#8`: a cross-namespace traversal may never walk into the recovery
        // namespace — its rows are not tenant data, even when their stored id
        // still begins with a tenant prefix.
        let ns_filter = if cross_namespace.allow_cross_namespace {
            format!(
                " AND (b.namespace IS NULL OR b.namespace <> '{}')",
                escape_ladybug_string(QUARANTINE_NAMESPACE)
            )
        } else {
            format!(" AND b.namespace = '{}'", safe_ns)
        };

        for (link, outgoing) in [("-[e]->", true), ("<-[e]-", false)] {
            let keyed = match frontier.as_slice() {
                [only] => links_by_key(conn, link, only, &ns_filter)?,
                _ => None,
            };
            let light = keyed.is_some();
            let found = match keyed {
                Some(found) => found,
                None => conn.query(&related_links_query(
                    link,
                    &format!("a.id IN [{id_list}]"),
                    &ns_filter,
                    ", b.content, b.metadata",
                    RELATED_FETCH_LIMIT,
                ))?,
            };
            let mut unread: Vec<String> = Vec::new();
            for row in found {
                let row = row.row_result()?;
                let frontier_id = format!("{}", row[0]);
                let relation = format!("{}", row[1]);
                let neighbor_id = format!("{}", row[2]);
                let neighbor_ns = format!("{}", row[3]);
                let valid_from = format!("{}", row[5]).parse::<i64>().unwrap_or(0);
                let valid_to = format!("{}", row[6]).parse::<i64>().unwrap_or(0);
                if !allowed.contains(relation.as_str()) {
                    continue;
                }
                // `#8`: skip a quarantined neighbour BEFORE reading its
                // namespace prefix. A quarantined row keeps its id, which may
                // still begin with `"alpha::"`, so `extract_namespace_prefix`
                // would read it as a tenant and let `is_allowed` admit it.
                if neighbor_ns == QUARANTINE_NAMESPACE {
                    continue;
                }
                let target_ns =
                    crate::graph_read::traversal::extract_namespace_prefix(&neighbor_id)
                        .unwrap_or(neighbor_ns.as_str());
                if !cross_namespace.is_allowed(namespace, target_ns) {
                    continue;
                }
                let (source, target) = if outgoing {
                    (frontier_id, neighbor_id.clone())
                } else {
                    (neighbor_id.clone(), frontier_id)
                };
                edges.push(EdgeSpec {
                    source,
                    relation,
                    target,
                    valid_from,
                    valid_to,
                });
                if !nodes.contains_key(&neighbor_id) {
                    if light {
                        unread.push(neighbor_id.clone());
                    } else {
                        let metadata = parse_metadata_or_warn(&format!("{}", row[8]), "metadata");
                        nodes.insert(
                            neighbor_id.clone(),
                            to_node_spec(
                                neighbor_id.clone(),
                                format!("{}", row[4]),
                                format!("{}", row[7]),
                                &metadata,
                            ),
                        );
                    }
                }
                if seen.insert(neighbor_id.clone()) {
                    next_frontier.push(neighbor_id);
                }
            }
            for (id, row) in rows_by_id(conn, None, unread.iter().map(String::as_str))? {
                nodes.insert(
                    id.clone(),
                    to_node_spec(id, row.memory_type, row.content, &row.metadata),
                );
            }
        }

        frontier = next_frontier;
    }

    let nodes: Vec<NodeSpec> = nodes.into_values().collect();
    Ok((nodes, edges, generation, resolved_seed_id))
}

impl LadybugStore {
    /// Hard budgets for `ast_neighborhood_for_file` so a high-fan-out governing
    /// rule or file node cannot produce an unbounded reply or hold the shared
    /// store connection lock while scanning thousands of neighbors.
    pub const MAX_RELATED_MEMORIES: usize = 20;
    pub const MAX_AST_COLLECTION_ITEMS: usize = 20;
    pub const MAX_NEIGHBORHOOD_QUERY_ROWS: usize = 64;
    pub const MAX_NEIGHBOR_CONTENT_CHARS: usize = 200;
    pub const MAX_NEIGHBOR_METADATA_BYTES: usize = 1024;
    pub const MAX_NEIGHBORHOOD_RESPONSE_BYTES: usize = 16 * 1024;

    fn truncate_neighbor_content(raw: &str) -> (String, bool) {
        let mut chars = raw.chars();
        let prefix: String = chars
            .by_ref()
            .take(Self::MAX_NEIGHBOR_CONTENT_CHARS)
            .collect();
        if chars.next().is_some() {
            (format!("{prefix}\u{2026}"), true)
        } else {
            (raw.to_string(), false)
        }
    }

    pub(super) fn bound_neighbor_metadata(meta: Value) -> (Value, bool) {
        if meta.is_null() {
            return (Value::Null, false);
        }
        let raw_len = serde_json::to_string(&meta).map(|s| s.len()).unwrap_or(0);
        if raw_len <= Self::MAX_NEIGHBOR_METADATA_BYTES {
            return (meta, false);
        }
        let mut compact = serde_json::Map::new();
        if let Some(obj) = meta.as_object() {
            for key in [
                "governs",
                "superseded_by",
                "symbol_name",
                "ast_kind",
                "eligibility",
                // Capability C: these drive the deterministic deprecation
                // banner and negative boundary on recall surfaces. Dropping
                // them on truncation would silently lose that presentation.
                "deprecation",
                "not_definition",
            ] {
                if let Some(val) = obj.get(key) {
                    compact.insert(key.to_string(), val.clone());
                }
            }
        }
        compact.insert("truncated".to_string(), Value::Bool(true));
        (Value::Object(compact), true)
    }

    /// Compact AST + related-memory neighborhood for a file, used by
    /// `neurostrata_memories_for_file` when `include_ast_edges` is true
    /// (Enhancement 4). Returns `(related_memories, ast_summary)`.
    ///
    /// `related_memories` are the 1-hop `DEPENDS_ON`/`RELATES_TO` neighbors
    /// (both directions) of the governing memories, plus `SUPERSEDES` targets
    /// named in `metadata.superseded_by`.
    ///
    /// `ast_summary` is `{ symbols, callers, callees, imports, importers,
    /// blast_radius_count, truncated, truncated_collections,
    /// related_memories_truncated }` for the file node at `path`.
    pub async fn ast_neighborhood_for_file(
        &self,
        namespace: &str,
        source: Option<&str>,
        path: &str,
        governing_ids: &[String],
    ) -> Result<(Vec<Value>, Value)> {
        // `#8`: the recovery namespace has no AST neighbourhood; return the
        // exact empty shape `ast_summary_for_file` produces.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok((
                Vec::new(),
                serde_json::json!({
                    "symbols": [],
                    "callers": [],
                    "callees": [],
                    "imports": [],
                    "importers": [],
                    "blast_radius_count": 0,
                    "truncated": false,
                    "truncated_collections": [],
                    "related_memories_truncated": false,
                }),
            ));
        }
        let namespace = namespace.to_string();
        let path = crate::parser::ingest::normalize_node_path(path);
        let governing_ids = governing_ids.to_vec();
        let source_str = source.map(|s| s.to_string());

        let ns = namespace.clone();
        let path_c = path.clone();
        let ids = governing_ids.clone();

        let (related_memories, ast_summary) = self
            .with_conn(move |conn| {
                let safe_ns = escape_ladybug_string(&ns);
                let now = chrono::Utc::now().timestamp();
                let active_gens: std::collections::HashSet<u64> = match &source_str {
                    Some(s) => {
                        let g = active_generation_of_source(conn, &ns, s);
                        if g > 0 {
                            [g].into_iter().collect()
                        } else {
                            std::collections::HashSet::new()
                        }
                    }
                    None => active_generations_of(conn, &ns),
                };
                let mut related: Vec<Value> = Vec::new();
                let mut seen: HashSet<String> = HashSet::new();
                let mut related_truncated = ids.len() > Self::MAX_RELATED_MEMORIES;
                let mut related_bytes: usize = 0;
                let related_byte_budget = Self::MAX_NEIGHBORHOOD_RESPONSE_BYTES / 2;

                if !ids.is_empty() {
                    let id_list = ids
                        .iter()
                        .take(Self::MAX_RELATED_MEMORIES)
                        .map(|id| format!("'{}'", escape_ladybug_string(id)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let row_limit = Self::MAX_NEIGHBORHOOD_QUERY_ROWS;

                    'rel_dirs: for (rel, direction) in [
                        ("DEPENDS_ON", "outgoing"),
                        ("DEPENDS_ON", "incoming"),
                        ("RELATES_TO", "outgoing"),
                        ("RELATES_TO", "incoming"),
                    ] {
                        let query = match direction {
                            "outgoing" => format!(
                                "MATCH (m:Memory)-[:{rel}]->(t:Memory) WHERE m.id IN [{id_list}] AND m.namespace = '{safe_ns}' AND t.namespace = '{safe_ns}' RETURN t.id, t.content, t.memory_type, t.metadata LIMIT {row_limit}"
                            ),
                            "incoming" => format!(
                                "MATCH (t:Memory)-[:{rel}]->(m:Memory) WHERE m.id IN [{id_list}] AND m.namespace = '{safe_ns}' AND t.namespace = '{safe_ns}' RETURN t.id, t.content, t.memory_type, t.metadata LIMIT {row_limit}"
                            ),
                            _ => unreachable!(),
                        };
                        let res = conn.query(&query)?;
                        let mut rows_seen = 0usize;
                        for row in res {
                            let row = row.row_result()?;
                            rows_seen += 1;
                            let id = Self::cell_string(&row[0]);
                            let metadata = Self::cell_metadata(&row[3]);
                            if !seen.contains(&id)
                                && is_active_id(&id, &active_gens)
                                && !is_registry_row(&metadata)
                                && !is_archived(&metadata)
                                && !is_retired_at(&metadata, now)
                                && !is_mesh_conflicting(&metadata)
                            {
                                if related.len() >= Self::MAX_RELATED_MEMORIES {
                                    related_truncated = true;
                                    break 'rel_dirs;
                                }
                                let (content, content_trunc) =
                                    Self::truncate_neighbor_content(&Self::cell_string(&row[1]));
                                let (bounded_meta, meta_trunc) =
                                    Self::bound_neighbor_metadata(metadata);
                                let mut entry = serde_json::json!({
                                    "id": id,
                                    "memory_type": Self::cell_string(&row[2]),
                                    "content": content,
                                    "relation": rel,
                                    "direction": direction,
                                    "metadata": bounded_meta,
                                });
                                if content_trunc || meta_trunc {
                                    entry["truncated"] = Value::Bool(true);
                                }
                                let entry_bytes =
                                    serde_json::to_string(&entry).map(|s| s.len()).unwrap_or(128);
                                if !related.is_empty()
                                    && related_bytes + entry_bytes > related_byte_budget
                                {
                                    related_truncated = true;
                                    break 'rel_dirs;
                                }
                                seen.insert(id);
                                related_bytes += entry_bytes;
                                related.push(entry);
                            }
                        }
                        if rows_seen >= row_limit {
                            related_truncated = true;
                        }
                    }

                    // SUPERSEDES: memories the governing memories were superseded by.
                    let query = format!(
                        "MATCH (m:Memory) WHERE m.id IN [{id_list}] AND m.namespace = '{safe_ns}' RETURN m.id, m.metadata LIMIT {row_limit}"
                    );
                    let res = conn.query(&query)?;
                    for row in res {
                        let row = row.row_result()?;
                        let id = Self::cell_string(&row[0]);
                        let metadata = Self::cell_metadata(&row[1]);
                        if let Some(by) = metadata
                            .get("superseded_by")
                            .and_then(|v| v.as_str())
                        {
                            if !by.is_empty()
                                && !crate::registry::is_registry_row(&metadata)
                                && is_active_id(by, &active_gens)
                                && !seen.contains(by)
                            {
                                let safe_by = escape_ladybug_string(by);
                                let target_q = format!(
                                    "MATCH (t:Memory) WHERE t.id = '{safe_by}' AND t.namespace = '{safe_ns}' RETURN t.id, t.content, t.memory_type, t.metadata LIMIT 1"
                                );
                                let mut tres = conn.query(&target_q)?;
                                if let Some(trow) = tres.next().map(|r| r.row_result()).transpose()? {
                                    let tid = Self::cell_string(&trow[0]);
                                    let tmeta = Self::cell_metadata(&trow[3]);
                                    if !is_archived(&tmeta)
                                        && !is_retired_at(&tmeta, now)
                                        && !is_mesh_conflicting(&tmeta)
                                        && !seen.contains(&tid)
                                    {
                                        if related.len() >= Self::MAX_RELATED_MEMORIES {
                                            related_truncated = true;
                                            break;
                                        }
                                        let (content, content_trunc) =
                                            Self::truncate_neighbor_content(&Self::cell_string(
                                                &trow[1],
                                            ));
                                        let (bounded_meta, meta_trunc) =
                                            Self::bound_neighbor_metadata(tmeta);
                                        let mut entry = serde_json::json!({
                                            "id": tid,
                                            "memory_type": Self::cell_string(&trow[2]),
                                            "content": content,
                                            "relation": "SUPERSEDES",
                                            "direction": "outgoing",
                                            "supersedes": id,
                                            "metadata": bounded_meta,
                                        });
                                        if content_trunc || meta_trunc {
                                            entry["truncated"] = Value::Bool(true);
                                        }
                                        let entry_bytes = serde_json::to_string(&entry)
                                            .map(|s| s.len())
                                            .unwrap_or(128);
                                        if !related.is_empty()
                                            && related_bytes + entry_bytes > related_byte_budget
                                        {
                                            related_truncated = true;
                                            break;
                                        }
                                        seen.insert(tid);
                                        related_bytes += entry_bytes;
                                        related.push(entry);
                                    }
                                }
                            }
                        }
                    }
                }

                let ast_byte_budget =
                    Self::MAX_NEIGHBORHOOD_RESPONSE_BYTES.saturating_sub(related_bytes);
                let ast_summary = Self::ast_summary_for_file(
                    conn,
                    &safe_ns,
                    &path_c,
                    &active_gens,
                    now,
                    related_truncated,
                    ast_byte_budget,
                )?;

                Ok((related, ast_summary))
            })
            .await?;

        Ok((related_memories, ast_summary))
    }

    /// Render one lbug row cell as a String, tolerating non-string cells.
    fn cell_string(value: &lbug::Value) -> String {
        match value {
            lbug::Value::String(s) => s.clone(),
            _ => format!("{}", value),
        }
    }

    /// Parse one lbug row cell holding a JSON metadata string into a `Value`.
    fn cell_metadata(value: &lbug::Value) -> Value {
        let raw = Self::cell_string(value);
        if raw.trim().is_empty() {
            return Value::Null;
        }
        match serde_json::from_str::<Value>(&raw) {
            Ok(v) if v.is_object() => v,
            Ok(_) => {
                tracing::warn!("metadata JSON is not an object; failing closed");
                crate::rebac::damaged_metadata_sentinel()
            }
            Err(e) => {
                tracing::warn!("failed to parse metadata JSON: {}", e);
                crate::rebac::damaged_metadata_sentinel()
            }
        }
    }

    /// Compact AST neighborhood for the file at `path`: its symbol nodes, the
    /// symbols that depend on it (callers) and it depends on (callees), its
    /// declared imports, the files that import it (importers), and the size of
    /// the combined blast radius.
    fn ast_summary_for_file(
        conn: &Connection,
        safe_ns: &str,
        path: &str,
        active_gens: &std::collections::HashSet<u64>,
        now: i64,
        related_truncated: bool,
        byte_budget: usize,
    ) -> Result<Value> {
        let safe_path = escape_ladybug_string(path);
        let row_limit = Self::MAX_NEIGHBORHOOD_QUERY_ROWS;
        let max_items = Self::MAX_AST_COLLECTION_ITEMS;
        let mut ast_bytes: usize = 0;
        let mut ast_truncated = false;
        let mut truncated_collections: Vec<&'static str> = Vec::new();
        let mark_collection_truncated =
            |name: &'static str, flag: &mut bool, cols: &mut Vec<&'static str>| {
                *flag = true;
                if !cols.contains(&name) {
                    cols.push(name);
                }
            };

        // Helper closure for visibility filtering
        let is_visible = |id: &str, meta: &Value| -> bool {
            is_active_id(id, active_gens)
                && !crate::registry::is_registry_row(meta)
                && !is_archived(meta)
                && !is_retired_at(meta, now)
                && !is_mesh_conflicting(meta)
        };

        // Symbol nodes of the file: symbol locations are `path#kind:name@hash`.
        let mut symbols: Vec<Value> = Vec::new();
        let mut symbol_ids: HashSet<String> = HashSet::new();
        {
            let symbol_query = format!(
                "MATCH (s:Memory) WHERE s.namespace = '{safe_ns}' AND (s.location = '{safe_path}' OR s.location STARTS WITH '{safe_path}#') RETURN s.id, s.content, s.memory_type, s.location, s.metadata LIMIT {row_limit}"
            );
            let res = conn.query(&symbol_query)?;
            let mut rows_seen = 0usize;
            for row in res {
                let row = row.row_result()?;
                rows_seen += 1;
                let id = Self::cell_string(&row[0]);
                let raw_content = Self::cell_string(&row[1]);
                let memory_type = Self::cell_string(&row[2]);
                let loc = Self::cell_string(&row[3]);
                let meta = Self::cell_metadata(&row[4]);
                if !is_visible(&id, &meta) {
                    continue;
                }
                let logical = crate::parser::ingest::logical_path_of(&id);
                let is_symbol_node = loc.starts_with(&format!("{path}#"))
                    || logical.starts_with(&format!("{path}#"))
                    || (loc == path
                        && (memory_type == "symbol"
                            || meta.get("symbol_name").is_some()
                            || meta.get("ast_kind").is_some()));

                if is_symbol_node && !symbol_ids.contains(&id) {
                    if symbols.len() >= max_items {
                        mark_collection_truncated(
                            "symbols",
                            &mut ast_truncated,
                            &mut truncated_collections,
                        );
                        break;
                    }
                    let (content, content_trunc) = Self::truncate_neighbor_content(&raw_content);
                    let mut entry = serde_json::json!({
                        "id": id,
                        "memory_type": memory_type,
                        "content": content,
                    });
                    if content_trunc {
                        entry["truncated"] = Value::Bool(true);
                    }
                    let entry_bytes = serde_json::to_string(&entry).map(|s| s.len()).unwrap_or(64);
                    if !symbols.is_empty() && ast_bytes + entry_bytes > byte_budget {
                        mark_collection_truncated(
                            "symbols",
                            &mut ast_truncated,
                            &mut truncated_collections,
                        );
                        break;
                    }
                    symbol_ids.insert(id);
                    ast_bytes += entry_bytes;
                    symbols.push(entry);
                }
            }
            if rows_seen >= row_limit {
                mark_collection_truncated(
                    "symbols",
                    &mut ast_truncated,
                    &mut truncated_collections,
                );
            }
        }

        // The file node itself: carries `metadata.imports`.
        let mut imports: Vec<Value> = Vec::new();
        let mut importers: Vec<Value> = Vec::new();
        let mut file_ids: Vec<String> = Vec::new();
        {
            let file_query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.location = '{safe_path}' RETURN m.id, m.metadata LIMIT {row_limit}"
            );
            let res = conn.query(&file_query)?;
            for row in res {
                let row = row.row_result()?;
                let id = Self::cell_string(&row[0]);
                let meta = Self::cell_metadata(&row[1]);
                if !is_visible(&id, &meta) || symbol_ids.contains(&id) {
                    continue;
                }
                if file_ids.len() < max_items {
                    file_ids.push(id);
                }
                if let Some(arr) = meta.get("imports").and_then(|v| v.as_array()) {
                    for entry in arr {
                        if imports.len() >= max_items {
                            mark_collection_truncated(
                                "imports",
                                &mut ast_truncated,
                                &mut truncated_collections,
                            );
                            break;
                        }
                        let item = serde_json::json!({ "path": entry });
                        let item_bytes =
                            serde_json::to_string(&item).map(|s| s.len()).unwrap_or(32);
                        if !imports.is_empty() && ast_bytes + item_bytes > byte_budget {
                            mark_collection_truncated(
                                "imports",
                                &mut ast_truncated,
                                &mut truncated_collections,
                            );
                            break;
                        }
                        ast_bytes += item_bytes;
                        imports.push(item);
                    }
                }
            }
        }
        let _file_ids = file_ids.clone(); // reserved for caller-side filtering; kept for symmetry

        // Callers / callees: DEPENDS_ON edges incident to the file's symbols.
        let mut callers: Vec<Value> = Vec::new();
        let mut callees: Vec<Value> = Vec::new();
        let mut caller_ids: HashSet<String> = HashSet::new();
        let mut callee_ids: HashSet<String> = HashSet::new();
        let mut importer_ids: HashSet<String> = HashSet::new();
        if !symbol_ids.is_empty() {
            let sym_list = symbol_ids
                .iter()
                .take(max_items)
                .map(|id| format!("'{}'", escape_ladybug_string(id)))
                .collect::<Vec<_>>()
                .join(", ");
            // Callee: a file symbol DEPENDS_ON it.
            {
                let callee_query = format!(
                    "MATCH (s:Memory)-[:DEPENDS_ON]->(t:Memory) WHERE s.id IN [{sym_list}] AND t.namespace = '{safe_ns}' RETURN t.id, t.content, t.memory_type, t.metadata LIMIT {row_limit}"
                );
                let res = conn.query(&callee_query)?;
                let mut rows_seen = 0usize;
                for row in res {
                    let row = row.row_result()?;
                    rows_seen += 1;
                    let id = Self::cell_string(&row[0]);
                    let meta = Self::cell_metadata(&row[3]);
                    if is_visible(&id, &meta) && !callee_ids.contains(&id) {
                        if callees.len() >= max_items {
                            mark_collection_truncated(
                                "callees",
                                &mut ast_truncated,
                                &mut truncated_collections,
                            );
                            break;
                        }
                        let (content, content_trunc) =
                            Self::truncate_neighbor_content(&Self::cell_string(&row[1]));
                        let mut entry = serde_json::json!({
                            "id": id,
                            "memory_type": Self::cell_string(&row[2]),
                            "content": content,
                        });
                        if content_trunc {
                            entry["truncated"] = Value::Bool(true);
                        }
                        let entry_bytes =
                            serde_json::to_string(&entry).map(|s| s.len()).unwrap_or(64);
                        if !callees.is_empty() && ast_bytes + entry_bytes > byte_budget {
                            mark_collection_truncated(
                                "callees",
                                &mut ast_truncated,
                                &mut truncated_collections,
                            );
                            break;
                        }
                        callee_ids.insert(id);
                        ast_bytes += entry_bytes;
                        callees.push(entry);
                    }
                }
                if rows_seen >= row_limit {
                    mark_collection_truncated(
                        "callees",
                        &mut ast_truncated,
                        &mut truncated_collections,
                    );
                }
            }
            // Caller: something DEPENDS_ON a file symbol.
            {
                let caller_query = format!(
                    "MATCH (c:Memory)-[:DEPENDS_ON]->(s:Memory) WHERE s.id IN [{sym_list}] AND c.namespace = '{safe_ns}' RETURN c.id, c.content, c.memory_type, c.metadata LIMIT {row_limit}"
                );
                let res = conn.query(&caller_query)?;
                let mut rows_seen = 0usize;
                for row in res {
                    let row = row.row_result()?;
                    rows_seen += 1;
                    let id = Self::cell_string(&row[0]);
                    let meta = Self::cell_metadata(&row[3]);
                    if is_visible(&id, &meta) && !caller_ids.contains(&id) {
                        if callers.len() >= max_items {
                            mark_collection_truncated(
                                "callers",
                                &mut ast_truncated,
                                &mut truncated_collections,
                            );
                            break;
                        }
                        let (content, content_trunc) =
                            Self::truncate_neighbor_content(&Self::cell_string(&row[1]));
                        let mut entry = serde_json::json!({
                            "id": id,
                            "memory_type": Self::cell_string(&row[2]),
                            "content": content,
                        });
                        if content_trunc {
                            entry["truncated"] = Value::Bool(true);
                        }
                        let entry_bytes =
                            serde_json::to_string(&entry).map(|s| s.len()).unwrap_or(64);
                        if !callers.is_empty() && ast_bytes + entry_bytes > byte_budget {
                            mark_collection_truncated(
                                "callers",
                                &mut ast_truncated,
                                &mut truncated_collections,
                            );
                            break;
                        }
                        caller_ids.insert(id);
                        ast_bytes += entry_bytes;
                        callers.push(entry);
                    }
                }
                if rows_seen >= row_limit {
                    mark_collection_truncated(
                        "callers",
                        &mut ast_truncated,
                        &mut truncated_collections,
                    );
                }
            }
        }

        // Importers: other file nodes whose metadata.imports names this path.
        let found_edge_importers = !file_ids.is_empty();
        if found_edge_importers {
            let file_list = file_ids
                .iter()
                .take(max_items)
                .map(|id| format!("'{}'", escape_ladybug_string(id)))
                .collect::<Vec<_>>()
                .join(", ");
            let edge_importer_query = format!(
                "MATCH (m:Memory)-[:DEPENDS_ON]->(f:Memory) WHERE f.id IN [{file_list}] AND m.namespace = '{safe_ns}' RETURN m.id, m.location, m.memory_type, m.metadata LIMIT {row_limit}"
            );
            let res = conn.query(&edge_importer_query)?;
            let mut rows_seen = 0usize;
            for row in res {
                let row = row.row_result()?;
                rows_seen += 1;
                let id = Self::cell_string(&row[0]);
                let meta = Self::cell_metadata(&row[3]);
                if !is_visible(&id, &meta) {
                    continue;
                }
                let location = Self::cell_string(&row[1]);
                if location == path {
                    continue; // the file itself is not its own importer
                }
                let m_type = Self::cell_string(&row[2]);
                if (m_type == "file" || meta.get("imports").is_some())
                    && !importer_ids.contains(&id)
                {
                    if importers.len() >= max_items {
                        mark_collection_truncated(
                            "importers",
                            &mut ast_truncated,
                            &mut truncated_collections,
                        );
                        break;
                    }
                    let entry = serde_json::json!({
                        "id": id,
                        "memory_type": m_type,
                        "content": location,
                        "path": location,
                    });
                    let entry_bytes = serde_json::to_string(&entry).map(|s| s.len()).unwrap_or(64);
                    if !importers.is_empty() && ast_bytes + entry_bytes > byte_budget {
                        mark_collection_truncated(
                            "importers",
                            &mut ast_truncated,
                            &mut truncated_collections,
                        );
                        break;
                    }
                    importer_ids.insert(id);
                    ast_bytes += entry_bytes;
                    importers.push(entry);
                }
            }
            if rows_seen >= row_limit {
                mark_collection_truncated(
                    "importers",
                    &mut ast_truncated,
                    &mut truncated_collections,
                );
            }
        }
        if importers.is_empty() {
            let fallback_importer_query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.metadata CONTAINS '{safe_path}' RETURN m.id, m.location, m.memory_type, m.metadata LIMIT {row_limit}"
            );
            let res = conn.query(&fallback_importer_query)?;
            let mut rows_seen = 0usize;
            for row in res {
                let row = row.row_result()?;
                rows_seen += 1;
                let id = Self::cell_string(&row[0]);
                let meta = Self::cell_metadata(&row[3]);
                if !is_visible(&id, &meta) {
                    continue;
                }
                let location = Self::cell_string(&row[1]);
                if location == path {
                    continue; // the file itself is not its own importer
                }
                if meta
                    .get("imports")
                    .and_then(|v| v.as_array())
                    .is_some_and(|arr| arr.iter().any(|e| e.as_str() == Some(path)))
                    && !importer_ids.contains(&id)
                {
                    if importers.len() >= max_items {
                        mark_collection_truncated(
                            "importers",
                            &mut ast_truncated,
                            &mut truncated_collections,
                        );
                        break;
                    }
                    let entry = serde_json::json!({
                        "id": id,
                        "memory_type": Self::cell_string(&row[2]),
                        "content": location,
                        "path": location,
                    });
                    let entry_bytes = serde_json::to_string(&entry).map(|s| s.len()).unwrap_or(64);
                    if !importers.is_empty() && ast_bytes + entry_bytes > byte_budget {
                        mark_collection_truncated(
                            "importers",
                            &mut ast_truncated,
                            &mut truncated_collections,
                        );
                        break;
                    }
                    importer_ids.insert(id);
                    ast_bytes += entry_bytes;
                    importers.push(entry);
                }
            }
            if rows_seen >= row_limit {
                mark_collection_truncated(
                    "importers",
                    &mut ast_truncated,
                    &mut truncated_collections,
                );
            }
        }

        let blast_radius_count =
            symbols.len() + callers.len() + callees.len() + imports.len() + importers.len();

        Ok(serde_json::json!({
            "symbols": symbols,
            "callers": callers,
            "callees": callees,
            "imports": imports,
            "importers": importers,
            "blast_radius_count": blast_radius_count,
            "truncated": ast_truncated,
            "truncated_collections": truncated_collections,
            "related_memories_truncated": related_truncated,
        }))
    }
}

/// The links of one row without the text of its neighbors. One start row is an
/// index lookup; an `IN` list scans the table. `None` when there are more links
/// than the limit: then the list decides which are kept, as it does for several
/// start rows, because another plan would keep other links.
pub(super) fn links_by_key<'a>(
    conn: &'a Connection,
    link: &str,
    start: &str,
    ns_filter: &str,
) -> Result<Option<lbug::QueryResult<'a>>> {
    let start = format!("a.id = '{}'", escape_ladybug_string(start));
    let limit = RELATED_FETCH_LIMIT + 1;
    let found = conn.query(&related_links_query(link, &start, ns_filter, "", limit))?;
    Ok((found.get_num_tuples() as usize <= RELATED_FETCH_LIMIT).then_some(found))
}
