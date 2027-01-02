//! Shared request handler for `neurostrata_ontology_catalog` (MCP),
//! `POST /ontology-catalog` (Daemon), and `neurostrata-mcp ontology-catalog`
//! (CLI).
//!
//! One handler parses every surface's arguments into the same bounded request
//! and calls the same store methods, so the three phone lines cannot drift
//! apart in fields, defaults or authorization.

use crate::store::ladybug::LadybugStore;
use crate::store::ontology_catalog::{
    CatalogAction, CatalogProjectMode, CatalogProjectSource, CatalogReadRequest,
};
use crate::traits::VectorStore;
use serde_json::{Value, json};
use std::sync::Arc;

/// Longest accepted graph IRI, source id or prefix filter. Managed IRIs are
/// short; a megabyte-long filter is an allocation attack, not a query.
const MAX_CATALOG_FILTER_CHARS: usize = 4096;

fn bounded_filter(value: Option<&Value>, field: &str) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.chars().count() <= MAX_CATALOG_FILTER_CHARS => {
            Ok(Some(text.clone()))
        }
        Some(Value::String(_)) => Err(format!("{field} exceeds its length limit")),
        Some(_) => Err(format!("{field} must be a string")),
    }
}

fn bounded_limit(value: Option<&Value>) -> Result<Option<u32>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|limit| u32::try_from(limit).ok())
            .map(Some)
            .ok_or_else(|| "limit must be a non-negative 32-bit integer".to_string()),
        Some(_) => Err("limit must be an integer".to_string()),
    }
}

fn bounded_bool(value: Option<&Value>, field: &str) -> Result<bool, String> {
    match value {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(format!("{field} must be a boolean")),
    }
}

fn error_reply(message: &str) -> String {
    json!({"ok": false, "error": message}).to_string()
}

/// Dispatch a `neurostrata_ontology_catalog` request with the
/// runtime-authenticated principal.
pub async fn handle_ontology_catalog(arguments: &Value, store: Arc<dyn VectorStore>) -> String {
    handle_ontology_catalog_with_principal(
        arguments,
        &crate::server::current_authenticated_principal(),
        store,
    )
    .await
}

/// Dispatch a `neurostrata_ontology_catalog` request with an explicit
/// authenticated principal and its optional client-requested delegation.
pub async fn handle_ontology_catalog_with_principal(
    arguments: &Value,
    authenticated_principal: &str,
    store: Arc<dyn VectorStore>,
) -> String {
    if !arguments.is_object() {
        return error_reply("ontology-catalog arguments must be a JSON object");
    }
    let Some(namespace_raw) = arguments
        .get("namespace")
        .and_then(|value| value.as_str())
        .filter(|namespace| !namespace.trim().is_empty())
    else {
        return error_reply("namespace required");
    };
    if let Err(error) = crate::server::check_namespace_arg(namespace_raw) {
        return error_reply(&error);
    }
    let Some(action_raw) = arguments.get("action").and_then(|value| value.as_str()) else {
        return error_reply("action required ('status', 'verify', 'project' or 'graphs')");
    };
    let Some(action) = CatalogAction::parse(action_raw) else {
        return error_reply("unknown action: expected 'status', 'verify', 'project' or 'graphs'");
    };
    let requested_principal = arguments.get("principal").and_then(|value| value.as_str());
    let principal = crate::rebac::resolve_principal(authenticated_principal, requested_principal);

    let namespace = crate::server::resolve_namespace(&store, namespace_raw).await;
    let Some(ladybug_store) =
        crate::traits::VectorStore::as_any(store.as_ref()).downcast_ref::<LadybugStore>()
    else {
        return error_reply("ontology catalog requires LadybugStore backend");
    };

    let request = match action {
        CatalogAction::Status => {
            let include_graphs =
                match bounded_bool(arguments.get("include_graphs"), "include_graphs") {
                    Ok(flag) => flag,
                    Err(error) => return error_reply(&error),
                };
            let limit = match bounded_limit(arguments.get("limit")) {
                Ok(limit) => limit,
                Err(error) => return error_reply(&error),
            };
            CatalogReadRequest::status(include_graphs, limit)
        }
        CatalogAction::Verify => {
            let graph_iri = match bounded_filter(arguments.get("graph_iri"), "graph_iri") {
                Ok(value) => value,
                Err(error) => return error_reply(&error),
            };
            let source_id = match bounded_filter(arguments.get("source_id"), "source_id") {
                Ok(value) => value,
                Err(error) => return error_reply(&error),
            };
            CatalogReadRequest::verify(graph_iri, source_id)
        }
        CatalogAction::Graphs => {
            let prefix = match bounded_filter(arguments.get("prefix"), "prefix") {
                Ok(value) => value,
                Err(error) => return error_reply(&error),
            };
            let limit = match bounded_limit(arguments.get("limit")) {
                Ok(limit) => limit,
                Err(error) => return error_reply(&error),
            };
            CatalogReadRequest::graphs(prefix, limit)
        }
        CatalogAction::Project => {
            let mode = match arguments.get("mode") {
                None | Some(Value::Null) => CatalogProjectMode::Reconcile,
                Some(Value::String(text)) => match CatalogProjectMode::parse(text) {
                    Some(mode) => mode,
                    None => return error_reply("mode must be 'reconcile' or 'rebuild'"),
                },
                Some(_) => return error_reply("mode must be a string"),
            };
            let source = match arguments.get("source") {
                None | Some(Value::Null) => CatalogProjectSource::All,
                Some(Value::String(text)) => match CatalogProjectSource::parse(text) {
                    Some(source) => source,
                    None => {
                        return error_reply(
                            "source must be 'all', 'embedded', 'registry' or 'ontology_memory'",
                        );
                    }
                },
                Some(_) => return error_reply("source must be a string"),
            };
            let reply = match ladybug_store
                .ontology_catalog_project(&namespace, mode, source, &principal)
                .await
            {
                Ok(reply) => reply,
                Err(error) => return error_reply(&error.to_string()),
            };
            return reply.to_string();
        }
    };

    match ladybug_store
        .ontology_catalog_read(&namespace, request, &principal)
        .await
    {
        Ok(reply) => reply.to_string(),
        Err(error) => error_reply(&error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::MemoryPayload;

    const NS: &str = "probe";

    async fn test_store() -> (tempfile::TempDir, Arc<dyn VectorStore>) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store =
            LadybugStore::for_testing(dir.path().join("db"), 4).expect("open temp database");
        store.init(NS).await.expect("create the schema");
        (dir, Arc::new(store))
    }

    async fn put_registry(store: &Arc<dyn VectorStore>, owner: &str, shapes: Option<&str>) {
        let mut metadata = crate::registry::registry_metadata(&["auth".to_string()]);
        if let Some(shapes) = shapes {
            metadata["shacl_shapes"] = json!(shapes);
        }
        let payload = MemoryPayload {
            content: crate::registry::registry_content(NS),
            user_id: owner.to_string(),
            memory_type: "context".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata,
        };
        store
            .upsert(
                NS,
                &crate::registry::registry_row_id(NS),
                vec![0.1, 0.2, 0.3, 0.4],
                payload,
            )
            .await
            .expect("seed the registry row");
    }

    /// `(SchemaEntry, ManagedNamespace, Statement)` row counts. An absent
    /// catalog table reads as zero: the read surfaces must not create it.
    async fn catalog_counts(store: &Arc<dyn VectorStore>) -> (i64, i64, i64) {
        let store = crate::traits::VectorStore::as_any(store.as_ref())
            .downcast_ref::<LadybugStore>()
            .expect("ladybug store");
        store
            .with_conn(|conn| {
                let count = |table: &str| -> i64 {
                    conn.query(&format!("MATCH (n:{table}) RETURN count(n)"))
                        .ok()
                        .and_then(|mut rows| rows.next())
                        .and_then(|row| row.ok())
                        .map(|row| format!("{}", row[0]).parse::<i64>().unwrap_or(0))
                        .unwrap_or(0)
                };
                let statements = conn
                    .query("MATCH ()-[s:Statement]->() RETURN count(s)")
                    .ok()
                    .and_then(|mut rows| rows.next())
                    .and_then(|row| row.ok())
                    .map(|row| format!("{}", row[0]).parse::<i64>().unwrap_or(0))
                    .unwrap_or(0);
                Ok((count("SchemaEntry"), count("ManagedNamespace"), statements))
            })
            .await
            .expect("read catalog counts")
    }

    async fn dispatch(args: &Value, principal: &str, store: &Arc<dyn VectorStore>) -> Value {
        let text = handle_ontology_catalog_with_principal(args, principal, store.clone()).await;
        serde_json::from_str(&text)
            .unwrap_or_else(|error| panic!("reply is JSON ({error}): {text}"))
    }

    #[tokio::test]
    async fn ontology_catalog_project_requires_editor_or_admin() {
        let (_dir, store) = test_store().await;
        put_registry(&store, "owner", None).await;
        let before = catalog_counts(&store).await;
        let args = json!({"namespace": NS, "action": "project", "source": "all"});

        let denied = dispatch(&args, "viewer", &store).await;
        assert_eq!(denied["ok"], json!(false), "{denied}");
        assert_eq!(denied["error"]["code"], json!("FORBIDDEN"), "{denied}");
        assert_eq!(
            catalog_counts(&store).await,
            before,
            "a denied project creates no SchemaEntry or projection row"
        );

        let allowed = dispatch(&args, "owner", &store).await;
        assert_eq!(allowed["ok"], json!(true), "{allowed}");
        assert_eq!(allowed["action"], json!("project"), "{allowed}");
        assert!(
            catalog_counts(&store).await.0 > before.0,
            "the owner's project registers the embedded manifest"
        );

        let admin = dispatch(&args, "admin", &store).await;
        assert_eq!(admin["ok"], json!(true), "{admin}");
    }

    #[tokio::test]
    async fn ontology_catalog_refuses_quarantine_namespace() {
        let (_dir, store) = test_store().await;
        let before = catalog_counts(&store).await;
        for args in [
            json!({"namespace": "_quarantine", "action": "status"}),
            json!({"namespace": "_quarantine", "action": "verify"}),
            json!({"namespace": "_quarantine", "action": "graphs"}),
            json!({"namespace": "_quarantine", "action": "project"}),
        ] {
            let reply = dispatch(&args, "admin", &store).await;
            assert_eq!(reply["ok"], json!(false), "{reply}");
            assert_eq!(
                reply["error"]["code"],
                json!("QUARANTINE_NAMESPACE"),
                "{reply}"
            );
        }
        assert_eq!(
            catalog_counts(&store).await,
            before,
            "a refused quarantine request creates no SchemaEntry or projection row"
        );
    }

    #[tokio::test]
    async fn ontology_catalog_cli_daemon_mcp_share_handler_shape() {
        let (_dir, store) = test_store().await;
        let shapes = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n<http://example.org/Shape> a sh:NodeShape .\n";
        put_registry(&store, "owner", Some(shapes)).await;

        // The MCP tool passes its arguments object; the CLI builds the same
        // object through the shared converter; the daemon route hands the
        // same JSON to the same `handle_ontology_catalog_with_principal`.
        let cases = [
            (
                json!({"namespace": NS, "action": "status", "include_graphs": true, "limit": 2}),
                crate::OntologyCatalogCommands::Status {
                    namespace: NS.to_string(),
                    include_graphs: true,
                    limit: Some(2),
                    principal: None,
                },
            ),
            (
                json!({"namespace": NS, "action": "graphs", "prefix": "urn:neurostrata:ontology:", "limit": 3}),
                crate::OntologyCatalogCommands::Graphs {
                    namespace: NS.to_string(),
                    prefix: Some("urn:neurostrata:ontology:".to_string()),
                    limit: Some(3),
                    principal: None,
                },
            ),
            (
                json!({"namespace": NS, "action": "verify", "source_id": "registry"}),
                crate::OntologyCatalogCommands::Verify {
                    namespace: NS.to_string(),
                    graph_iri: None,
                    source_id: Some("registry".to_string()),
                    principal: None,
                },
            ),
        ];
        for (mcp_args, cli_command) in cases {
            let cli_args = crate::ontology_catalog_command_to_json(&cli_command);
            assert_eq!(mcp_args, cli_args, "the CLI builds the MCP arguments");
            let mcp_reply = dispatch(&mcp_args, "owner", &store).await;
            let daemon_reply = dispatch(&cli_args, "owner", &store).await;
            assert_eq!(mcp_reply, daemon_reply);
            assert_eq!(mcp_reply["action"], mcp_args["action"]);
            assert_eq!(mcp_reply["namespace"], json!(NS));
            assert!(mcp_reply.get("initialized").is_some(), "{mcp_reply}");
            assert!(mcp_reply.get("ok").is_some(), "{mcp_reply}");
        }
    }

    /// Capability witness: the production `project` handler writes the
    /// namespace-scoped managed graph, and the production `status` handler
    /// still reports it after the store is dropped and reopened.
    #[tokio::test]
    async fn capability_fixture_ontology_catalog_survives_reopen() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("db");
        {
            let store: Arc<dyn VectorStore> =
                Arc::new(LadybugStore::for_testing(db.clone(), 4).expect("open temp database"));
            store.init(NS).await.expect("create the schema");
            let shapes = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n<http://example.org/Shape> a sh:NodeShape .\n";
            put_registry(&store, "owner", Some(shapes)).await;

            // Rebuild forces the write path: the seed upsert already
            // projected the registry graph, so a reconcile would only skip it.
            let projected = dispatch(
                &json!({"namespace": NS, "action": "project", "source": "registry", "mode": "rebuild"}),
                "owner",
                &store,
            )
            .await;
            assert_eq!(
                projected["ok"],
                json!(true),
                "ONTOLOGY_CATALOG_FIXTURE_MISSING: project failed: {projected}"
            );
            let graphs = projected["projected"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            assert!(
                graphs.iter().any(|graph| graph
                    .as_str()
                    .is_some_and(|iri| iri.starts_with("urn:neurostrata:ontology:probe:"))),
                "ONTOLOGY_CATALOG_FIXTURE_MISSING: project wrote no namespace-scoped graph: {projected}"
            );
        }

        let reopened: Arc<dyn VectorStore> =
            Arc::new(LadybugStore::for_testing(db.clone(), 4).expect("reopen temp database"));
        let status = dispatch(
            &json!({"namespace": NS, "action": "status", "include_graphs": true}),
            "owner",
            &reopened,
        )
        .await;
        assert_eq!(
            status["ok"],
            json!(true),
            "ONTOLOGY_CATALOG_FIXTURE_MISSING: status failed after reopen: {status}"
        );
        let graphs = status["graphs"].as_array().cloned().unwrap_or_default();
        assert!(
            graphs.iter().any(|entry| entry["graph_iri"]
                .as_str()
                .is_some_and(|iri| iri.starts_with("urn:neurostrata:ontology:probe:"))),
            "ONTOLOGY_CATALOG_FIXTURE_MISSING: reopened status lost the namespace-scoped graph: {status}"
        );
    }
}
