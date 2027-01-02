//! Memory handlers extracted from server.rs (R28 structural split).
//!
//! These handlers are reachable from `tools/call` via the MCP tool surface,
//! the daemon's HTTP routes, and the CLI. Living here keeps one implementation
//! so the surfaces cannot drift from each other.

use crate::server::format_memory;
use crate::traits::VectorStore;
use serde_json::Value;
use std::sync::Arc;

#[cfg(test)]
pub async fn handle_get_memory(arguments: Value, store: Arc<dyn VectorStore>) -> String {
    match handle_get_memory_result(arguments, store).await {
        Ok(text) | Err(text) => text,
    }
}

pub async fn handle_get_memory_result(
    arguments: Value,
    store: Arc<dyn VectorStore>,
) -> Result<String, String> {
    let id = match arguments.get("id").and_then(|v| v.as_str()) {
        Some(i) => i,
        None => {
            return Err(
                "Missing 'id' parameter. Ids are returned by neurostrata_search_memory."
                    .to_string(),
            );
        }
    };
    let namespace = match arguments.get("namespace").and_then(|v| v.as_str()) {
        Some(n) => n,
        None => return Err("ERROR [NAMESPACE]: 'namespace' is missing. You MUST explicitly provide the namespace the memory lives in.".to_string()),
    };
    // Format validation must precede any store access: resolve_namespace lists
    // the catalog. Caller namespaces use the strict DR-1 rule; ids accept the
    // bare file paths earlier releases persisted while new writes stay strict.
    if let Err(e) = crate::domain::validate_namespace(namespace) {
        return Err(e.to_string());
    }
    if let Err(e) = crate::domain::validate_id_for_read(id) {
        return Err(e.to_string());
    }
    let namespace = crate::server::resolve_namespace(&store, namespace).await;
    if let Err(e) = crate::domain::validate_id_for_namespace(id, &namespace) {
        return Err(e.to_string());
    }
    let namespace = namespace.as_str();
    let principal = crate::server::resolve_request_principal(
        arguments.get("principal").and_then(|v| v.as_str()),
    );

    match crate::server::lookup_effective_row(store.as_ref(), namespace, id).await {
        Ok(Some((effective_id, _, payload)))
            if crate::rebac::can_read_memory(&principal, &payload.user_id, &payload.metadata) =>
        {
            let store_clone = store.clone();
            let ns_clone = namespace.to_string();
            let id_clone = effective_id.clone();
            tokio::spawn(crate::store::ladybug::as_current_caller(async move {
                if let Err(e) = store_clone
                    .increment_access_count(&ns_clone, &id_clone)
                    .await
                {
                    tracing::warn!(
                        "increment_access_count failed for {}:{}: {e}",
                        ns_clone,
                        id_clone
                    );
                }
            }));
            if !crate::recall_metrics::record_promotion(namespace, &effective_id) {
                // The metric records "was this id recently recalled?" and a
                // miss is a normal outcome, not an error -- so it is a
                // debug note, not a warn.
                tracing::debug!(
                    "record_promotion recorded no promotion for {}:{} (not in the recent-recall window)",
                    namespace,
                    effective_id
                );
            }
            Ok(format_memory(&effective_id, &payload))
        }
        Ok(Some(_)) | Ok(None) => Ok(format!(
            "No memory with id '{}' in namespace '{}'. Ids come from neurostrata_search_memory; check the namespace with neurostrata_list_namespaces.",
            id, namespace
        )),
        Err(e) => Err(format!("Failed to read memory '{}': {}", id, e)),
    }
}

pub async fn handle_list_namespaces_result(store: Arc<dyn VectorStore>) -> Result<String, String> {
    match store.list_namespaces().await {
        Ok(namespaces) => {
            if namespaces.is_empty() {
                Ok("No namespaces found. Ingest a directory to create one.".to_string())
            } else {
                let mut out = String::new();
                for ns in namespaces {
                    out.push_str(&ns);
                    out.push('\n');
                }
                Ok(out.trim_end().to_string())
            }
        }
        Err(e) => Err(format!("Failed to list namespaces: {}", e)),
    }
}
