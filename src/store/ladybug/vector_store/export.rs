use crate::store::ladybug::{
    LadybugStore, QUARANTINE_NAMESPACE, RowResult, all_active_generations, is_retired_at,
};
use anyhow::Result;

impl LadybugStore {
    pub(super) async fn export_graph_body(
        &self,
        include_retired: bool,
        include_archived: bool,
        project_contexts: &std::collections::HashMap<String, std::path::PathBuf>,
        anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
    ) -> Result<serde_json::Value> {
        let project_contexts = project_contexts.clone();
        let anchor_override = anchor_override.cloned();
        self.with_conn(move |conn| {
            let now = chrono::Utc::now().timestamp();

            // 1. Fetch all nodes. Generation-scoped nodes from a superseded
            //    generation are dropped against the live `(namespace, gen)`
            //    set read once below, matching `list`'s superseded filter.
            let mut nodes = Vec::new();
            let mut retired_ids = std::collections::HashSet::new();
            // Every id actually pushed into `nodes`: edges must never dangle
            // toward an unexported, superseded, archived or conflicting row.
            let mut exported_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
            let active_gens = all_active_generations(conn);
            let query_nodes = "MATCH (n:Memory) RETURN n.id, n.namespace, n.memory_type, n.content, n.location, n.metadata;";
            let result_nodes = conn.query(query_nodes)?;

            for row in result_nodes {
                let row = row.row_result()?;
                let id = if let lbug::Value::String(s) = &row[0] { s.clone() } else { continue };
                let namespace = if let lbug::Value::String(s) = &row[1] { s.clone() } else { "global".to_string() };
                // Recovery-only rows are never exported: their owner could not
                // be established, so exposing them as tenant graph data is
                // wrong even when `include_archived` is requested.
                if namespace == QUARANTINE_NAMESPACE {
                    continue;
                }
                let memory_type = if let lbug::Value::String(s) = &row[2] { s.clone() } else { "unknown".to_string() };
                let content = if let lbug::Value::String(s) = &row[3] { s.clone() } else { "".to_string() };
                let location = if let lbug::Value::String(s) = &row[4] { s.clone() } else { "".to_string() };

                // A generation-scoped node whose `(namespace, generation)` is not
                // live was superseded: excluded from the export and its edges
                // dropped below (via `retired_ids`), exactly as `list` does.
                if let Some((_, generation_no, _)) = crate::parser::ingest::split_scoped_id(&id) {
                    if !active_gens.contains(&(namespace.clone(), generation_no)) {
                        retired_ids.insert(id.clone());
                        continue;
                    }
                }

                let mut absolute_path = "".to_string();
                let mut domain = None;
                let mut retired = false;
                let mut full_metadata = serde_json::json!({});
                let mut superseded_by = serde_json::Value::Null;

                if let lbug::Value::String(metadata_str) = &row[5] {
                    if let Ok(metadata_val) = serde_json::from_str::<serde_json::Value>(metadata_str) {
                        retired = is_retired_at(&metadata_val, now);
                        if let Some(abs_path) = metadata_val.get("absolute_path").and_then(|v| v.as_str()) {
                            absolute_path = abs_path.to_string();
                        }
                        if let Some(d) = metadata_val.get("domain").and_then(|v| v.as_str()) {
                            domain = Some(d.to_string());
                        }
                        superseded_by = metadata_val.get("superseded_by").cloned().unwrap_or(serde_json::Value::Null);
                        full_metadata = metadata_val;
                    }
                }

                // Track retired ids so edges can be filtered below.
                if retired {
                    retired_ids.insert(id.clone());
                }

                absolute_path = crate::source_context::export_absolute_path(
                    &location,
                    &absolute_path,
                    &full_metadata,
                    &project_contexts,
                    anchor_override.as_ref(),
                );

                if !include_retired && retired {
                    continue;
                }
                // The tombstone filter mirrors the read surfaces: by default
                // an archived row stays out of the export, with the same
                // escape hatch the operator gets in search/snapshot. Edges
                // incident on an excluded node are dropped below.
                let archived = full_metadata
                    .get("archived")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !include_archived && archived {
                    retired_ids.insert(id.clone());
                    continue;
                }
                // Conflicting mesh rows are suppressed from the effective view
                // (spec §"Concurrent merge policy"): the same shared helper the
                // search/snapshot read paths ask, so the three surfaces can
                // never disagree. No escape hatch — an unresolved conflict is
                // never served until it is resolved.
                if crate::synaptic_mesh::conflict::is_conflicting_metadata(&full_metadata) {
                    retired_ids.insert(id.clone());
                    continue;
                }

                exported_ids.insert(id.clone());
                nodes.push(serde_json::json!({
                    "id": id,
                    "namespace": namespace,
                    "memory_type": memory_type,
                    "content": content,
                    "location": location,
                    "absolute_path": absolute_path,
                    "domain": domain,
                    // The graph is not a text dump: the declarative anchors and
                    // the lineage marker travel with the node (guinea-pig BUG-6
                    // and BUG-7). `superseded` is the live-layer concept that
                    // search already hides by; `superseded_by` names the row
                    // that replaced it.
                    "metadata": full_metadata,
                    "superseded": retired,
                    "superseded_by": superseded_by,
                }));
            }

            // 2. Fetch all edges, filtering out any incident on a retired node
            //    in active view.
            let mut links = Vec::new();

            // RELATES_TO
            let query_relates = "MATCH (a:Memory)-[r:RELATES_TO]->(b:Memory) RETURN a.id, b.id;";
            let res_relates = conn.query(query_relates)?;
            for row in res_relates {
                let row = row.row_result()?;
                let source = if let lbug::Value::String(s) = &row[0] { s.clone() } else { continue };
                let target = if let lbug::Value::String(s) = &row[1] { s.clone() } else { continue };
                if !include_retired && (retired_ids.contains(&source) || retired_ids.contains(&target)) {
                    continue;
                }
                if !exported_ids.contains(&source) || !exported_ids.contains(&target) {
                    continue;
                }
                links.push(serde_json::json!({
                    "source": source,
                    "target": target,
                    "type": "RELATES_TO"
                }));
            }

            // CONTAINS
            let query_contains = "MATCH (a:Memory)-[r:CONTAINS]->(b:Memory) RETURN a.id, b.id;";
            let res_contains = conn.query(query_contains)?;
            for row in res_contains {
                let row = row.row_result()?;
                let source = if let lbug::Value::String(s) = &row[0] { s.clone() } else { continue };
                let target = if let lbug::Value::String(s) = &row[1] { s.clone() } else { continue };
                if !include_retired && (retired_ids.contains(&source) || retired_ids.contains(&target)) {
                    continue;
                }
                if !exported_ids.contains(&source) || !exported_ids.contains(&target) {
                    continue;
                }
                links.push(serde_json::json!({
                    "source": source,
                    "target": target,
                    "type": "CONTAINS"
                }));
            }

            // GOVERNS
            let query_governs = "MATCH (a:Memory)-[r:GOVERNS]->(b:Memory) RETURN a.id, b.id;";
            let res_governs = conn.query(query_governs)?;
            for row in res_governs {
                let row = row.row_result()?;
                let source = if let lbug::Value::String(s) = &row[0] { s.clone() } else { continue };
                let target = if let lbug::Value::String(s) = &row[1] { s.clone() } else { continue };
                if !include_retired && (retired_ids.contains(&source) || retired_ids.contains(&target)) {
                    continue;
                }
                if !exported_ids.contains(&source) || !exported_ids.contains(&target) {
                    continue;
                }
                links.push(serde_json::json!({
                    "source": source,
                    "target": target,
                    "type": "GOVERNS"
                }));
            }

            // EXTRACTED_FROM (vocabulary v10): the consolidation edge a completed
            // task left behind. Without it the export loses the very link the
            // done-funnel exists to create.
            let query_extracted = "MATCH (a:Memory)-[r:EXTRACTED_FROM]->(b:Memory) RETURN a.id, b.id;";
            let res_extracted = conn.query(query_extracted)?;
            for row in res_extracted {
                let row = row.row_result()?;
                let source = if let lbug::Value::String(s) = &row[0] { s.clone() } else { continue };
                let target = if let lbug::Value::String(s) = &row[1] { s.clone() } else { continue };
                if !include_retired && (retired_ids.contains(&source) || retired_ids.contains(&target)) {
                    continue;
                }
                if !exported_ids.contains(&source) || !exported_ids.contains(&target) {
                    continue;
                }
                links.push(serde_json::json!({
                    "source": source,
                    "target": target,
                    "type": "EXTRACTED_FROM"
                }));
            }

            // DEPENDS_ON (vocabulary v10): module dependency edges.
            let query_depends = "MATCH (a:Memory)-[r:DEPENDS_ON]->(b:Memory) RETURN a.id, b.id;";
            let res_depends = conn.query(query_depends)?;
            for row in res_depends {
                let row = row.row_result()?;
                let source = if let lbug::Value::String(s) = &row[0] { s.clone() } else { continue };
                let target = if let lbug::Value::String(s) = &row[1] { s.clone() } else { continue };
                if !include_retired && (retired_ids.contains(&source) || retired_ids.contains(&target)) {
                    continue;
                }
                if !exported_ids.contains(&source) || !exported_ids.contains(&target) {
                    continue;
                }
                links.push(serde_json::json!({
                    "source": source,
                    "target": target,
                    "type": "DEPENDS_ON"
                }));
            }

            Ok(serde_json::json!({
                "nodes": nodes,
                "links": links
            }))
        })
        .await
    }
}
