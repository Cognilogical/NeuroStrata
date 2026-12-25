use super::*;
use crate::store::ladybug::tests::common::{
    create_form_scan_edge, create_form_scan_row, retired_test_payload, retired_test_store,
};
use crate::store::ladybug::tests::graph_read::support::{hop_links, one_hop_by_list_scan, HopRows};
use serde_json::json;

/// The first hop looks its start node up by key and reads the neighbor
/// rows afterwards. It must find the links and rows the list scan found,
/// and `related` must still cut, order and hide them the same way.
#[tokio::test]
async fn related_reads_the_same_links_and_rows_as_a_list_scan() {
    let store = retired_test_store().await;
    let past = chrono::Utc::now().timestamp() - 60;
    store
            .with_conn(move |conn| {
                let row = |id: &str, kind: &str, meta: Value| {
                    create_form_scan_row(conn, id, kind, "", meta)
                };
                for id in ["few", "many", "o'hub", "alone"] {
                    row(id, "fact", json!({}))?;
                }
                row("gone", "fact", json!({"valid_to": past}))?;
                for (id, meta) in [
                    ("n-archived", json!({"archived": true})),
                    ("n-conflict", json!({"mesh": {"conflict": true}})),
                    ("n-plain", json!({"domain": "ui"})),
                    ("n-registry", json!({"domain_registry": {"domains": []}})),
                    ("n-retired", json!({"valid_to": past})),
                    ("other::n-foreign", json!({})),
                    ("probe::9::src/old.rs", json!({})),
                    ("z-in", json!({})),
                ] {
                    row(id, "rule", meta)?;
                }
                for i in 0..45 {
                    // Every third row is retired, so the cut falls after it.
                    let meta = if i % 3 == 0 {
                        json!({"valid_to": past})
                    } else {
                        json!({})
                    };
                    row(
                        &format!("m-{i:02}"),
                        if i % 2 == 0 { "rule" } else { "context" },
                        meta,
                    )?;
                }
                for id in [
                    "n-archived",
                    "n-conflict",
                    "n-plain",
                    "n-registry",
                    "n-retired",
                    "other::n-foreign",
                    "probe::9::src/old.rs",
                ] {
                    create_form_scan_edge(conn, "few", id, "RELATES_TO")?;
                }
                // Both directions, and two relations to one node.
                create_form_scan_edge(conn, "z-in", "few", "GOVERNS")?;
                create_form_scan_edge(conn, "few", "z-in", "DEPENDS_ON")?;
                create_form_scan_edge(conn, "few", "gone", "RELATES_TO")?;
                create_form_scan_edge(conn, "o'hub", "n-plain", "CONTAINS")?;
                conn.query("MATCH (:Memory {id: 'few'})-[e]->(b:Memory) SET e.valid_from = 10 + size(b.id), e.valid_to = 9000000000 + size(b.id)")?;
                for from in [7, 3, 5] {
                    conn.query(&format!("MATCH (a:Memory {{id: 'few'}}), (b:Memory {{id: 'n-plain'}}) CREATE (a)-[:RELATES_TO {{valid_from: {from}, valid_to: 9000000000}}]->(b)"))?;
                }
                for i in 0..45 {
                    let id = format!("m-{i:02}");
                    if i % 2 == 0 {
                        create_form_scan_edge(conn, "many", &id, "CONTAINS")?;
                    } else {
                        create_form_scan_edge(conn, &id, "many", "EXTRACTED_FROM")?;
                    }
                }
                Ok(())
            })
            .await
            .unwrap();

    let policy = crate::graph_read::traversal::CrossNamespacePolicy::default();
    for (seed, count) in [
        ("few", 3),
        ("many", crate::graph_read::related::MAX_NODES),
        ("o'hub", 2),
        ("alone", 1),
        ("gone", 0),
    ] {
        let p = policy.clone();
        store
            .with_conn(move |conn| {
                let (nodes, edges, _, _) =
                    fetch_related_subgraph(conn, "probe", seed, &[], 1, &p, &Default::default())?;
                let links = hop_links(edges.iter());
                let rows = nodes
                    .into_iter()
                    .filter(|n| n.id != seed)
                    .map(|n| (n.id, (n.memory_type, n.content)))
                    .collect::<HopRows>();
                assert_eq!(
                    (links, rows),
                    one_hop_by_list_scan(conn, &[seed])?,
                    "{seed}"
                );
                Ok(())
            })
            .await
            .unwrap();
        let shown: Vec<String> = store
            .related(crate::traits::RelatedRequest {
                namespace: "probe",
                seed,
                relations: &[],
                direction: crate::graph_read::related::Direction::Both,
                max_hops: 1,
                memory_types: &[],
                limit: 50,
                cursor: None,
                cross_namespace: &policy,
            })
            .await
            .unwrap()
            .nodes
            .into_iter()
            .map(|n| n.id)
            .collect();
        assert_eq!(shown.len(), count, "shown from {seed}: {shown:?}");
        for hidden in ["n-archived", "n-conflict", "n-registry", "n-retired"] {
            assert!(
                !shown.iter().any(|id| id == hidden),
                "{seed} shows {hidden}"
            );
        }
        assert!(
            shown.iter().skip(1).is_sorted(),
            "neighbors come in id order: {shown:?}"
        );
    }
}

/// Above the fetch limit the old query decides which links are kept: for a
/// start row, for one neighbor on the way, and for several.
#[tokio::test]
async fn related_cuts_a_hub_where_the_list_scan_cut_it() {
    let store = retired_test_store().await;
    store
            .with_conn(|conn| {
                for id in ["full", "over", "under", "near-full", "near-over", "near-all"] {
                    create_form_scan_row(conn, id, "fact", "", json!({}))?;
                }
                conn.query(&format!("UNWIND range(1, {}) AS n CREATE (:Memory {{id: 'h-' + string(n), namespace: 'probe', content: 'row ' + string(n), user_id: 'agent', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{{}}', embedding: [1.0, 0.0, 0.0, 0.0]}})", RELATED_FETCH_LIMIT + 60))?;
                for (rest, meta) in [
                    (0, json!({"domain": "ui"})),
                    (1, json!({"archived": true})),
                    (2, json!({"valid_to": 1})),
                ] {
                    conn.query(&format!("UNWIND range(1, {}) AS n WITH n WHERE n % 3 = {rest} MATCH (b:Memory) WHERE b.id = 'h-' + string(n) SET b.metadata = '{meta}'", RELATED_FETCH_LIMIT + 60))?;
                }
                for (hub, links) in [
                    ("over", RELATED_FETCH_LIMIT + 60),
                    ("full", RELATED_FETCH_LIMIT),
                ] {
                    conn.query(&format!("UNWIND range(1, {links}) AS n MATCH (a:Memory {{id: '{hub}'}}), (b:Memory) WHERE b.id = 'h-' + string(n) CREATE (a)-[:CONTAINS]->(b)"))?;
                }
                conn.query("MATCH (a:Memory), (b:Memory {id: 'under'}) WHERE a.id STARTS WITH 'h-' CREATE (a)-[:RELATES_TO]->(b)")?;
                for (near, hub) in [
                    ("near-full", "full"),
                    ("near-over", "over"),
                    ("near-all", "full"),
                    ("near-all", "over"),
                ] {
                    create_form_scan_edge(conn, near, hub, "DEPENDS_ON")?;
                }
                Ok(())
            })
            .await
            .unwrap();
    store
        .with_conn(|conn| {
            for (link, start, by_key) in [
                ("-[e]->", "full", true),
                ("-[e]->", "over", false),
                ("<-[e]-", "under", false),
            ] {
                let found = links_by_key(conn, link, start, "")?;
                assert_eq!(found.is_some(), by_key, "{start}");
            }
            Ok(())
        })
        .await
        .unwrap();
    for (seed, hops, starts) in [
        ("full", 1, vec!["full"]),
        ("over", 1, vec!["over"]),
        ("under", 1, vec!["under"]),
        ("near-full", 2, vec!["full"]),
        ("near-over", 2, vec!["over"]),
        ("near-all", 2, vec!["full", "over"]),
    ] {
        store
            .with_conn(move |conn| {
                let policy = crate::graph_read::traversal::CrossNamespacePolicy::default();
                let (nodes, edges, _, _) = fetch_related_subgraph(
                    conn,
                    "probe",
                    seed,
                    &[],
                    hops,
                    &policy,
                    &Default::default(),
                )?;
                let to_rows = |e: &&crate::graph_read::related::EdgeSpec| {
                    e.source.starts_with("h-") || e.target.starts_with("h-")
                };
                let links = hop_links(edges.iter().filter(to_rows));
                assert_eq!(links.len(), RELATED_FETCH_LIMIT, "{seed}");
                let (mut expected, expected_rows) = one_hop_by_list_scan(conn, &starts)?;
                expected.retain(|l| l.0.starts_with("h-") || l.2.starts_with("h-"));
                assert_eq!(links, expected, "{seed}");
                // Two of three rows are archived or retired, which only their
                // metadata says.
                for node in nodes.iter().filter(|n| n.id.starts_with("h-")) {
                    let n: usize = node.id["h-".len()..].parse()?;
                    let expected = if n.is_multiple_of(3) {
                        (true, Some("ui"))
                    } else {
                        (false, None)
                    };
                    assert_eq!(
                        (node.visible, node.domain.as_deref()),
                        expected,
                        "{seed}: {}",
                        node.id
                    );
                }
                let hub_rows = |rows: HopRows| -> HopRows {
                    rows.into_iter()
                        .filter(|(id, _)| id.starts_with("h-"))
                        .collect()
                };
                let rows = nodes
                    .into_iter()
                    .map(|n| (n.id, (n.memory_type, n.content)))
                    .collect::<HopRows>();
                assert_eq!(hub_rows(rows), hub_rows(expected_rows), "{seed}");
                Ok(())
            })
            .await
            .unwrap();
    }
}

/// The `related` traversal reaches a depth-2 neighbour through a real
/// `RELATES_TO` chain, marks every crossed edge `Supporting` (never
/// `Governance`), and starts from the seed's exact id.
#[tokio::test]
async fn related_traverses_a_depth_two_relates_to_chain() {
    let store = retired_test_store().await;
    let zero = vec![0.0f32; 4];

    // Targets first: the write-shape validator refuses edges whose target
    // row does not exist yet.
    store
        .upsert(
            "probe",
            "deep",
            zero.clone(),
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "mid",
            zero.clone(),
            retired_test_payload("fact", "agent", json!({ "related_to": ["deep"] })),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "seed",
            zero,
            retired_test_payload("rule", "agent", json!({ "related_to": ["mid"] })),
        )
        .await
        .unwrap();

    let result = store
        .related(crate::traits::RelatedRequest {
            namespace: "probe",
            seed: "seed",
            relations: &[],
            direction: crate::graph_read::related::Direction::Both,
            max_hops: 2,
            memory_types: &[],
            limit: 25,
            cursor: None,
            cross_namespace: &crate::graph_read::traversal::CrossNamespacePolicy::default(),
        })
        .await
        .expect("related traversal succeeds");

    let ids: Vec<&str> = result.nodes.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(ids, vec!["seed", "mid", "deep"]);
    assert_eq!(result.total, 3);
    assert!(
        result
            .edges
            .iter()
            .all(|e| e.role == crate::graph_read::related::EdgeRole::Supporting),
        "RELATES_TO edges are supporting, never governance: {:?}",
        result.edges
    );
    assert!(
        result
            .edges
            .iter()
            .any(|e| e.source == "mid" && e.target == "deep"),
        "the depth-2 hop is present as an edge"
    );
}
