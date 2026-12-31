use crate::store::ladybug::RowResult;
use lbug::Connection;

/// The Cypher of the one-hop and two-hop evidence expansion around the
/// primary ids.
pub(super) struct ExpansionQueries {
    pub(super) neighbor_out: String,
    pub(super) neighbor_in: String,
    pub(super) govern_out: String,
    pub(super) govern_in: String,
    pub(super) govern_out_cont: String,
    pub(super) govern_in_cont: String,
    pub(super) episode_sibling: String,
}

pub(super) fn expansion_queries(
    id_list: &str,
    safe_ns: &str,
    fetch_limit: usize,
) -> ExpansionQueries {
    // One-hop neighbor queries (outgoing and incoming)
    let neighbor_out_q = format!(
        "MATCH (a:Memory)-[e]->(b:Memory) WHERE a.id IN [{}] AND b.namespace = '{}' AND NOT b.id IN [{}] RETURN DISTINCT b.id, a.id, label(e) AS relation, e.extractor AS extractor, true AS outgoing ORDER BY b.id ASC, a.id ASC, relation ASC LIMIT {}",
        id_list, safe_ns, id_list, fetch_limit
    );
    let neighbor_in_q = format!(
        "MATCH (a:Memory)<-[e]-(b:Memory) WHERE a.id IN [{}] AND b.namespace = '{}' AND NOT b.id IN [{}] RETURN DISTINCT b.id, a.id, label(e) AS relation, e.extractor AS extractor, false AS outgoing ORDER BY b.id ASC, a.id ASC, relation ASC LIMIT {}",
        id_list, safe_ns, id_list, fetch_limit
    );

    // Two-hop governing queries (outgoing and incoming)
    let govern_out_q = format!(
        "MATCH (a:Memory)-[e]->(f:Memory)<-[:GOVERNS]-(r:Memory) WHERE a.id IN [{}] AND r.namespace = '{}' AND NOT r.id IN [{}] RETURN DISTINCT r.id, a.id, label(e) AS relation, f.id, true AS outgoing ORDER BY r.id ASC, f.id ASC, a.id ASC, relation ASC LIMIT {}",
        id_list, safe_ns, id_list, fetch_limit
    );
    let govern_in_q = format!(
        "MATCH (a:Memory)<-[e]-(f:Memory)<-[:GOVERNS]-(r:Memory) WHERE a.id IN [{}] AND r.namespace = '{}' AND NOT r.id IN [{}] RETURN DISTINCT r.id, a.id, label(e) AS relation, f.id, false AS outgoing ORDER BY r.id ASC, f.id ASC, a.id ASC, relation ASC LIMIT {}",
        id_list, safe_ns, id_list, fetch_limit
    );

    let govern_out_cont_q = format!(
        "MATCH (a:Memory)-[:CONTAINS]->(f1:Memory)-[:CONTAINS]->(f:Memory)<-[:GOVERNS]-(r:Memory) WHERE a.id IN [{}] AND r.namespace = '{}' AND NOT r.id IN [{}] RETURN DISTINCT r.id, a.id, 'CONTAINS' AS relation, f.id, f1.id, true AS outgoing ORDER BY r.id ASC, f.id ASC, f1.id ASC, a.id ASC LIMIT {}",
        id_list, safe_ns, id_list, fetch_limit
    );
    let govern_in_cont_q = format!(
        "MATCH (a:Memory)<-[:CONTAINS]-(f1:Memory)<-[:CONTAINS]-(f:Memory)<-[:GOVERNS]-(r:Memory) WHERE a.id IN [{}] AND r.namespace = '{}' AND NOT r.id IN [{}] RETURN DISTINCT r.id, a.id, 'CONTAINS' AS relation, f.id, f1.id, false AS outgoing ORDER BY r.id ASC, f.id ASC, f1.id ASC, a.id ASC LIMIT {}",
        id_list, safe_ns, id_list, fetch_limit
    );

    // Episode-sibling query: memories extracted from the same task.
    // Symmetric through the task: (m:Memory)-[:EXTRACTED_FROM]->(t:Memory)<-[:EXTRACTED_FROM]-(s:Memory)
    // m = originating primary, t = intermediate task, s = sibling candidate.
    let episode_sibling_q = format!(
        "MATCH (m:Memory)-[:EXTRACTED_FROM]->(t:Memory)<-[:EXTRACTED_FROM]-(s:Memory) WHERE m.id IN [{}] AND s.namespace = '{}' AND NOT s.id IN [{}] RETURN DISTINCT s.id, m.id, t.id ORDER BY s.id ASC, m.id ASC, t.id ASC LIMIT {}",
        id_list, safe_ns, id_list, fetch_limit
    );

    ExpansionQueries {
        neighbor_out: neighbor_out_q,
        neighbor_in: neighbor_in_q,
        govern_out: govern_out_q,
        govern_in: govern_in_q,
        govern_out_cont: govern_out_cont_q,
        govern_in_cont: govern_in_cont_q,
        episode_sibling: episode_sibling_q,
    }
}

/// Content and metadata are left out of the expansion queries: the engine
/// reads such a column for the whole table, not only for the rows that
/// match. The rows they name are read by key afterwards.
pub(super) fn path_rows(conn: &Connection, q: &str) -> Vec<Vec<lbug::Value>> {
    let mut found: Vec<Vec<lbug::Value>> = Vec::new();
    match conn.query(q) {
        Ok(rows) => {
            for row in rows {
                match row.row_result() {
                    Ok(row) => found.push(row),
                    Err(e) => {
                        tracing::warn!("query failed: {e}");
                        break;
                    }
                }
            }
        }
        Err(e) => tracing::warn!("query failed: {e}"),
    }
    found
}
