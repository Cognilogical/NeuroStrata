use super::*;
use crate::store::ladybug::tests::common::retired_test_payload;
use serde_json::json;

/// Source, relation, target and validity of each link. Sorted by the first
/// three; links that share them keep the order they were read in, because
/// the first one gives `related` its evidence.
pub(in crate::store::ladybug::tests) type HopLinks = Vec<(String, String, String, i64, i64)>;

/// Id, then type and content of each neighbor.
pub(in crate::store::ladybug::tests) type HopRows =
    std::collections::BTreeMap<String, (String, String)>;

pub(in crate::store::ladybug::tests) fn sort_links(links: &mut HopLinks) {
    links.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
}

pub(in crate::store::ladybug::tests) fn hop_links<'a>(
    edges: impl Iterator<Item = &'a crate::graph_read::related::EdgeSpec>,
) -> HopLinks {
    let mut links = edges
        .map(|e| {
            let (source, target) = (e.source.clone(), e.target.clone());
            (source, e.relation.clone(), target, e.valid_from, e.valid_to)
        })
        .collect::<HopLinks>();
    sort_links(&mut links);
    links
}

/// One hop from `starts` read the old way, kept as the oracle for
/// `fetch_related_subgraph`: an `IN` list with every row column, in the
/// order it had. Returns the links and the neighbor rows.
pub(in crate::store::ladybug::tests) fn one_hop_by_list_scan(
    conn: &Connection,
    starts: &[&str],
) -> Result<(HopLinks, HopRows)> {
    let mut links = HopLinks::new();
    let mut rows = std::collections::BTreeMap::new();
    let list = starts
        .iter()
        .map(|id| format!("'{}'", escape_ladybug_string(id)))
        .collect::<Vec<_>>()
        .join(", ");
    for (link, outgoing) in [("-[e]->", true), ("<-[e]-", false)] {
        for row in conn.query(&format!(
                "MATCH (a:Memory){link}(b:Memory) WHERE a.id IN [{list}] AND b.namespace = 'probe' RETURN a.id, label(e), b.id, b.namespace, b.memory_type, b.content, b.metadata, e.valid_from, e.valid_to LIMIT {RELATED_FETCH_LIMIT}"
            ))? {
                let row = row.row_result()?;
                let text = |i: usize| format!("{}", row[i]);
                if !crate::graph_read::related::is_allowed_relation(&text(1))
                    || text(2).starts_with("other::")
                {
                    continue;
                }
                let (from, to) = if outgoing { (0, 2) } else { (2, 0) };
                let stamp = |i: usize| text(i).parse::<i64>().unwrap_or(0);
                links.push((text(from), text(1), text(to), stamp(7), stamp(8)));
                rows.insert(text(2), (text(4), text(5)));
            }
    }
    sort_links(&mut links);
    Ok((links, rows))
}

/// A store whose primary reaches its neighbours by OUTGOING edges only:
///
///   probe::primary -RELATES_TO-> probe::mid <-GOVERNS- probe::ruler
///
/// `probe::mid` is the one-hop neighbour; `probe::ruler` is the node that
/// governs it, two hops from the primary. The expansion has to report the
/// graph's own direction on both paths.
pub(in crate::store::ladybug::tests) async fn outgoing_evidence_test_store() -> LadybugStore {
    let dir = std::env::temp_dir().join(format!("ns-outgoing-evidence-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    // The one-hop neighbour: the target of the primary's RELATES_TO edge.
    store
        .upsert(
            "probe",
            "probe::mid",
            vec![0.5, 0.0, 0.0, 0.0],
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();

    // The governing node: it governs the one-hop neighbour.
    store
        .upsert(
            "probe",
            "probe::ruler",
            vec![0.2, 0.0, 0.0, 0.0],
            retired_test_payload("fact", "agent", json!({ "governs": ["probe::mid"] })),
        )
        .await
        .unwrap();

    // The primary: closest to the query, source of the one-hop edge.
    store
        .upsert(
            "probe",
            "probe::primary",
            vec![1.1, 0.0, 0.0, 0.0],
            retired_test_payload("fact", "agent", json!({ "related_to": ["probe::mid"] })),
        )
        .await
        .unwrap();

    store
}

/// A store whose primary is reached by an INCOMING edge, with a node that
/// governs the intermediate:
///
///   probe::mid -RELATES_TO-> probe::primary <-GOVERNS- probe::ruler
///
/// `probe::ruler` is two hops from the primary: the primary is reached
/// through the intermediate, and the ruler governs the intermediate.
pub(in crate::store::ladybug::tests) async fn incoming_evidence_test_store() -> LadybugStore {
    let dir = std::env::temp_dir().join(format!("ns-incoming-evidence-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    // The direct match: the target of the intermediate's RELATES_TO edge.
    store
        .upsert(
            "probe",
            "probe::primary",
            vec![1.1, 0.0, 0.0, 0.0],
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();

    // The intermediate: it relates to the primary, so the edge points at
    // the primary.
    store
        .upsert(
            "probe",
            "probe::mid",
            vec![0.5, 0.0, 0.0, 0.0],
            retired_test_payload("fact", "agent", json!({ "related_to": ["probe::primary"] })),
        )
        .await
        .unwrap();

    // The governing node: it governs the intermediate.
    store
        .upsert(
            "probe",
            "probe::ruler",
            vec![0.2, 0.0, 0.0, 0.0],
            retired_test_payload("fact", "agent", json!({ "governs": ["probe::mid"] })),
        )
        .await
        .unwrap();

    store
}
