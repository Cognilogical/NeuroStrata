//! Federation (SERVICE) layer — transient read-only SPARQL federation across
//! NeuroStrata daemon instances using `spargebra`, `spareval`, `sparesults`,
//! `oxrdf` and `reqwest`.

use serde::{Deserialize, Serialize};
use std::error::Error;
use std::fmt;
use std::time::Duration;

use spargebra::algebra::GraphPattern;
use spargebra::{Query, SparqlParser};

/// Peer definition for outbound SERVICE endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SparqlServicePeer {
    pub endpoint_url: String,
    pub remote_namespace: String,
    pub bearer_token_env: String,
}

/// Federation service configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederationConfig {
    pub served_namespaces: Vec<String>,
    pub served_hosts: Vec<String>,
    pub service_peers: Vec<SparqlServicePeer>,
    pub timeout_ms: u64,
    pub max_solutions: usize,
    pub max_dataset_quads: usize,
}

impl Default for FederationConfig {
    fn default() -> Self {
        Self {
            served_namespaces: Vec::new(),
            served_hosts: Vec::new(),
            service_peers: Vec::new(),
            timeout_ms: 250,
            max_solutions: 1000,
            max_dataset_quads: 250_000,
        }
    }
}

impl FederationConfig {
    /// Build federation config from the same environment variables the
    /// daemon reads: `NEUROSTRATA_SPARQL_SERVED_NAMESPACES`,
    /// `NEUROSTRATA_SPARQL_SERVED_HOSTS`, and
    /// `NEUROSTRATA_SPARQL_SERVICE_PEERS`
    /// (`endpoint_url,remote_namespace,bearer_token_env;...`).
    /// Budgets keep their defaults.
    pub fn from_env() -> Self {
        let csv = |name: &str| -> Vec<String> {
            std::env::var(name)
                .map(|v| {
                    v.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        let peers = std::env::var("NEUROSTRATA_SPARQL_SERVICE_PEERS")
            .map(|v| {
                v.split(';')
                    .filter(|p| !p.trim().is_empty())
                    .filter_map(|p| {
                        let mut segs = p.splitn(3, ',').map(str::trim);
                        let endpoint_url = segs.next().unwrap_or("").to_string();
                        if endpoint_url.is_empty() {
                            return None;
                        }
                        Some(SparqlServicePeer {
                            endpoint_url,
                            remote_namespace: segs.next().unwrap_or("").to_string(),
                            bearer_token_env: segs.next().unwrap_or("").to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            served_namespaces: csv("NEUROSTRATA_SPARQL_SERVED_NAMESPACES"),
            served_hosts: csv("NEUROSTRATA_SPARQL_SERVED_HOSTS"),
            service_peers: peers,
            ..Self::default()
        }
    }
}

/// Federation-level errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FederationError {
    Denied(String),
    NestedServiceDenied,
    CustomFunctionDenied(String),
    Network(String),
    Timeout(String),
    Parse(String),
    Evaluation(String),
    /// The namespace's rows could not be read, so there is no dataset to
    /// answer from; never reported as an empty result.
    Storage(String),
}

impl fmt::Display for FederationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Denied(s) => write!(f, "Denied: {}", s),
            Self::NestedServiceDenied => write!(f, "Nested SERVICE clauses are not permitted"),
            Self::CustomFunctionDenied(s) => write!(f, "Custom function denied: {}", s),
            Self::Network(s) => write!(f, "Network error: {}", s),
            Self::Timeout(s) => write!(f, "Timeout: {}", s),
            Self::Parse(s) => write!(f, "Parse error: {}", s),
            Self::Evaluation(s) => write!(f, "Evaluation error: {}", s),
            Self::Storage(s) => write!(f, "Store read failed: {}", s),
        }
    }
}

impl Error for FederationError {}

/// The reply both federated routes (the daemon's `/sparql` and
/// `neurostrata_sparql_query` with `federated: true`) give for an error.
pub fn federation_error_reply(e: &FederationError) -> serde_json::Value {
    serde_json::json!({"ok": false, "error": e.to_string()})
}

/// Execution report returned by the remote `/sparql` endpoint.
#[derive(Debug, Clone, Default)]
pub struct FederationExecutionReport {
    pub body: String,
    pub solution_count: usize,
    pub truncated: bool,
    pub timed_out: bool,
    pub warnings: Vec<String>,
}

// ------------------------------------------------------------------
// AST inspection helpers
// ------------------------------------------------------------------

fn contains_service(pattern: &GraphPattern) -> bool {
    match pattern {
        GraphPattern::Service { .. } => {
            // The inner itself may contain a nested service — handled by
            // the caller that checks inner specifically.
            true
        }
        GraphPattern::Join { left, right } => contains_service(left) || contains_service(right),
        GraphPattern::LeftJoin { left, right, .. } => {
            contains_service(left) || contains_service(right)
        }
        GraphPattern::Filter { inner, .. } => contains_service(inner),
        GraphPattern::Graph { inner, .. } => contains_service(inner),
        GraphPattern::Union { left, right } => contains_service(left) || contains_service(right),
        GraphPattern::Extend { inner, .. } => contains_service(inner),
        GraphPattern::OrderBy { inner, .. } => contains_service(inner),
        GraphPattern::Project { inner, .. } => contains_service(inner),
        GraphPattern::Group { inner, .. } => contains_service(inner),
        GraphPattern::Minus { left, right } => contains_service(left) || contains_service(right),
        GraphPattern::Distinct { inner } => contains_service(inner),
        GraphPattern::Reduced { inner } => contains_service(inner),
        GraphPattern::Slice { inner, .. } => contains_service(inner),
        GraphPattern::Bgp { .. } | GraphPattern::Path { .. } => false,
        _ => false,
    }
}

fn collect_service_endpoints(
    pattern: &GraphPattern,
    out: &mut Vec<(String, bool)>,
) -> Result<(), FederationError> {
    match pattern {
        GraphPattern::Service {
            name,
            inner,
            silent,
        } => {
            // Check nested SERVICE inside inner.
            if contains_service(inner) {
                return Err(FederationError::NestedServiceDenied);
            }
            match name {
                spargebra::term::NamedNodePattern::Variable(_) => {
                    return Err(FederationError::Denied(
                        "variable SERVICE endpoints are not permitted".into(),
                    ));
                }
                spargebra::term::NamedNodePattern::NamedNode(nn) => {
                    out.push((nn.as_str().to_string(), *silent));
                }
            }
        }
        GraphPattern::Join { left, right } => {
            collect_service_endpoints(left, out)?;
            collect_service_endpoints(right, out)?;
        }
        GraphPattern::LeftJoin { left, right, .. } => {
            collect_service_endpoints(left, out)?;
            collect_service_endpoints(right, out)?;
        }
        GraphPattern::Filter { inner, .. } => collect_service_endpoints(inner, out)?,
        GraphPattern::Graph { inner, .. } => collect_service_endpoints(inner, out)?,
        GraphPattern::Union { left, right } => {
            collect_service_endpoints(left, out)?;
            collect_service_endpoints(right, out)?;
        }
        GraphPattern::Extend { inner, .. } => collect_service_endpoints(inner, out)?,
        GraphPattern::OrderBy { inner, .. } => collect_service_endpoints(inner, out)?,
        GraphPattern::Project { inner, .. } => collect_service_endpoints(inner, out)?,
        GraphPattern::Group { inner, .. } => collect_service_endpoints(inner, out)?,
        GraphPattern::Minus { left, right } => {
            collect_service_endpoints(left, out)?;
            collect_service_endpoints(right, out)?;
        }
        GraphPattern::Distinct { inner } => collect_service_endpoints(inner, out)?,
        GraphPattern::Reduced { inner } => collect_service_endpoints(inner, out)?,
        GraphPattern::Slice { inner, .. } => collect_service_endpoints(inner, out)?,
        GraphPattern::Bgp { .. } | GraphPattern::Path { .. } => {}
        _ => {}
    }
    Ok(())
}

/// Inspect a parsed `spargebra::Query` for SERVICE clauses.
/// Returns endpoint IRI strings paired with `silent` flag.
pub fn inspect_service_clauses(query: &Query) -> Result<Vec<(String, bool)>, FederationError> {
    let mut endpoints = Vec::new();
    let pattern = match query {
        Query::Select { pattern, .. }
        | Query::Construct { pattern, .. }
        | Query::Describe { pattern, .. }
        | Query::Ask { pattern, .. } => pattern,
    };
    collect_service_endpoints(pattern, &mut endpoints)?;
    Ok(endpoints)
}

/// Checks whether the raw SPARQL string references the NeuroStrata custom
/// salience function (rejected remotely per §5.2).
pub fn contains_custom_neurostrata_function(query_str: &str) -> bool {
    let s = query_str;
    s.contains("urn:neurostrata:ns#salience") || s.contains("ns:salience")
}

// ------------------------------------------------------------------
// Projection
// ------------------------------------------------------------------

/// Projects a federated dataset for `namespace`, excluding private,
/// access-restricted, structural, task, retired, archived, mesh-conflicting
/// and registry rows, and filtering out raw `ns:metadata` and `ns:visibleTo`
/// quads. A failed read of the namespace is an error, not an empty dataset.
pub async fn project_federated_sparql_dataset_async(
    namespace: &str,
    store: &crate::store::ladybug::LadybugStore,
    max_quads: usize,
) -> Result<(oxrdf::Dataset, bool), FederationError> {
    use crate::rdf::projection::memory_to_quads;
    use crate::rdf::types::Tier;

    let mut dataset = oxrdf::Dataset::new();
    let search_results = match store.list_memories(namespace, None, None).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(
                "federation dataset load failed for namespace '{}': {e}",
                namespace
            );
            return Err(FederationError::Storage(format!(
                "could not read namespace '{namespace}'"
            )));
        }
    };

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let structural_types: [&str; 10] = [
        "directory",
        "file",
        "markdown",
        "freshness_flag",
        "guard_event",
        "community_summary",
        "digital_twin",
        "digital_twin_schema",
        "action_type",
        "action_receipt",
    ];

    let meta_predicate = crate::rdf::namespace::field_predicate("metadata");
    // A public row's access list can still name other principals.
    let visible_to_predicate = crate::rdf::namespace::ns_predicate("visibleTo");

    for m in search_results {
        let payload = &m.payload;
        let meta = &payload.metadata;

        // Private: eligibility must be "shareable"
        if meta.get("eligibility").and_then(|v| v.as_str()) != Some("shareable") {
            continue;
        }

        // ReBAC restricted, by the shared check: a visible_to that is not a
        // list, or whose entries all fail to parse, counts as restricted.
        if crate::rebac::is_restricted(meta) {
            continue;
        }

        // Structural memory types
        if structural_types.contains(&payload.memory_type.as_str()) {
            continue;
        }

        // Task rows
        if payload.memory_type == "task" {
            continue;
        }

        // Retired: valid_to > 0 and <= now
        if let Some(v) = meta.get("valid_to").and_then(|v| v.as_i64()) {
            if v > 0 && v <= now {
                continue;
            }
        }

        // Archived
        if meta
            .get("archived")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            continue;
        }

        // Mesh-conflicting
        if crate::synaptic_mesh::conflict::is_conflicting_metadata(meta) {
            continue;
        }

        // Registry rows
        if crate::registry::is_registry_row(meta) {
            continue;
        }

        // Project surviving row
        let quads = memory_to_quads(&m.id, payload, namespace, Tier::Domain, 0);
        for q in quads {
            // Exclude raw metadata and access-list quads: the access list is
            // not served (other projected fields, such as user_id, still are)
            if q.predicate.as_str() == meta_predicate
                || q.predicate.as_str() == visible_to_predicate
            {
                continue;
            }
            if dataset.len() >= max_quads {
                return Ok((dataset, true));
            }
            dataset.insert(&q);
        }
    }

    Ok((dataset, false))
}

// ------------------------------------------------------------------
// Remote /sparql handler
// ------------------------------------------------------------------

/// Serialize an `oxrdf::Term` as a W3C SPARQL-results JSON term object.
fn term_to_json(term: &oxrdf::Term) -> serde_json::Value {
    use oxrdf::Term;
    match term {
        Term::NamedNode(nn) => serde_json::json!({ "type": "uri", "value": nn.as_str() }),
        Term::BlankNode(bn) => serde_json::json!({ "type": "bnode", "value": bn.as_str() }),
        Term::Literal(lit) => {
            let mut obj = serde_json::json!({ "type": "literal", "value": lit.value() });
            if let Some(lang) = lit.language() {
                obj["xml:lang"] = serde_json::json!(lang);
            } else if lit.datatype().as_str() != "http://www.w3.org/2001/XMLSchema#string" {
                obj["datatype"] = serde_json::json!(lit.datatype().as_str());
            }
            obj
        }
        Term::Triple(_) => serde_json::json!({ "type": "literal", "value": "<RDF-star triple>" }),
    }
}

/// Handles an inbound remote `/sparql` SPARQL request.
pub async fn handle_remote_sparql_request(
    query_str: &str,
    namespace: &str,
    host_header: Option<&str>,
    auth_header: Option<&str>,
    config: &FederationConfig,
    store: &crate::store::ladybug::LadybugStore,
) -> Result<FederationExecutionReport, FederationError> {
    // Host-header allowlist (security is enforced via served_hosts/served_namespaces
    // allowlists and bearer-token peers, not a boolean toggle).
    if !config.served_hosts.is_empty() {
        match host_header {
            Some(h) if config.served_hosts.iter().any(|s| s == h) => {}
            _ => {
                return Err(FederationError::Denied(
                    "host not in served_hosts allowlist".into(),
                ));
            }
        }
    }

    // Namespace filter
    if !config.served_namespaces.iter().any(|ns| ns == namespace) {
        return Err(FederationError::Denied(format!(
            "namespace {} not served",
            namespace
        )));
    }

    // Bearer auth (inbound peer credential): a peer row shipping a
    // bearer_token_env marks this endpoint as bearer-gated, and any supplied
    // Authorization header must match the configured expected token. An unset
    // or blank expected token never validates an arbitrary token (fail closed).
    let requires_bearer = config
        .service_peers
        .iter()
        .any(|p| !p.bearer_token_env.is_empty());
    let expected = std::env::var("NEUROSTRATA_FEDERATION_BEARER_TOKEN")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    match auth_header {
        Some(hdr) => {
            let token = hdr
                .strip_prefix("Bearer ")
                .or_else(|| hdr.strip_prefix("bearer "))
                .map(|rest| rest.trim())
                .unwrap_or("");
            if token.is_empty() {
                return Err(FederationError::Denied(
                    "malformed or empty Bearer Authorization header".into(),
                ));
            }
            let Some(expected) = expected else {
                return Err(FederationError::Denied(
                    "federation bearer token is not configured".into(),
                ));
            };
            if token != expected {
                return Err(FederationError::Denied("invalid Bearer token".into()));
            }
        }
        None if requires_bearer => {
            return Err(FederationError::Denied(
                "peer federation requires bearer auth".into(),
            ));
        }
        None => {}
    }

    // Custom NeuroStrata functions rejected remotely
    if contains_custom_neurostrata_function(query_str) {
        return Err(FederationError::CustomFunctionDenied(
            "ns:salience is local-only".into(),
        ));
    }

    // Parse
    let query = SparqlParser::new()
        .parse_query(query_str)
        .map_err(|e| FederationError::Parse(format!("{}", e)))?;

    // Project federated dataset
    let (dataset, mut truncated) =
        project_federated_sparql_dataset_async(namespace, store, config.max_dataset_quads).await?;

    // Evaluate (no custom functions registered)
    let evaluator = spareval::QueryEvaluator::new();
    let results = evaluator
        .prepare(&query)
        .execute(&dataset)
        .map_err(|e| FederationError::Evaluation(format!("{}", e)))?;

    // Build JSON report body, respecting max_solutions
    let body: String;
    let mut count = 0usize;
    let warnings = Vec::new();

    match results {
        spareval::QueryResults::Solutions(mut sol_iter) => {
            let mut collected = Vec::new();
            for item in sol_iter.by_ref() {
                if collected.len() >= config.max_solutions {
                    break;
                }
                collected.push(item);
            }
            count = collected.len();
            if count >= config.max_solutions && sol_iter.next().is_some() {
                truncated = true;
            }

            // Serialize in standard W3C application/sparql-results+json form:
            // {"head":{"vars":[...]},"results":{"bindings":[{"<var>":{"type":"uri"|"literal","value":"..."}}]}}
            let mut var_names: Vec<String> = Vec::new();
            for sol in collected.iter().flatten() {
                for v in sol.variables() {
                    let name = v.as_str().to_string();
                    if !var_names.contains(&name) {
                        var_names.push(name);
                    }
                }
            }
            let mut bindings: Vec<serde_json::Value> = Vec::new();
            for sol in collected.iter().flatten() {
                let mut binding = serde_json::Map::new();
                for v in sol.variables() {
                    if let Some(term) = sol.get(v.as_str()) {
                        binding.insert(v.as_str().to_string(), term_to_json(term));
                    }
                }
                bindings.push(serde_json::Value::Object(binding));
            }
            body = serde_json::json!({
                "head": { "vars": var_names },
                "results": { "bindings": bindings }
            })
            .to_string();
        }
        spareval::QueryResults::Boolean(b) => {
            body = format!(r#"{{"head":{{"vars":[]}},"boolean":{}}}"#, b);
        }
        spareval::QueryResults::Graph(mut triples) => {
            let mut bindings: Vec<serde_json::Value> = Vec::new();
            for item in triples.by_ref() {
                if bindings.len() >= config.max_solutions {
                    truncated = true;
                    break;
                }
                if let Ok(triple) = item {
                    let mut binding = serde_json::Map::new();
                    binding.insert(
                        "s".to_string(),
                        term_to_json(&oxrdf::Term::from(triple.subject)),
                    );
                    binding.insert(
                        "p".to_string(),
                        term_to_json(&oxrdf::Term::from(triple.predicate)),
                    );
                    binding.insert("o".to_string(), term_to_json(&triple.object));
                    bindings.push(serde_json::Value::Object(binding));
                }
            }
            count = bindings.len();
            body = serde_json::json!({
                "head": { "vars": ["s", "p", "o"] },
                "results": { "bindings": bindings }
            })
            .to_string();
        }
    }

    // SELECT queries above are serialized in the standard W3C
    // application/sparql-results+json format; Boolean and Graph bodies are
    // handled by the same contract (head/boolean, empty bindings).
    let mut report = FederationExecutionReport {
        body,
        solution_count: count,
        truncated,
        timed_out: false,
        warnings,
    };

    // Apply max_solutions cap on count (already capped by dataset projection,
    // but we enforce here symbolically).
    if count > config.max_solutions {
        report.truncated = true;
        report.solution_count = config.max_solutions;
        report.warnings.push(format!(
            "solutions truncated at max_solutions={}",
            config.max_solutions
        ));
    }

    Ok(report)
}

// ------------------------------------------------------------------
// Outbound SERVICE handler (spareval DefaultServiceHandler)
// ------------------------------------------------------------------

/// HTTP-backed `spareval::DefaultServiceHandler` for federated SERVICE queries.
pub struct HttpServiceHandler {
    pub config: FederationConfig,
}

impl spareval::DefaultServiceHandler for HttpServiceHandler {
    type Error = FederationError;

    fn handle(
        &self,
        service_name: &oxrdf::NamedNode,
        pattern: &GraphPattern,
        base_iri: Option<&oxiri::Iri<String>>,
    ) -> Result<spareval::QuerySolutionIter<'static>, FederationError> {
        self.execute(service_name, pattern, base_iri)
    }
}

impl HttpServiceHandler {
    /// Resolve the peer for a SERVICE endpoint IRI, fetch its result over HTTP
    /// and convert the SPARQL-results JSON into an owned solution iterator.
    pub fn execute(
        &self,
        service_name: &oxrdf::NamedNode,
        pattern: &GraphPattern,
        base_iri: Option<&oxiri::Iri<String>>,
    ) -> Result<spareval::QuerySolutionIter<'static>, FederationError> {
        let endpoint_str = service_name.as_str();
        let peer =
            self.config.service_peers.iter().find(|p| {
                p.endpoint_url.trim_end_matches('/') == endpoint_str.trim_end_matches('/')
            });
        let peer = match peer {
            Some(p) => p,
            None => {
                return Err(FederationError::Denied(format!(
                    "no peer configured for service {}",
                    endpoint_str
                )));
            }
        };
        let token = std::env::var(&peer.bearer_token_env)
            .map_err(|_| FederationError::Denied("bearer token env missing".into()))?;
        let inner_str = match base_iri {
            Some(iri) => format!("BASE <{}> SELECT * WHERE {{ {} }}", iri.as_str(), pattern),
            None => format!("SELECT * WHERE {{ {} }}", pattern),
        };
        let url = format!(
            "{}?namespace={}",
            peer.endpoint_url.trim_end_matches('/'),
            peer.remote_namespace
        );
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_millis(self.config.timeout_ms))
            .build()
            .map_err(|e| FederationError::Network(format!("{}", e)))?;
        let send_result = client
            .post(&url)
            .header("Authorization", format!("Bearer {}", token))
            .header("Content-Type", "application/sparql-query")
            .header("Accept", "application/sparql-results+json")
            .body(inner_str)
            .send();
        let resp = match send_result {
            Ok(r) => r,
            Err(e) if e.is_timeout() => {
                return Err(FederationError::Timeout(format!(
                    "peer {} did not answer within {}ms",
                    endpoint_str, self.config.timeout_ms
                )));
            }
            Err(e) => return Err(FederationError::Network(format!("{}", e))),
        };
        let status = resp.status();
        if !status.is_success() {
            return Err(FederationError::Network(format!(
                "remote returned status {}",
                status
            )));
        }
        let body_bytes = resp
            .bytes()
            .map_err(|e| FederationError::Network(format!("{}", e)))?;
        let parser =
            sparesults::QueryResultsParser::from_format(sparesults::QueryResultsFormat::Json);
        let output = parser
            .for_slice(&body_bytes)
            .map_err(|e| FederationError::Parse(format!("{}", e)))?;
        match output {
            sparesults::SliceQueryResultsParserOutput::Solutions(sol_parser) => {
                let variables: std::sync::Arc<[oxrdf::Variable]> =
                    sol_parser.variables().to_vec().into();
                let mut collected: Vec<
                    Result<sparesults::QuerySolution, spareval::QueryEvaluationError>,
                > = Vec::new();
                for item in sol_parser {
                    match item {
                        Ok(sol) => collected.push(Ok(sol)),
                        Err(e) => collected.push(Err(spareval::QueryEvaluationError::Service(
                            Box::new(FederationError::Parse(e.to_string())),
                        ))),
                    }
                }
                Ok(spareval::QuerySolutionIter::new(variables, collected))
            }
            sparesults::SliceQueryResultsParserOutput::Boolean(_) => {
                let variables: std::sync::Arc<[oxrdf::Variable]> = std::sync::Arc::new([]);
                Ok(spareval::QuerySolutionIter::new(
                    variables,
                    std::iter::empty(),
                ))
            }
        }
    }
}

// ------------------------------------------------------------------
// Tests
// ------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_service_clauses_top_level() {
        let query = SparqlParser::new()
            .parse_query("SELECT * WHERE { SERVICE <http://example.org/s> { ?s ?p ?o } }")
            .unwrap();
        let endpoints = inspect_service_clauses(&query).unwrap();
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].0, "http://example.org/s");
        assert!(!endpoints[0].1);
    }

    #[test]
    fn inspect_service_clauses_nested_rejected() {
        let query = SparqlParser::new()
            .parse_query("SELECT * WHERE { SERVICE <http://a/> { SERVICE <http://b/> {} } }")
            .unwrap();
        let res = inspect_service_clauses(&query);
        assert!(matches!(res, Err(FederationError::NestedServiceDenied)));
    }

    #[test]
    fn contains_custom_neurostrata_function_detects() {
        assert!(contains_custom_neurostrata_function(
            "SELECT * WHERE { ?s <urn:neurostrata:ns#salience> ?v }"
        ));
        assert!(contains_custom_neurostrata_function(
            "SELECT * WHERE { ?s ns:salience ?v }"
        ));
        assert!(!contains_custom_neurostrata_function(
            "SELECT * WHERE { ?s ?p ?o }"
        ));
    }

    #[test]
    fn federation_config_default() {
        let c = FederationConfig::default();
        assert_eq!(c.timeout_ms, 250);
        assert_eq!(c.max_solutions, 1000);
        assert_eq!(c.max_dataset_quads, 250_000);
        assert!(c.served_hosts.is_empty());
        assert!(c.served_namespaces.is_empty());
    }

    #[tokio::test]
    async fn a_restricted_or_malformed_access_list_keeps_a_row_out_of_the_federated_dataset() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = crate::store::ladybug::LadybugStore::for_testing(dir.path().join("db"), 4)
            .expect("store");
        crate::traits::VectorStore::init(&store, "fed")
            .await
            .expect("schema");
        let rows = [
            ("open-row", serde_json::json!({"eligibility": "shareable"})),
            (
                "star-row",
                serde_json::json!({"eligibility": "shareable", "visible_to": ["*"]}),
            ),
            (
                "listed-row",
                serde_json::json!({"eligibility": "shareable", "visible_to": ["alice"]}),
            ),
            (
                "string-row",
                serde_json::json!({"eligibility": "shareable", "visible_to": "alice"}),
            ),
            (
                "object-row",
                serde_json::json!({"eligibility": "shareable", "visible_to": {"principal": "alice"}}),
            ),
            (
                "empty-list-row",
                serde_json::json!({"eligibility": "shareable", "visible_to": []}),
            ),
            (
                "object-star-row",
                serde_json::json!({"eligibility": "shareable", "visible_to": [
                    {"principal": "*", "role": "viewer"},
                    {"principal": "alice", "role": "owner"}
                ]}),
            ),
            (
                "null-row",
                serde_json::json!({"eligibility": "shareable", "visible_to": null}),
            ),
            (
                "number-row",
                serde_json::json!({"eligibility": "shareable", "visible_to": 7}),
            ),
            (
                "bad-entries-row",
                serde_json::json!({"eligibility": "shareable", "visible_to": [7, null]}),
            ),
        ];
        for (id, metadata) in rows {
            let payload = crate::traits::MemoryPayload {
                content: format!("federation row {id}"),
                user_id: "alice".to_string(),
                memory_type: "fact".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata,
            };
            crate::traits::VectorStore::upsert(&store, "fed", id, vec![0.1; 4], payload)
                .await
                .expect("seed row");
        }
        let (dataset, truncated) = project_federated_sparql_dataset_async("fed", &store, 10_000)
            .await
            .expect("dataset");
        assert!(!truncated);
        let subjects: Vec<String> = dataset.iter().map(|q| q.subject.to_string()).collect();
        let served = |id: &str| {
            let iri = format!("<urn:neurostrata:memory:{id}>");
            subjects.contains(&iri)
        };
        let visible_to = crate::rdf::namespace::ns_predicate("visibleTo");
        assert!(
            dataset.iter().all(|q| q.predicate.as_str() != visible_to),
            "no access-list quad is served"
        );
        for id in ["open-row", "star-row", "empty-list-row", "object-star-row"] {
            assert!(served(id), "{id} must be served: {subjects:?}");
        }
        for id in [
            "listed-row",
            "string-row",
            "object-row",
            "null-row",
            "number-row",
            "bad-entries-row",
        ] {
            assert!(!served(id), "{id} must stay out: {subjects:?}");
        }
    }

    /// A store whose read fails (here: no schema was ever created) gives an
    /// error, never an empty, complete result.
    #[tokio::test]
    async fn a_failed_store_read_is_an_error_not_an_empty_result() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = crate::store::ladybug::LadybugStore::for_testing(dir.path().join("db"), 4)
            .expect("store");
        let projected = project_federated_sparql_dataset_async("fed", &store, 10_000).await;
        assert!(
            matches!(projected, Err(FederationError::Storage(_))),
            "{:?}",
            projected.map(|(d, t)| (d.len(), t))
        );
        let config = FederationConfig {
            served_namespaces: vec!["fed".into()],
            ..FederationConfig::default()
        };
        let reply =
            handle_remote_sparql_request("ASK { ?s ?p ?o }", "fed", None, None, &config, &store)
                .await;
        assert!(
            matches!(reply, Err(FederationError::Storage(_))),
            "{:?}",
            reply.map(|r| r.body)
        );
    }

    /// Both routes reply with ok: false and the store error, never an empty
    /// result: the MCP route end to end, the daemon through the same reply.
    #[tokio::test]
    async fn a_failed_store_read_reaches_both_routes_as_ok_false() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = crate::store::ladybug::LadybugStore::for_testing(dir.path().join("db"), 4)
            .expect("store");
        let store: std::sync::Arc<dyn crate::traits::VectorStore> = std::sync::Arc::new(store);
        let reply = crate::server::handle_sparql_query(
            &serde_json::json!({
                "query": "ASK { ?s ?p ?o }",
                "namespace": "fed",
                "federated": true
            }),
            store,
        )
        .await;
        let reply: serde_json::Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(reply["ok"], serde_json::json!(false), "{reply}");
        assert!(
            reply["error"]
                .as_str()
                .is_some_and(|e| e.starts_with("Store read failed")),
            "{reply}"
        );
        let daemon = federation_error_reply(&FederationError::Storage("x".into()));
        assert_eq!(
            daemon,
            serde_json::json!({"ok": false, "error": "Store read failed: x"})
        );
    }

    #[test]
    fn federation_config_allowlists() {
        // Unserved namespace/host allowlists remain the security surface.
        let cfg = FederationConfig {
            served_namespaces: vec!["served".into()],
            served_hosts: vec!["peer".into()],
            ..FederationConfig::default()
        };
        assert!(cfg.served_namespaces.contains(&"served".to_string()));
        assert!(!cfg.served_namespaces.contains(&"other".to_string()));
        assert!(cfg.served_hosts.contains(&"peer".to_string()));
    }

    #[test]
    fn federation_config_from_env_parses_peers_and_allowlists() {
        let _lock = crate::rebac::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _ns = crate::rebac::tests::EnvGuard::set(
            "NEUROSTRATA_SPARQL_SERVED_NAMESPACES",
            " ns-a, ns-b ,, ",
        );
        let _hosts = crate::rebac::tests::EnvGuard::set(
            "NEUROSTRATA_SPARQL_SERVED_HOSTS",
            "peer-1, peer-2,,",
        );
        let _peers = crate::rebac::tests::EnvGuard::set(
            "NEUROSTRATA_SPARQL_SERVICE_PEERS",
            "http://peer:34343/sparql, ns-remote ,MY_PEER_TOKEN ; http://peer2/sparql ,ns-two, ; ,skip-me,TOK",
        );
        let cfg = FederationConfig::from_env();
        assert_eq!(cfg.served_namespaces, vec!["ns-a", "ns-b"]);
        assert_eq!(cfg.served_hosts, vec!["peer-1", "peer-2"]);
        assert_eq!(cfg.service_peers.len(), 2);
        assert_eq!(
            cfg.service_peers[0].endpoint_url,
            "http://peer:34343/sparql"
        );
        assert_eq!(cfg.service_peers[0].remote_namespace, "ns-remote");
        assert_eq!(cfg.service_peers[0].bearer_token_env, "MY_PEER_TOKEN");
        assert_eq!(cfg.service_peers[1].endpoint_url, "http://peer2/sparql");
        assert_eq!(cfg.service_peers[1].remote_namespace, "ns-two");
        assert_eq!(cfg.service_peers[1].bearer_token_env, "");
        // Budgets keep defaults.
        assert_eq!(cfg.timeout_ms, 250);
        assert_eq!(cfg.max_solutions, 1000);
        assert_eq!(cfg.max_dataset_quads, 250_000);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // ENV_LOCK held across await in tests; matches daemon.rs env tests
    async fn bearer_auth_fails_closed_when_expected_token_missing() {
        let _lock = crate::rebac::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _token = crate::rebac::tests::EnvGuard::unset("NEUROSTRATA_FEDERATION_BEARER_TOKEN");
        let dir = tempfile::tempdir().expect("temp dir");
        let store = crate::store::ladybug::LadybugStore::for_testing(dir.path().join("db"), 4)
            .expect("store");
        crate::traits::VectorStore::init(&store, "fed-auth")
            .await
            .expect("schema");
        let config = FederationConfig {
            served_namespaces: vec!["fed-auth".into()],
            ..FederationConfig::default()
        };
        let reply = handle_remote_sparql_request(
            "ASK { ?s ?p ?o }",
            "fed-auth",
            None,
            Some("Bearer arbitrary"),
            &config,
            &store,
        )
        .await;
        assert!(
            matches!(reply, Err(FederationError::Denied(_))),
            "{:?}",
            reply.map(|r| r.body)
        );
    }
}
