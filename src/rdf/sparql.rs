//! SPARQL 1.1/1.2 query engine over NeuroStrata RDF projections.
//!
//! Implements `neurostrata_sparql_query` MCP tool using Oxigraph stack:
//! - spargebra: parse SPARQL 1.1/1.2 queries
//! - spareval: evaluate prepared queries with custom functions
//! - sparesults: serialize results (JSON/CSV/TSV)
//! - oxrdf: in-memory dataset from namespace projection (live LadybugDB)
//!
//! See docs/superpowers/specs/2026-10-27-sparql-query-engine-design.md for detailed spec.

use oxrdf::{Dataset, Variable};
use sparesults::{QueryResultsFormat, QueryResultsSerializer};
use spareval::QueryEvaluator;
use spargebra::SparqlParser;

use crate::parser::ingest::split_scoped_id;
use crate::store::ladybug::{checked_generations_by_source_of, is_retired_at};
use std::collections::HashMap;

/// Configuration for SPARQL query execution.
#[derive(Debug, Clone)]
pub struct SparqlConfig {
    pub timeout_ms: u64,
    pub max_solutions: usize,
    pub max_dataset_quads: usize,
    pub max_algebra_nodes: usize,
}

impl Default for SparqlConfig {
    fn default() -> Self {
        Self {
            timeout_ms: 250,
            max_solutions: 1000,
            max_dataset_quads: 250000,
            max_algebra_nodes: 1000,
        }
    }
}

/// Escape a string for safe use in LadybugDB Cypher queries.
/// Test-only helper: production queries go through spargebra, not string
/// interpolation into Cypher.
#[cfg(test)]
fn escape_ladybug_string(s: &str) -> String {
    s.replace("\\", "\\\\").replace("'", "\\'")
}

/// Create a SparqlParser with all 9 pre-registered prefixes from spec §6.
pub fn parser_with_prefixes() -> SparqlParser {
    SparqlParser::new()
        .with_prefix("ns", "urn:neurostrata:ns#")
        .unwrap()
        .with_prefix("mem", "urn:neurostrata:memory:")
        .unwrap()
        .with_prefix("class", "urn:neurostrata:class:")
        .unwrap()
        .with_prefix("dom", "urn:neurostrata:domain:")
        .unwrap()
        .with_prefix("rdf", "http://www.w3.org/1999/02/22-rdf-syntax-ns#")
        .unwrap()
        .with_prefix("rdfs", "http://www.w3.org/2000/01/rdf-schema#")
        .unwrap()
        .with_prefix("owl", "http://www.w3.org/2002/07/owl#")
        .unwrap()
        .with_prefix("skos", "http://www.w3.org/2004/02/skos/core#")
        .unwrap()
        .with_prefix("xsd", "http://www.w3.org/2001/XMLSchema#")
        .unwrap()
}

fn is_archived(metadata: &serde_json::Value) -> bool {
    metadata
        .get("archived")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn is_mesh_conflicting(metadata: &serde_json::Value) -> bool {
    crate::synaptic_mesh::conflict::is_conflicting_metadata(metadata)
}

/// Compute memory salience score per spec §5.3 / custom function definition.
pub fn compute_memory_salience(metadata: &serde_json::Value, now: i64) -> f64 {
    if is_archived(metadata) || is_retired_at(metadata, now) || is_mesh_conflicting(metadata) {
        return 0.0;
    }
    let access_count = metadata
        .get("access_count")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as f64;
    let access_term = (1.0 + access_count).ln() * 0.1;
    let feedback = metadata
        .get("feedback_score")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0)
        .clamp(-1.0, 1.0)
        * 0.05;
    let neural_gain = metadata
        .get("neural_gain")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0)
        .clamp(0.0, 10.0);
    ((1.0 + access_term + feedback) * neural_gain).max(0.0)
}

/// Async projection with metadata mapping (for custom functions), built as
/// `admin`, which reads every row.
pub async fn project_sparql_dataset_with_meta_async(
    namespace: &str,
    include_retired: bool,
    include_archived: bool,
    store: &crate::store::ladybug::LadybugStore,
) -> Result<
    (
        Dataset,
        std::collections::HashMap<String, serde_json::Value>,
    ),
    String,
> {
    project_sparql_dataset_for_principal_async(
        namespace,
        include_retired,
        include_archived,
        "admin",
        store,
    )
    .await
}

/// Async projection with metadata mapping, holding only the rows `principal`
/// may read (`rebac::can_read_memory`).
pub async fn project_sparql_dataset_for_principal_async(
    namespace: &str,
    include_retired: bool,
    include_archived: bool,
    principal: &str,
    store: &crate::store::ladybug::LadybugStore,
) -> Result<
    (
        Dataset,
        std::collections::HashMap<String, serde_json::Value>,
    ),
    String,
> {
    let mut dataset = Dataset::new();
    let mut meta_map = std::collections::HashMap::new();

    // Active generations per source for this namespace, used to filter
    // superseded ingest-generation rows and deduplicate by bare_id.
    // `with_conn` requires a 'static closure, so the namespace is copied in.
    let ns_owned = namespace.to_string();
    let (by_source, active_set, _max_code_gen) = store
        .with_conn(move |conn| checked_generations_by_source_of(conn, &ns_owned))
        .await
        .map_err(|e| format!("Failed to read active generations for '{namespace}': {e}"))?;

    let memories = store
        .list_memories(namespace, None, None)
        .await
        .map_err(|e| format!("Failed to load memories for SPARQL dataset: {e}"))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    // A memory is active here when it clears every row-level filter: active
    // generation, not mesh-conflicting, not a registry row, and not retired or
    // archived unless the caller asked for those. The read check comes after
    // the newest version of each row is picked (older twin versions stay when
    // include_retired asks for them), so a restricted newest version never
    // lets an older one through.
    let passes = |m: &crate::traits::SearchResult| -> bool {
        crate::store::ladybug::is_active_scoped_row(
            &m.id,
            namespace,
            &m.payload.memory_type,
            &m.payload.metadata,
            &by_source,
            &active_set,
            _max_code_gen,
        )
        .is_some()
            && (include_retired || !is_retired_at(&m.payload.metadata, now))
            && (include_archived || !is_archived(&m.payload.metadata))
            && !is_mesh_conflicting(&m.payload.metadata)
            && !crate::registry::is_registry_row(&m.payload.metadata)
    };

    // Best active generation per bare_id among passing rows (dedup key: keep
    // the highest generation for each logical id).
    let mut best_by_bare: HashMap<String, u64> = HashMap::new();
    for m in &memories {
        if !passes(m) {
            continue;
        }
        if let Some((_, gen, bare)) = split_scoped_id(&m.id) {
            best_by_bare
                .entry(bare.to_string())
                .and_modify(|g| {
                    if gen > *g {
                        *g = gen;
                    }
                })
                .or_insert(gen);
        }
    }

    // Best active version per twin_id among passing digital_twin rows when
    // retired versions are excluded, so SPARQL queries over active twins only
    // match the latest version per twin_id.
    let mut best_twin_row_by_twin_id: HashMap<String, (u64, String)> = HashMap::new();
    if !include_retired {
        for m in &memories {
            if !passes(m) || m.payload.memory_type != "digital_twin" {
                continue;
            }
            if let Some(dt) = m
                .payload
                .metadata
                .get("digital_twin")
                .or_else(|| m.payload.metadata.get("twin"))
                .and_then(|v| v.as_object())
            {
                if let Some(tid) = dt
                    .get("id")
                    .or_else(|| dt.get("twin_id"))
                    .and_then(|v| v.as_str())
                {
                    let ver = dt.get("version").and_then(|v| v.as_u64()).unwrap_or(1);
                    let entry = best_twin_row_by_twin_id
                        .entry(tid.to_string())
                        .or_insert_with(|| (ver, m.id.clone()));
                    if ver >= entry.0 {
                        *entry = (ver, m.id.clone());
                    }
                }
            }
        }
    }

    // Keep each passing row that is either unscoped or the highest-generation
    // version of its bare_id (and latest twin version when !include_retired).
    let mut kept_memories: Vec<&crate::traits::SearchResult> = Vec::new();
    for m in &memories {
        if !passes(m) {
            continue;
        }
        if !include_retired && m.payload.memory_type == "digital_twin" {
            if let Some(dt) = m
                .payload
                .metadata
                .get("digital_twin")
                .or_else(|| m.payload.metadata.get("twin"))
                .and_then(|v| v.as_object())
            {
                if let Some(tid) = dt
                    .get("id")
                    .or_else(|| dt.get("twin_id"))
                    .and_then(|v| v.as_str())
                {
                    if let Some((_, best_id)) = best_twin_row_by_twin_id.get(tid) {
                        if best_id != &m.id {
                            continue;
                        }
                    }
                }
            }
        }
        match split_scoped_id(&m.id) {
            Some((_, gen, bare)) => {
                if best_by_bare.get(&bare).is_some_and(|&g| gen == g) {
                    kept_memories.push(m);
                }
            }
            None => kept_memories.push(m),
        }
    }

    // The taxonomy view applies the read check itself and needs every active
    // concept to know which ones are restricted.
    let active_memories = kept_memories.clone();
    kept_memories.retain(|m| {
        crate::rebac::can_read_memory(principal, &m.payload.user_id, &m.payload.metadata)
    });
    let kept_rows: Vec<(String, crate::traits::MemoryPayload)> = kept_memories
        .iter()
        .map(|m| (m.id.clone(), m.payload.clone()))
        .collect();
    let twin_schemas = crate::digital_twin::collect_twin_schemas_from_rows(&kept_rows);
    let has_concepts = kept_rows.iter().any(|(_, p)| p.memory_type == "concept");
    let edges = if !twin_schemas.is_empty() || has_concepts {
        store
            .list_edges(namespace)
            .await
            .map_err(|e| format!("failed to list edges in '{namespace}': {e}"))?
    } else {
        Vec::new()
    };
    let tax_view = if has_concepts {
        // When the caller reads every active row, the readable rows are the
        // active rows; copy them only when some were left out.
        let active_rows: Option<Vec<(String, crate::traits::MemoryPayload)>> =
            (active_memories.len() != kept_rows.len()).then(|| {
                active_memories
                    .iter()
                    .map(|m| (m.id.clone(), m.payload.clone()))
                    .collect()
            });
        Some(crate::rdf::taxonomy::build_principal_taxonomy_view(
            active_rows.as_deref().unwrap_or(&kept_rows),
            &edges,
            principal,
        ))
    } else {
        None
    };

    for m in kept_memories {
        let payload = m.payload.clone();
        meta_map.insert(
            format!("urn:neurostrata:memory:{}", m.id),
            m.payload.metadata.clone(),
        );
        meta_map.insert(m.id.clone(), m.payload.metadata.clone());

        let mut qs = crate::rdf::projection::memory_to_quads(
            &m.id,
            &payload,
            namespace,
            crate::rdf::types::Tier::Domain,
            0,
        );
        if !twin_schemas.is_empty() && payload.memory_type == "digital_twin" {
            let extra = crate::rdf::projection::twin_schema_and_reducer_quads_for_row(
                &m.id,
                &payload,
                &crate::rdf::projection::TwinProjectionContext {
                    namespace,
                    tier: crate::rdf::types::Tier::Domain,
                    generation: 0,
                    schemas: &twin_schemas,
                    rows: &kept_rows,
                    edges: &edges,
                },
            );
            for eq in extra {
                if !qs.contains(&eq) {
                    qs.push(eq);
                }
            }
        }
        if let Some(ref view) = tax_view {
            if payload.memory_type == "concept" {
                crate::rdf::projection::reconcile_concept_quads_with_view(
                    &m.id,
                    &payload,
                    namespace,
                    crate::rdf::types::Tier::Domain,
                    0,
                    view,
                    &mut qs,
                );
            }
        }
        for q in qs {
            dataset.insert(&q);
            // Default-graph union semantics are handled by
            // `set_default_graph_as_union()` on the prepared query
            // (see execute_sparql_query_with_config); quads live only
            // in their named graph here.
        }
    }

    Ok((dataset, meta_map))
}

/// Project the merged Copy-on-Write dataset for a counterfactual `ScenarioOverlay`
/// (`neurostrata_scenario`), combining active live LadybugDB rows with the
/// scenario's `staged_retirements`, `staged_upserts`, and `staged_edges`.
pub async fn project_scenario_sparql_dataset_async(
    namespace: &str,
    scenario_id: &str,
    store: &crate::store::ladybug::LadybugStore,
) -> Result<
    (
        Dataset,
        std::collections::HashMap<String, serde_json::Value>,
    ),
    String,
> {
    let now_ts = chrono::Utc::now().timestamp();
    let scenario = store.scenarios().get(namespace, scenario_id, now_ts)?;
    let (merged_rows, merged_edges) = crate::rdf::scenario::collect_merged_scenario_rows_and_edges(
        store, namespace, &scenario, now_ts,
    )
    .await?;

    let mut dataset = Dataset::new();
    let mut meta_map = std::collections::HashMap::new();
    let twin_schemas = crate::digital_twin::collect_twin_schemas_from_rows(&merged_rows);
    let has_concepts = merged_rows.iter().any(|(_, p)| p.memory_type == "concept");
    let prov_edges: Vec<(
        String,
        String,
        String,
        Option<crate::rdf::types::EdgeProvenance>,
    )> = merged_edges
        .iter()
        .map(|(s, r, t, _w)| (s.clone(), r.clone(), t.clone(), None))
        .collect();
    let tax_view = if has_concepts {
        Some(crate::rdf::taxonomy::build_principal_taxonomy_view(
            &merged_rows,
            &prov_edges,
            "admin",
        ))
    } else {
        None
    };

    for (id, payload) in &merged_rows {
        meta_map.insert(
            format!("urn:neurostrata:memory:{id}"),
            payload.metadata.clone(),
        );
        meta_map.insert(id.clone(), payload.metadata.clone());

        let mut qs = crate::rdf::projection::memory_to_quads(
            id,
            payload,
            namespace,
            crate::rdf::types::Tier::Domain,
            0,
        );
        if !twin_schemas.is_empty() && payload.memory_type == "digital_twin" {
            let extra = crate::rdf::projection::twin_schema_and_reducer_quads_for_row(
                id,
                payload,
                &crate::rdf::projection::TwinProjectionContext {
                    namespace,
                    tier: crate::rdf::types::Tier::Domain,
                    generation: 0,
                    schemas: &twin_schemas,
                    rows: &merged_rows,
                    edges: &prov_edges,
                },
            );
            for eq in extra {
                if !qs.contains(&eq) {
                    qs.push(eq);
                }
            }
        }
        if let Some(ref view) = tax_view {
            if payload.memory_type == "concept" {
                crate::rdf::projection::reconcile_concept_quads_with_view(
                    id,
                    payload,
                    namespace,
                    crate::rdf::types::Tier::Domain,
                    0,
                    view,
                    &mut qs,
                );
            }
        }
        for q in qs {
            dataset.insert(&q);
        }
    }

    let edge_graph = Some(oxrdf::GraphName::NamedNode(
        oxrdf::NamedNode::new_unchecked(format!(
            "urn:neurostrata:graph:{}:{}:gen:0",
            namespace,
            crate::rdf::types::Tier::Domain.as_str()
        )),
    ));
    for (s, r, t, _w) in &merged_edges {
        for q in crate::rdf::projection::edge_to_quads(s, r, t, None, edge_graph.clone()) {
            dataset.insert(&q);
        }
    }

    Ok((dataset, meta_map))
}

/// Build a QueryEvaluator with the 3 NeuroStrata custom functions registered.
pub fn evaluator_with_custom_functions(
    meta_map: std::sync::Arc<std::collections::HashMap<String, serde_json::Value>>,
    now: i64,
) -> QueryEvaluator {
    custom_functions_on(QueryEvaluator::new(), meta_map, now)
}

/// Same as [`evaluator_with_custom_functions`], plus the HTTP default SERVICE
/// handler for federated endpoints.
pub fn evaluator_with_custom_functions_and_service(
    meta_map: std::sync::Arc<std::collections::HashMap<String, serde_json::Value>>,
    now: i64,
    handler: crate::rdf::federation::HttpServiceHandler,
) -> QueryEvaluator {
    custom_functions_on(
        QueryEvaluator::new().with_default_service_handler(handler),
        meta_map,
        now,
    )
}

fn custom_functions_on(
    base: QueryEvaluator,
    meta_map: std::sync::Arc<std::collections::HashMap<String, serde_json::Value>>,
    now: i64,
) -> QueryEvaluator {
    use oxrdf::{Literal, NamedNode, Term};
    base.with_custom_function(NamedNode::new("urn:neurostrata:ns#salience").unwrap(), {
        let meta_map = meta_map.clone();
        move |args: &[Term]| -> Option<Term> {
            let key = args.first()?;
            let key_str = match key {
                Term::NamedNode(n) => n.as_str().to_string(),
                Term::Literal(l) => l.value().to_string(),
                _ => return Some(Literal::from(0.0f64).into()),
            };
            let score = meta_map
                .get(&key_str)
                .map(|m| compute_memory_salience(m, now))
                .unwrap_or(0.0);
            Some(Literal::from(score).into())
        }
    })
    .with_custom_function(NamedNode::new("urn:neurostrata:ns#validAt").unwrap(), {
        let meta_map = meta_map.clone();
        move |args: &[Term]| -> Option<Term> {
            let mem_term = args.first()?;
            let ts_term = args.get(1)?;
            let key_str = match mem_term {
                Term::NamedNode(n) => n.as_str().to_string(),
                Term::Literal(l) => l.value().to_string(),
                _ => return Some(Literal::from(false).into()),
            };
            let ts: i64 = match ts_term {
                Term::Literal(l) => l.value().parse::<i64>().ok()?,
                _ => return Some(Literal::from(false).into()),
            };
            let meta = meta_map.get(&key_str)?;
            let valid_from = meta.get("valid_from").and_then(|v| v.as_i64()).unwrap_or(0);
            let valid_to = meta
                .get("valid_to")
                .and_then(|v| v.as_i64())
                .filter(|v| *v != 0);
            let is_valid = valid_from <= ts && (valid_to.is_none() || ts < valid_to.unwrap());
            Some(Literal::from(is_valid).into())
        }
    })
    .with_custom_function(NamedNode::new("urn:neurostrata:ns#isRetired").unwrap(), {
        let meta_map = meta_map.clone();
        move |args: &[Term]| -> Option<Term> {
            let mem_term = args.first()?;
            let key_str = match mem_term {
                Term::NamedNode(n) => n.as_str().to_string(),
                Term::Literal(l) => l.value().to_string(),
                _ => return Some(Literal::from(false).into()),
            };
            let meta = meta_map.get(&key_str)?;
            let retired = is_retired_at(meta, now);
            Some(Literal::from(retired).into())
        }
    })
}

/// The algebra tree of a parsed query (SELECT/ASK/CONSTRUCT/DESCRIBE share the
/// same shape).
pub(crate) fn sparql_pattern(query: &spargebra::Query) -> &spargebra::algebra::GraphPattern {
    match query {
        spargebra::Query::Select { pattern, .. }
        | spargebra::Query::Construct { pattern, .. }
        | spargebra::Query::Describe { pattern, .. }
        | spargebra::Query::Ask { pattern, .. } => pattern,
    }
}

/// Count the nodes of an algebra tree (BGP, joins, filters, SERVICE, ...).
/// The budget cap stops pathologically large queries before evaluation.
pub(crate) fn count_algebra_nodes(pattern: &spargebra::algebra::GraphPattern) -> usize {
    use spargebra::algebra::GraphPattern as GP;
    1 + match pattern {
        GP::Join { left, right } => count_algebra_nodes(left) + count_algebra_nodes(right),
        GP::Union { left, right } => count_algebra_nodes(left) + count_algebra_nodes(right),
        GP::Minus { left, right } => count_algebra_nodes(left) + count_algebra_nodes(right),
        GP::LeftJoin { left, right, .. } => count_algebra_nodes(left) + count_algebra_nodes(right),
        GP::Filter { inner, .. } => count_algebra_nodes(inner),
        GP::Graph { inner, .. } => count_algebra_nodes(inner),
        GP::Extend { inner, .. } => count_algebra_nodes(inner),
        GP::OrderBy { inner, .. } => count_algebra_nodes(inner),
        GP::Project { inner, .. } => count_algebra_nodes(inner),
        GP::Group { inner, .. } => count_algebra_nodes(inner),
        GP::Distinct { inner } => count_algebra_nodes(inner),
        GP::Reduced { inner } => count_algebra_nodes(inner),
        GP::Slice { inner, .. } => count_algebra_nodes(inner),
        GP::Service { inner, .. } => count_algebra_nodes(inner),
        _ => 0,
    }
}

/// Test-only shim: evaluate with the env-resolved config. Production callers
/// must use `execute_sparql_query_with_config` with an explicit SparqlConfig.
#[cfg(test)]
pub async fn execute_sparql_query(
    query_str: &str,
    namespace: &str,
    format: QueryResultsFormat,
    include_retired: bool,
    include_archived: bool,
    store: &crate::store::ladybug::LadybugStore,
) -> Result<(String, usize, bool, bool), String> {
    let config = get_sparql_config();
    execute_sparql_query_with_config(
        store,
        namespace,
        query_str,
        format,
        include_retired,
        include_archived,
        config,
    )
    .await
}

/// Evaluate a SPARQL query over the projected namespace dataset with an
/// explicit `SparqlConfig`, letting callers apply per-request budget
/// overrides without resorting to environment mutation. Runs as `admin`.
pub async fn execute_sparql_query_with_config(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    query_str: &str,
    format: QueryResultsFormat,
    include_retired: bool,
    include_archived: bool,
    config: SparqlConfig,
) -> Result<(String, usize, bool, bool), String> {
    execute_sparql_query_as(
        store,
        namespace,
        query_str,
        format,
        SparqlReadScope {
            include_retired,
            include_archived,
            principal: "admin",
        },
        config,
    )
    .await
}

/// Which rows a SPARQL query reads: retired and archived rows on request, and
/// only rows `principal` may read (`rebac::can_read_memory`).
pub struct SparqlReadScope<'a> {
    pub include_retired: bool,
    pub include_archived: bool,
    pub principal: &'a str,
}

/// `execute_sparql_query_with_config` over only the rows `scope` allows.
pub async fn execute_sparql_query_as(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    query_str: &str,
    format: QueryResultsFormat,
    scope: SparqlReadScope<'_>,
    config: SparqlConfig,
) -> Result<(String, usize, bool, bool), String> {
    let SparqlReadScope {
        include_retired,
        include_archived,
        principal,
    } = scope;
    // Parse the SPARQL query using spargebra with pre-registered prefixes
    let query = parser_with_prefixes()
        .parse_query(query_str)
        .map_err(|e| format!("SPARQL parse error: {}", e))?;

    // Algebra-size budget: a query whose tree exceeds the node cap is refused
    // before any dataset is built, regardless of what it would evaluate to.
    let algebra_nodes = count_algebra_nodes(sparql_pattern(&query));
    if algebra_nodes > config.max_algebra_nodes {
        return Err(format!(
            "SPARQL query exceeded max_algebra_nodes budget ({} > {})",
            algebra_nodes, config.max_algebra_nodes
        ));
    }

    let service_endpoints = crate::rdf::federation::inspect_service_clauses(&query)
        .map_err(|e| format!("SPARQL federation error: {}", e))?;

    // Reject UPDATE queries: spargebra separates UPDATE via parse_update; parse_query
    // handles SELECT/ASK/CONSTRUCT/DESCRIBE only, so an UPDATE input errors here.

    // Build the dataset from namespace projection (live LadybugDB) with meta mapping
    let (dataset, meta_map) = project_sparql_dataset_for_principal_async(
        namespace,
        include_retired,
        include_archived,
        principal,
        store,
    )
    .await?;
    let meta_arc = std::sync::Arc::new(meta_map);

    if dataset.len() > config.max_dataset_quads {
        return Err(format!(
            "Dataset projection exceeded max_dataset_quads budget ({} > {})",
            dataset.len(),
            config.max_dataset_quads
        ));
    }

    // Prepare and evaluate with QueryEvaluator (custom functions registered);
    // federated SERVICE endpoints get the HTTP default handler with the
    // federation security model (allowlist + loopback/HTTPS validation).
    // Timeout budget: the engine's cancellation token preempts a query that
    // runs past `timeout_ms` (between evaluation steps) instead of merely
    // reporting overrun afterwards. The flag records whether the budget was
    // actually consumed, so the caller can distinguish "timed out" from a
    // query that finished within budget.
    let cancel_token = spareval::CancellationToken::new();
    let timed_out_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let timeout_ms = config.timeout_ms;
    let timer_handle = tokio::spawn({
        let timed_out_flag = timed_out_flag.clone();
        let cancel_token = cancel_token.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(timeout_ms)).await;
            timed_out_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            cancel_token.cancel();
        }
    });

    let cancel_token_for_blocking = cancel_token.clone();
    let timed_out_flag_for_blocking = timed_out_flag.clone();
    let eval_join =
        tokio::task::spawn_blocking(move || -> Result<(String, usize, bool, bool), String> {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            let evaluator = if !service_endpoints.is_empty() {
                let handler = crate::rdf::federation::HttpServiceHandler {
                    config: crate::rdf::federation::FederationConfig {
                        timeout_ms: config.timeout_ms,
                        max_solutions: config.max_solutions,
                        max_dataset_quads: config.max_dataset_quads,
                        ..crate::rdf::federation::FederationConfig::from_env()
                    },
                };
                evaluator_with_custom_functions_and_service(meta_arc.clone(), now, handler)
            } else {
                evaluator_with_custom_functions(meta_arc, now)
            };
            let evaluator = evaluator.with_cancellation_token(cancel_token_for_blocking);

            // Default-graph union semantics: a query over the default graph sees every
            // projected quad regardless of which named graph it lives in. Quads are
            // inserted once (in their named graph) by project_sparql_dataset_with_meta_async,
            // and the union handles the default graph — no double insert.
            let mut prepared = evaluator.prepare(&query);
            prepared.dataset_mut().set_default_graph_as_union();
            let results = match prepared.execute(&dataset) {
                Ok(r) => r,
                Err(e) => {
                    return Err(format!("SPARQL evaluation error: {}", e));
                }
            };

            // Serialize results
            let mut output = Vec::new();
            let serializer = QueryResultsSerializer::from_format(format);

            // Extract variables before take() (wrapper loses variables())
            let results_vars: Vec<Variable> = match &results {
                spareval::QueryResults::Solutions(sol_iter) => sol_iter.variables().to_vec(),
                _ => Vec::new(),
            };

            let mut solution_count: usize = 0;
            let mut timed_out = false;
            let mut truncated = false;

            match results {
                spareval::QueryResults::Boolean(b) => {
                    serializer
                        .serialize_boolean_to_writer(&mut output, b)
                        .map_err(|e| format!("serialize boolean: {}", e))?;
                }
                spareval::QueryResults::Solutions(solutions) => {
                    // Take one extra solution to detect truncation: a query returning
                    // exactly `max_solutions` rows must not be reported as truncated.
                    let mut collected: Vec<_> = Vec::new();
                    for item in solutions.take(config.max_solutions + 1) {
                        match item {
                            Ok(sol) => collected.push(sol),
                            Err(e) => {
                                if timed_out_flag_for_blocking
                                    .load(std::sync::atomic::Ordering::SeqCst)
                                {
                                    // Cancellation consumed the timeout budget mid-iteration.
                                    timed_out = true;
                                    break;
                                }
                                return Err(format!("evaluation error: {}", e));
                            }
                        }
                    }

                    truncated = collected.len() > config.max_solutions;
                    if truncated {
                        collected.truncate(config.max_solutions);
                    }

                    let mut serializer_solutions = serializer
                        .serialize_solutions_to_writer(&mut output, results_vars)
                        .map_err(|e| format!("serialize solutions start: {}", e))?;
                    for sol in &collected {
                        serializer_solutions
                            .serialize(sol)
                            .map_err(|e| format!("serialize solution: {}", e))?;
                    }
                    solution_count = collected.len();
                    serializer_solutions
                        .finish()
                        .map_err(|e| format!("serialize finish: {}", e))?;
                }
                spareval::QueryResults::Graph(triples) => {
                    // CONSTRUCT/DESCRIBE: serialize triples as N-Triples.
                    for triple in triples {
                        if timed_out_flag_for_blocking.load(std::sync::atomic::Ordering::SeqCst) {
                            timed_out = true;
                            break;
                        }
                        let t = triple.map_err(|e| format!("graph evaluation error: {}", e))?;
                        output.extend_from_slice(format!("{} .\n", t).as_bytes());
                        solution_count += 1;
                    }
                }
            }

            let results_string =
                String::from_utf8(output).map_err(|e| format!("UTF-8 error: {}", e))?;
            let timed_out =
                timed_out || timed_out_flag_for_blocking.load(std::sync::atomic::Ordering::SeqCst);

            Ok((results_string, solution_count, truncated, timed_out))
        })
        .await;

    // Evaluation finished: stop the timer so a completed query neither leaks
    // the sleep task nor races with the timed-out flag afterwards.
    timer_handle.abort();

    match eval_join {
        Ok(inner) => inner,
        Err(e) => Err(format!("SPARQL evaluation task panicked: {e}")),
    }
}

/// Evaluate an offline bound SPARQL `ASK` query for kinetic `Action Types`.
///
/// Enforces:
/// - Read-only `Query::Ask` (rejects `SELECT`, `CONSTRUCT`, `DESCRIBE`, and updates)
/// - Zero `SERVICE` federation clauses
/// - `max_algebra_nodes`, `max_dataset_quads`, and `timeout_ms` budgets
/// - Post-parse variable binding via `PreparedQuery::substitute_variable`
pub async fn execute_action_ask(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    query_str: &str,
    bindings: &[(Variable, oxrdf::Term)],
    config: SparqlConfig,
) -> Result<bool, String> {
    let query = crate::rdf::action::validate_sparql_ask_syntax_and_budget(
        query_str,
        config.max_algebra_nodes,
    )?;

    if config.timeout_ms == 0 {
        return Err("SPARQL ASK timed out (timeout_ms budget is 0)".to_string());
    }

    let (dataset, meta_map) =
        project_sparql_dataset_with_meta_async(namespace, false, false, store).await?;
    if dataset.len() > config.max_dataset_quads {
        return Err(format!(
            "SPARQL ASK dataset exceeded max_dataset_quads budget ({} > {})",
            dataset.len(),
            config.max_dataset_quads
        ));
    }

    let meta_arc = std::sync::Arc::new(meta_map);
    let bindings_owned: Vec<(Variable, oxrdf::Term)> = bindings.to_vec();
    let cancel_token = spareval::CancellationToken::new();
    let timed_out_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let timeout_ms = config.timeout_ms;
    let timer_handle = tokio::spawn({
        let timed_out_flag = timed_out_flag.clone();
        let cancel_token = cancel_token.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(timeout_ms)).await;
            timed_out_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            cancel_token.cancel();
        }
    });

    let cancel_token_for_blocking = cancel_token.clone();
    let timed_out_flag_for_blocking = timed_out_flag.clone();
    let eval_join = tokio::task::spawn_blocking(move || -> Result<bool, String> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let evaluator = evaluator_with_custom_functions(meta_arc, now)
            .with_cancellation_token(cancel_token_for_blocking);
        let mut prepared = evaluator.prepare(&query);
        for (var, term) in &bindings_owned {
            prepared = prepared.substitute_variable(var.clone(), term.clone());
        }
        prepared.dataset_mut().set_default_graph_as_union();

        match prepared.execute(&dataset) {
            Ok(spareval::QueryResults::Boolean(b)) => {
                if timed_out_flag_for_blocking.load(std::sync::atomic::Ordering::SeqCst) {
                    Err("SPARQL ASK timed out".to_string())
                } else {
                    Ok(b)
                }
            }
            Ok(_) => Err("SPARQL action query did not return a boolean ASK result".to_string()),
            Err(e) => {
                if timed_out_flag_for_blocking.load(std::sync::atomic::Ordering::SeqCst) {
                    Err("SPARQL ASK timed out".to_string())
                } else {
                    Err(format!("SPARQL ASK evaluation error: {e}"))
                }
            }
        }
    })
    .await;

    timer_handle.abort();

    match eval_join {
        Ok(inner) => inner,
        Err(e) => Err(format!("SPARQL ASK task panicked: {e}")),
    }
}

/// Evaluate a read-only SPARQL query over a counterfactual scenario overlay dataset.
pub async fn execute_scenario_sparql_query_with_config(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    scenario_id: &str,
    query_str: &str,
    format: QueryResultsFormat,
    config: SparqlConfig,
) -> Result<(String, usize, bool, bool), String> {
    let query = parser_with_prefixes()
        .parse_query(query_str)
        .map_err(|e| format!("SPARQL parse error: {e}"))?;

    let algebra_nodes = count_algebra_nodes(sparql_pattern(&query));
    if algebra_nodes > config.max_algebra_nodes {
        return Err(format!(
            "SPARQL query exceeded max_algebra_nodes budget ({algebra_nodes} > {})",
            config.max_algebra_nodes
        ));
    }

    let service_endpoints = crate::rdf::federation::inspect_service_clauses(&query)
        .map_err(|e| format!("SPARQL federation error: {e}"))?;

    let (dataset, meta_map) =
        project_scenario_sparql_dataset_async(namespace, scenario_id, store).await?;
    let meta_arc = std::sync::Arc::new(meta_map);

    if dataset.len() > config.max_dataset_quads {
        return Err(format!(
            "Scenario dataset projection exceeded max_dataset_quads budget ({} > {})",
            dataset.len(),
            config.max_dataset_quads
        ));
    }

    let cancel_token = spareval::CancellationToken::new();
    let timed_out_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let timeout_ms = config.timeout_ms;
    let timer_handle = tokio::spawn({
        let timed_out_flag = timed_out_flag.clone();
        let cancel_token = cancel_token.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(timeout_ms)).await;
            timed_out_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            cancel_token.cancel();
        }
    });

    let cancel_token_for_blocking = cancel_token.clone();
    let timed_out_flag_for_blocking = timed_out_flag.clone();
    let eval_join =
        tokio::task::spawn_blocking(move || -> Result<(String, usize, bool, bool), String> {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            let evaluator = if !service_endpoints.is_empty() {
                let handler = crate::rdf::federation::HttpServiceHandler {
                    config: crate::rdf::federation::FederationConfig {
                        timeout_ms: config.timeout_ms,
                        max_solutions: config.max_solutions,
                        max_dataset_quads: config.max_dataset_quads,
                        ..crate::rdf::federation::FederationConfig::from_env()
                    },
                };
                evaluator_with_custom_functions_and_service(meta_arc.clone(), now, handler)
            } else {
                evaluator_with_custom_functions(meta_arc, now)
            };
            let evaluator = evaluator.with_cancellation_token(cancel_token_for_blocking);

            let mut prepared = evaluator.prepare(&query);
            prepared.dataset_mut().set_default_graph_as_union();
            let results = prepared
                .execute(&dataset)
                .map_err(|e| format!("SPARQL evaluation error: {e}"))?;

            let mut output = Vec::new();
            let serializer = QueryResultsSerializer::from_format(format);
            let results_vars: Vec<Variable> = match &results {
                spareval::QueryResults::Solutions(sol_iter) => sol_iter.variables().to_vec(),
                _ => Vec::new(),
            };

            let mut solution_count: usize = 0;
            let mut timed_out = false;
            let mut truncated = false;

            match results {
                spareval::QueryResults::Boolean(b) => {
                    serializer
                        .serialize_boolean_to_writer(&mut output, b)
                        .map_err(|e| format!("serialize boolean: {e}"))?;
                }
                spareval::QueryResults::Solutions(solutions) => {
                    let mut collected: Vec<_> = Vec::new();
                    for item in solutions.take(config.max_solutions + 1) {
                        match item {
                            Ok(sol) => collected.push(sol),
                            Err(e) => {
                                if timed_out_flag_for_blocking
                                    .load(std::sync::atomic::Ordering::SeqCst)
                                {
                                    timed_out = true;
                                    break;
                                }
                                return Err(format!("evaluation error: {e}"));
                            }
                        }
                    }
                    truncated = collected.len() > config.max_solutions;
                    if truncated {
                        collected.truncate(config.max_solutions);
                    }
                    let mut serializer_solutions = serializer
                        .serialize_solutions_to_writer(&mut output, results_vars)
                        .map_err(|e| format!("serialize solutions start: {e}"))?;
                    for sol in &collected {
                        serializer_solutions
                            .serialize(sol)
                            .map_err(|e| format!("serialize solution: {e}"))?;
                    }
                    solution_count = collected.len();
                    serializer_solutions
                        .finish()
                        .map_err(|e| format!("serialize finish: {e}"))?;
                }
                spareval::QueryResults::Graph(triples) => {
                    for triple in triples {
                        if timed_out_flag_for_blocking.load(std::sync::atomic::Ordering::SeqCst) {
                            timed_out = true;
                            break;
                        }
                        let t = triple.map_err(|e| format!("graph evaluation error: {e}"))?;
                        output.extend_from_slice(format!("{t} .\n").as_bytes());
                        solution_count += 1;
                    }
                }
            }

            let results_string =
                String::from_utf8(output).map_err(|e| format!("UTF-8 error: {e}"))?;
            let timed_out =
                timed_out || timed_out_flag_for_blocking.load(std::sync::atomic::Ordering::SeqCst);

            Ok((results_string, solution_count, truncated, timed_out))
        })
        .await;

    timer_handle.abort();

    match eval_join {
        Ok(inner) => inner,
        Err(e) => Err(format!("SPARQL scenario evaluation task panicked: {e}")),
    }
}

/// Evaluate a bound SPARQL `ASK` submission criterion against a scenario overlay dataset.
pub async fn execute_scenario_action_ask(
    store: &crate::store::ladybug::LadybugStore,
    namespace: &str,
    scenario_id: &str,
    query_str: &str,
    bindings: &[(Variable, oxrdf::Term)],
    config: SparqlConfig,
) -> Result<bool, String> {
    let query = crate::rdf::action::validate_sparql_ask_syntax_and_budget(
        query_str,
        config.max_algebra_nodes,
    )?;

    if config.timeout_ms == 0 {
        return Err("SPARQL ASK timed out (timeout_ms budget is 0)".to_string());
    }

    let (dataset, meta_map) =
        project_scenario_sparql_dataset_async(namespace, scenario_id, store).await?;
    if dataset.len() > config.max_dataset_quads {
        return Err(format!(
            "SPARQL ASK scenario dataset exceeded max_dataset_quads budget ({} > {})",
            dataset.len(),
            config.max_dataset_quads
        ));
    }

    let meta_arc = std::sync::Arc::new(meta_map);
    let bindings_owned: Vec<(Variable, oxrdf::Term)> = bindings.to_vec();
    let cancel_token = spareval::CancellationToken::new();
    let timed_out_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let timeout_ms = config.timeout_ms;
    let timer_handle = tokio::spawn({
        let timed_out_flag = timed_out_flag.clone();
        let cancel_token = cancel_token.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(timeout_ms)).await;
            timed_out_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            cancel_token.cancel();
        }
    });

    let cancel_token_for_blocking = cancel_token.clone();
    let timed_out_flag_for_blocking = timed_out_flag.clone();
    let eval_join = tokio::task::spawn_blocking(move || -> Result<bool, String> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let evaluator = evaluator_with_custom_functions(meta_arc, now)
            .with_cancellation_token(cancel_token_for_blocking);
        let mut prepared = evaluator.prepare(&query);
        for (var, term) in &bindings_owned {
            prepared = prepared.substitute_variable(var.clone(), term.clone());
        }
        prepared.dataset_mut().set_default_graph_as_union();

        match prepared.execute(&dataset) {
            Ok(spareval::QueryResults::Boolean(b)) => {
                if timed_out_flag_for_blocking.load(std::sync::atomic::Ordering::SeqCst) {
                    Err("SPARQL ASK timed out".to_string())
                } else {
                    Ok(b)
                }
            }
            Ok(_) => Err("SPARQL action query did not return a boolean ASK result".to_string()),
            Err(e) => {
                if timed_out_flag_for_blocking.load(std::sync::atomic::Ordering::SeqCst) {
                    Err("SPARQL ASK timed out".to_string())
                } else {
                    Err(format!("SPARQL ASK evaluation error: {e}"))
                }
            }
        }
    })
    .await;

    timer_handle.abort();

    match eval_join {
        Ok(inner) => inner,
        Err(e) => Err(format!("SPARQL ASK task panicked: {e}")),
    }
}

/// Global configuration for SPARQL execution, honoring optional environment
/// overrides (`NEUROSTRATA_SPARQL_TIMEOUT_MS`, `NEUROSTRATA_SPARQL_MAX_SOLUTIONS`,
/// `NEUROSTRATA_SPARQL_MAX_DATASET_QUADS`, `NEUROSTRATA_SPARQL_MAX_ALGEBRA_NODES`).
pub fn get_sparql_config() -> SparqlConfig {
    let mut config = SparqlConfig::default();
    if let Ok(v) = std::env::var("NEUROSTRATA_SPARQL_TIMEOUT_MS") {
        if let Ok(ms) = v.trim().parse::<u64>() {
            config.timeout_ms = ms;
        }
    }
    if let Ok(v) = std::env::var("NEUROSTRATA_SPARQL_MAX_SOLUTIONS") {
        if let Ok(n) = v.trim().parse::<usize>() {
            config.max_solutions = n;
        }
    }
    if let Ok(v) = std::env::var("NEUROSTRATA_SPARQL_MAX_DATASET_QUADS") {
        if let Ok(n) = v.trim().parse::<usize>() {
            config.max_dataset_quads = n;
        }
    }
    if let Ok(v) = std::env::var("NEUROSTRATA_SPARQL_MAX_ALGEBRA_NODES") {
        if let Ok(n) = v.trim().parse::<usize>() {
            config.max_algebra_nodes = n;
        }
    }
    config
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparesults::QueryResultsFormat;

    #[test]
    fn test_escape_ladybug_string() {
        assert_eq!(escape_ladybug_string("it's"), "it\\'s");
        assert_eq!(escape_ladybug_string("a\\b"), "a\\\\b");
    }

    #[test]
    fn test_get_sparql_config_defaults() {
        let cfg = get_sparql_config();
        assert_eq!(cfg.timeout_ms, 250);
        assert_eq!(cfg.max_solutions, 1000);
        assert_eq!(cfg.max_dataset_quads, 250000);
        assert_eq!(cfg.max_algebra_nodes, 1000);
    }

    #[test]
    fn test_select_query_parse() {
        let q = SparqlParser::new().parse_query("SELECT ?s ?p ?o WHERE { ?s ?p ?o }");
        assert!(q.is_ok());
    }

    #[test]
    fn test_ask_query_parse() {
        let q = SparqlParser::new().parse_query("ASK WHERE { ?s ?p ?o }");
        assert!(q.is_ok());
    }

    #[test]
    fn test_update_query_rejected_by_parse() {
        // spargebra 0.4.8: parse_query handles SELECT/ASK/CONSTRUCT/DESCRIBE only.
        let q = SparqlParser::new().parse_query("INSERT DATA { <a> <b> <c> }");
        assert!(q.is_err());
    }

    #[test]
    fn test_is_retired_at() {
        let now = 1000;
        let retired = serde_json::json!({ "valid_to": 999 });
        assert!(is_retired_at(&retired, now));
        let active = serde_json::json!({ "valid_to": 2000 });
        assert!(!is_retired_at(&active, now));
        let no_expiry = serde_json::json!({});
        assert!(!is_retired_at(&no_expiry, now));
    }

    #[test]
    fn test_is_archived() {
        let archived = serde_json::json!({ "archived": true });
        assert!(is_archived(&archived));
        let not_archived = serde_json::json!({ "archived": false });
        assert!(!is_archived(&not_archived));
        let missing = serde_json::json!({});
        assert!(!is_archived(&missing));
    }

    #[tokio::test]
    async fn test_execute_sparql_query_live_projection() {
        use crate::traits::{MemoryPayload, VectorStore};
        let tmp = std::env::temp_dir().join(format!("ns-sparql-proj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let store = crate::store::ladybug::LadybugStore::for_testing(&tmp, 4).expect("store");
        store.init("test-sparql").await.unwrap();
        let payload = MemoryPayload {
            content: "SPARQL live projection fact".to_string(),
            user_id: "u1".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: "src/rdf/sparql.rs".to_string(),
            location_lines: "1".to_string(),
            metadata: serde_json::json!({"domain": "retrieval"}),
        };
        store
            .upsert("test-sparql", "mem-1", vec![0.1, 0.2, 0.3, 0.4], payload)
            .await
            .unwrap();

        let (serialized, count, truncated, timed_out) = execute_sparql_query(
            "SELECT ?s ?p ?o WHERE { ?s ?p ?o }",
            "test-sparql",
            QueryResultsFormat::Json,
            false,
            false,
            &store,
        )
        .await
        .expect("sparql query succeeds");
        assert!(
            count > 0,
            "expected projected triples in default union graph"
        );
        assert!(!truncated);
        assert!(!timed_out);
        assert!(serialized.contains("urn:neurostrata:memory:mem-1"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn sparql_leaves_out_a_superseded_memory_without_valid_to() {
        use crate::traits::{MemoryPayload, VectorStore};
        let tmp = std::env::temp_dir().join(format!("ns-sparql-sup-{}", uuid::Uuid::new_v4()));
        let store = crate::store::ladybug::LadybugStore::for_testing(&tmp, 4).expect("store");
        store.init("sup").await.unwrap();
        for (id, metadata) in [
            (
                "sup-old",
                serde_json::json!({ "superseded_by": "sup-newer" }),
            ),
            (
                "sup-newer",
                serde_json::json!({ "superseded_by": "sup-newest" }),
            ),
            ("sup-newest", serde_json::json!({})),
        ] {
            let payload = MemoryPayload {
                content: "a fact".to_string(),
                user_id: "u1".to_string(),
                memory_type: "fact".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata,
            };
            store
                .upsert("sup", id, vec![0.1, 0.2, 0.3, 0.4], payload)
                .await
                .unwrap();
        }
        let query = "SELECT DISTINCT ?s WHERE { ?s ?p ?o }";
        let (live, _, _, _) =
            execute_sparql_query(query, "sup", QueryResultsFormat::Json, false, false, &store)
                .await
                .expect("sparql query succeeds");
        assert!(live.contains("urn:neurostrata:memory:sup-newest"), "{live}");
        assert!(!live.contains("sup-old"), "{live}");
        assert!(!live.contains("sup-newer"), "{live}");
        let (all, _, _, _) =
            execute_sparql_query(query, "sup", QueryResultsFormat::Json, true, false, &store)
                .await
                .expect("sparql query succeeds");
        assert!(all.contains("urn:neurostrata:memory:sup-old"), "{all}");
        drop(store);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_preregistered_prefixes_parse() {
        let q = parser_with_prefixes()
            .parse_query("SELECT ?s WHERE { ?s a class:Fact ; ns:domain dom:auth }");
        assert!(
            q.is_ok(),
            "pre-registered prefixes should parse without explicit PREFIX"
        );
    }

    #[test]
    fn test_custom_functions_salience_valid_at_is_retired() {
        use oxrdf::Dataset;
        use std::collections::HashMap;

        let mut meta_map = HashMap::new();
        meta_map.insert(
            "urn:neurostrata:memory:m1".into(),
            serde_json::json!({
                "access_count": 10,
                "feedback_score": 0.8,
                "neural_gain": 1.5,
                "valid_from": 100
            }),
        );
        meta_map.insert(
            "m1".into(),
            meta_map.get("urn:neurostrata:memory:m1").unwrap().clone(),
        );

        meta_map.insert(
            "urn:neurostrata:memory:m2".into(),
            serde_json::json!({
                "valid_to": 500
            }),
        );
        meta_map.insert(
            "m2".into(),
            meta_map.get("urn:neurostrata:memory:m2").unwrap().clone(),
        );

        let meta_arc = std::sync::Arc::new(meta_map);
        let now = 600i64; // past m2's valid_to 500 so it is retired
        let evaluator = evaluator_with_custom_functions(meta_arc, now);

        let query_str = "SELECT (ns:salience(<urn:neurostrata:memory:m1>) AS ?s1) (ns:salience(<urn:neurostrata:memory:m2>) AS ?s2) (ns:validAt(<urn:neurostrata:memory:m1>, 200) AS ?v1) (ns:isRetired(<urn:neurostrata:memory:m2>) AS ?r2) WHERE {}";
        let query = parser_with_prefixes()
            .parse_query(query_str)
            .expect("parse");
        let dataset = Dataset::new();
        let prepared = evaluator.prepare(&query);
        let results = prepared.execute(&dataset).expect("execute");

        if let spareval::QueryResults::Solutions(mut sol_iter) = results {
            let sol = sol_iter.next().unwrap().expect("first solution");
            let s1 = sol.get("s1").unwrap();
            let s2 = sol.get("s2").unwrap();
            let v1 = sol.get("v1").unwrap();
            let r2 = sol.get("r2").unwrap();

            // Assert s1 > 1.0
            let s1_val = match s1 {
                oxrdf::Term::Literal(l) => l.value().parse::<f64>().unwrap(),
                _ => 0.0,
            };
            assert!(
                s1_val > 1.0,
                "salience of active memory should be > 1.0 (got {})",
                s1_val
            );

            // Assert s2 == 0.0
            let s2_val = match s2 {
                oxrdf::Term::Literal(l) => l.value().parse::<f64>().unwrap(),
                _ => -1.0,
            };
            assert_eq!(s2_val, 0.0, "retired memory salience should be 0.0");

            // Assert v1 == true
            let v1_str = match v1 {
                oxrdf::Term::Literal(l) => l.value().to_string(),
                _ => "false".into(),
            };
            assert_eq!(v1_str, "true", "validAt at 200 should be true");

            // Assert r2 == true (m2 valid_to=500 <= now=600)
            let r2_str = match r2 {
                oxrdf::Term::Literal(l) => l.value().to_string(),
                _ => "false".into(),
            };
            assert_eq!(
                r2_str, "true",
                "isRetired for m2 at now=600 should be true (valid_to 500 <= 600)"
            );
        } else {
            panic!("expected solutions");
        }
    }

    #[tokio::test]
    async fn test_project_sparql_dataset_filters_inactive_generations_and_dedupes() {
        use crate::traits::{MemoryPayload, VectorStore};

        let tmp = std::env::temp_dir().join(format!("ns-sparql-dedup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let store = crate::store::ladybug::LadybugStore::for_testing(&tmp, 4).expect("store");
        store.init("probe").await.unwrap();

        let zero = vec![0.0f32; 4];
        let scoped = |memory_type: &str| MemoryPayload {
            content: format!("content {memory_type}"),
            user_id: "u1".to_string(),
            memory_type: memory_type.to_string(),
            agent_name: None,
            location: "src/a.rs".to_string(),
            location_lines: "1".to_string(),
            metadata: serde_json::json!({"source_key": "source-a"}),
        };

        // Generation 1 for source-a: superseded by generation 2.
        assert_eq!(
            store.begin_generation("probe", "source-a").await.unwrap(),
            1
        );
        let gen1_id = crate::parser::ingest::generation_scoped_id("probe", 1, "src/a.rs");
        store
            .upsert("probe", &gen1_id, zero.clone(), scoped("code_ast"))
            .await
            .unwrap();
        store
            .publish_generation("probe", "source-a", 1)
            .await
            .unwrap();

        // Generation 2 for source-a: same bare_id, now active.
        assert_eq!(
            store.begin_generation("probe", "source-a").await.unwrap(),
            2
        );
        let gen2_id = crate::parser::ingest::generation_scoped_id("probe", 2, "src/a.rs");
        store
            .upsert("probe", &gen2_id, zero.clone(), scoped("code_ast"))
            .await
            .unwrap();
        store
            .publish_generation("probe", "source-a", 2)
            .await
            .unwrap();

        // Unscoped normative row: reachable regardless of generations.
        store
            .upsert(
                "probe",
                "normative-rule",
                vec![0.5, 0.0, 0.0, 0.0],
                MemoryPayload {
                    content: "a rule".to_string(),
                    user_id: "u1".to_string(),
                    memory_type: "rule".to_string(),
                    agent_name: None,
                    location: "src/rules.rs".to_string(),
                    location_lines: "1".to_string(),
                    metadata: serde_json::json!({}),
                },
            )
            .await
            .unwrap();

        let (dataset, _meta_map) =
            project_sparql_dataset_with_meta_async("probe", false, false, &store)
                .await
                .expect("projection succeeds");

        let mut gen1_quads = 0usize;
        let mut gen2_quads = 0usize;
        let mut rule_quads = 0usize;
        let mut default_graph_quads = 0usize;
        for q in &dataset {
            let subj = match &q.subject {
                oxrdf::NamedOrBlankNodeRef::NamedNode(n) => Some(n.as_str().to_string()),
                _ => None,
            };
            let Some(subj) = subj else { continue };
            if subj == format!("urn:neurostrata:memory:{gen1_id}") {
                gen1_quads += 1;
            }
            if subj == format!("urn:neurostrata:memory:{gen2_id}") {
                gen2_quads += 1;
            }
            if subj == "urn:neurostrata:memory:normative-rule" {
                rule_quads += 1;
            }
            if q.graph_name.is_default_graph() {
                default_graph_quads += 1;
            }
        }

        // Superseded generation is filtered out; active generation projects.
        assert_eq!(
            gen1_quads, 0,
            "superseded generation {gen1_id} must not project"
        );
        assert!(gen2_quads > 0, "active generation {gen2_id} must project");
        assert!(rule_quads > 0, "unscoped normative rule must project");

        // Dedup by bare_id: exactly one generation of src/a.rs is present.
        // No double insert: nothing lands in the default graph (union applied
        // at query time) and each memory projects its quads exactly once.
        assert_eq!(
            default_graph_quads, 0,
            "no quad inserted into the default graph"
        );
        assert_eq!(
            dataset.len(),
            gen2_quads + rule_quads,
            "each memory projects once; no duplication"
        );
    }

    #[tokio::test]
    async fn test_execute_sparql_query_with_config_blocking_pool() {
        use crate::traits::{MemoryPayload, VectorStore};
        let tmp = std::env::temp_dir().join(format!("ns-sparql-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let store = crate::store::ladybug::LadybugStore::for_testing(&tmp, 4).expect("store");
        store.init("test-sparql-cfg").await.unwrap();
        let payload = MemoryPayload {
            content: "SPARQL config projection fact".to_string(),
            user_id: "u1".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: "src/rdf/sparql.rs".to_string(),
            location_lines: "1".to_string(),
            metadata: serde_json::json!({"domain": "retrieval"}),
        };
        store
            .upsert(
                "test-sparql-cfg",
                "mem-1",
                vec![0.1, 0.2, 0.3, 0.4],
                payload,
            )
            .await
            .unwrap();

        let config = get_sparql_config();
        let (serialized, count, truncated, timed_out) = execute_sparql_query_with_config(
            &store,
            "test-sparql-cfg",
            "SELECT ?s ?p ?o WHERE { ?s ?p ?o }",
            QueryResultsFormat::Json,
            false,
            false,
            config,
        )
        .await
        .expect("sparql query with config succeeds");
        assert!(count > 0, "expected projected triples");
        assert!(!truncated);
        assert!(!timed_out);
        assert!(serialized.contains("urn:neurostrata:memory:mem-1"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_sparql_polymorphic_interface_and_derived_reducer_projection() {
        use crate::traits::{MemoryPayload, VectorStore};
        let tmp = std::env::temp_dir().join(format!("ns-sparql-twin-iface-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let store = crate::store::ladybug::LadybugStore::for_testing(&tmp, 4).expect("store");
        store.init("twin-iface").await.unwrap();
        let zero = vec![0.0f32; 4];

        let mk_row = |mtype: &str, meta: serde_json::Value| MemoryPayload {
            content: "twin test".to_string(),
            user_id: "u1".to_string(),
            memory_type: mtype.to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: meta,
        };

        // Interface schema: thermal-asset
        store
            .upsert(
                "twin-iface",
                "iface-thermal",
                zero.clone(),
                mk_row(
                    "digital_twin_schema",
                    serde_json::json!({
                        "twin_schema": {
                            "kind": "interface",
                            "interface_slug": "thermal-asset",
                            "variables": {
                                "temperature": { "min": -50.0, "max": 200.0, "unit": "C" }
                            }
                        }
                    }),
                ),
            )
            .await
            .unwrap();

        // Object schema: cooling-pump implements thermal-asset
        store
            .upsert(
                "twin-iface",
                "schema-pump",
                zero.clone(),
                mk_row(
                    "digital_twin_schema",
                    serde_json::json!({
                        "twin_schema": {
                            "kind": "object_schema",
                            "schema_id": "cooling-pump",
                            "implements_interfaces": ["thermal-asset"],
                            "variables": {
                                "power_kw": { "min": 0.0, "max": 500.0, "unit": "kW" }
                            }
                        }
                    }),
                ),
            )
            .await
            .unwrap();

        // Object schema: chiller-unit implements thermal-asset
        store
            .upsert(
                "twin-iface",
                "schema-chiller",
                zero.clone(),
                mk_row(
                    "digital_twin_schema",
                    serde_json::json!({
                        "twin_schema": {
                            "kind": "object_schema",
                            "schema_id": "chiller-unit",
                            "implements_interfaces": ["thermal-asset"],
                            "variables": {}
                        }
                    }),
                ),
            )
            .await
            .unwrap();

        // Active twins: pump-1 and chiller-1
        store
            .upsert(
                "twin-iface",
                "twin-pump-1",
                zero.clone(),
                mk_row(
                    "digital_twin",
                    serde_json::json!({
                        "twin": {
                            "id": "pump-1",
                            "version": 1,
                            "schema_id": "cooling-pump",
                            "variables": { "temperature": 42.0, "power_kw": 10.0 }
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        store
            .upsert(
                "twin-iface",
                "twin-chiller-1",
                zero.clone(),
                mk_row(
                    "digital_twin",
                    serde_json::json!({
                        "twin": {
                            "id": "chiller-1",
                            "version": 1,
                            "schema_id": "chiller-unit",
                            "variables": { "temperature": 8.0 }
                        }
                    }),
                ),
            )
            .await
            .unwrap();

        let (serialized, count, _, _) = execute_sparql_query(
            "SELECT ?twin WHERE { ?twin a <urn:neurostrata:interface:thermal-asset> }",
            "twin-iface",
            QueryResultsFormat::Json,
            false,
            false,
            &store,
        )
        .await
        .expect("polymorphic interface sparql succeeds");

        assert_eq!(
            count, 2,
            "both cooling-pump and chiller-unit must match thermal-asset: {serialized}"
        );
        assert!(serialized.contains("urn:neurostrata:memory:twin-pump-1"));
        assert!(serialized.contains("urn:neurostrata:memory:twin-chiller-1"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_sparql_fails_when_list_edges_fails_instead_of_returning_zero_reducer() {
        use crate::traits::{MemoryPayload, VectorStore};
        let tmp = std::env::temp_dir().join(format!(
            "ns-sparql-list-edges-fail-{}",
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let store = crate::store::ladybug::LadybugStore::for_testing(&tmp, 4).expect("store");
        store.init("twin-edges").await.unwrap();
        let zero = vec![0.0f32; 4];

        let mk_row = |mtype: &str, meta: serde_json::Value| MemoryPayload {
            content: "twin edge test".to_string(),
            user_id: "u1".to_string(),
            memory_type: mtype.to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: meta,
        };
        store
            .upsert(
                "twin-edges",
                "schema-station",
                zero.clone(),
                mk_row(
                    "digital_twin_schema",
                    serde_json::json!({
                        "twin_schema": {
                            "kind": "object_schema",
                            "schema_id": "station",
                            "variables": {},
                            "reducers": {
                                "total_kw": {
                                    "agg": "sum",
                                    "relation": "RELATES_TO",
                                    "direction": "out",
                                    "source_variable": "power_kw"
                                }
                            }
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        store
            .upsert(
                "twin-edges",
                "twin-station-1",
                zero.clone(),
                mk_row(
                    "digital_twin",
                    serde_json::json!({
                        "twin": {
                            "id": "station-1",
                            "version": 1,
                            "schema_id": "station",
                            "variables": {}
                        }
                    }),
                ),
            )
            .await
            .unwrap();

        // Empty-edge namespace still succeeds.
        let query = "SELECT ?val WHERE { <urn:neurostrata:memory:twin-station-1> <urn:neurostrata:ns#twinDerived_total_kw> ?val }";
        let (_ok_ser, ok_count, _, _) = execute_sparql_query(
            query,
            "twin-edges",
            QueryResultsFormat::Json,
            false,
            false,
            &store,
        )
        .await
        .expect("empty-edge namespace still succeeds");
        assert!(ok_count >= 1);

        // Dropping RELATES_TO forces list_edges to fail.
        store
            .with_conn(|conn| {
                conn.query("DROP TABLE RELATES_TO;")?;
                Ok(())
            })
            .await
            .expect("drop RELATES_TO");

        let err = execute_sparql_query(
            query,
            "twin-edges",
            QueryResultsFormat::Json,
            false,
            false,
            &store,
        )
        .await
        .expect_err("failing list_edges must fail SPARQL instead of returning 0 reducer");
        assert!(
            err.to_lowercase().contains("edge"),
            "error must name the edge read failure, got: {err}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The SERVICE handler config built inside execute_sparql_query_as is
    /// populated from env: peers and allowlists come from from_env() while
    /// query budgets are overridden by the caller's SparqlConfig.
    #[test]
    fn env_sourced_federation_peers_load_cleanly() {
        let _lock = crate::rebac::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _ns =
            crate::rebac::tests::EnvGuard::set("NEUROSTRATA_SPARQL_SERVED_NAMESPACES", "ns-fed");
        let _hosts =
            crate::rebac::tests::EnvGuard::set("NEUROSTRATA_SPARQL_SERVED_HOSTS", "peer.local");
        let _peers = crate::rebac::tests::EnvGuard::set(
            "NEUROSTRATA_SPARQL_SERVICE_PEERS",
            "http://peer.local:34343/sparql,ns-fed,PEER_TOKEN",
        );
        let env_cfg = crate::rdf::federation::FederationConfig::from_env();
        assert_eq!(env_cfg.served_namespaces, vec!["ns-fed"]);
        assert_eq!(env_cfg.served_hosts, vec!["peer.local"]);
        assert_eq!(env_cfg.service_peers.len(), 1);
        assert_eq!(
            env_cfg.service_peers[0].endpoint_url,
            "http://peer.local:34343/sparql"
        );
        // Budgets are overridden by the caller's SparqlConfig at the call site.
        let handler_cfg = crate::rdf::federation::FederationConfig {
            timeout_ms: 250,
            max_solutions: 1000,
            max_dataset_quads: 250_000,
            ..crate::rdf::federation::FederationConfig::from_env()
        };
        assert_eq!(handler_cfg.service_peers, env_cfg.service_peers);
        assert_eq!(handler_cfg.timeout_ms, 250);
        assert_eq!(handler_cfg.max_solutions, 1000);
        assert_eq!(handler_cfg.max_dataset_quads, 250_000);
    }
}
