//! Local SPARQL (`neurostrata_sparql_query` without `federated`) shows only
//! rows the caller may read.

use super::super::*;

async fn store_with_open_and_restricted(tag: &str) -> (std::path::PathBuf, Arc<dyn VectorStore>) {
    use crate::traits::MemoryPayload;
    let tmp = std::env::temp_dir().join(format!("ns-sparql-read-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let store = crate::store::ladybug::LadybugStore::for_testing(&tmp, 4).expect("store");
    store.init("sparql-read").await.expect("init");
    let row = |metadata: Value| MemoryPayload {
        content: "SPARQL read check fact".to_string(),
        user_id: "u1".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    store
        .upsert(
            "sparql-read",
            "open-row",
            vec![0.1, 0.2, 0.3, 0.4],
            row(json!({})),
        )
        .await
        .expect("open row");
    store
        .upsert(
            "sparql-read",
            "restricted-row",
            vec![0.1, 0.2, 0.3, 0.4],
            row(json!({ "visible_to": ["owner-user"] })),
        )
        .await
        .expect("restricted row");
    (tmp, Arc::new(store))
}

async fn query_as(
    principal: &str,
    requested: Option<&str>,
    query: &str,
    store: &Arc<dyn VectorStore>,
) -> String {
    let mut args = json!({ "query": query, "namespace": "sparql-read" });
    if let Some(r) = requested {
        args["principal"] = json!(r);
    }
    with_authenticated_principal(principal, handle_sparql_query(&args, store.clone())).await
}

/// Every (subject, predicate, object) of a SELECT ?s ?p ?o result whose
/// object is an IRI.
fn result_links(reply: &str) -> Vec<(String, String, String)> {
    let reply: Value = serde_json::from_str(reply).expect("reply json");
    let results: Value =
        serde_json::from_str(reply["results"].as_str().expect("results")).expect("results json");
    results["results"]["bindings"]
        .as_array()
        .expect("bindings")
        .iter()
        .filter(|b| b["o"]["type"] == "uri")
        .filter_map(|b| {
            Some((
                b["s"]["value"].as_str()?.to_string(),
                b["p"]["value"].as_str()?.to_string(),
                b["o"]["value"].as_str()?.to_string(),
            ))
        })
        .collect()
}

async fn subjects_as(principal: &str, store: &Arc<dyn VectorStore>) -> String {
    query_as(
        principal,
        None,
        "SELECT DISTINCT ?s WHERE { ?s ?p ?o }",
        store,
    )
    .await
}

/// A caller `can_read_memory` denies never sees that row; its owner, a
/// principal it names in `visible_to`, and admin still do.
#[tokio::test]
async fn local_sparql_hides_rows_the_caller_may_not_read() {
    let (tmp, store) = store_with_open_and_restricted("hide").await;

    let stranger = subjects_as("stranger", &store).await;
    assert!(
        stranger.contains("urn:neurostrata:memory:open-row"),
        "{stranger}"
    );
    assert!(!stranger.contains("restricted-row"), "{stranger}");

    for reader in ["u1", "owner-user", "admin"] {
        let seen = subjects_as(reader, &store).await;
        assert!(
            seen.contains("urn:neurostrata:memory:restricted-row"),
            "{reader}: {seen}"
        );
        assert!(
            seen.contains("urn:neurostrata:memory:open-row"),
            "{reader}: {seen}"
        );
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

/// The `principal` argument is honored only for an admin caller: a stranger
/// asking to read as admin still gets its own view, and an admin reading as a
/// stranger gets the stranger's view.
#[tokio::test]
async fn local_sparql_principal_argument_needs_an_admin_caller() {
    let (tmp, store) = store_with_open_and_restricted("delegate").await;
    let query = "SELECT DISTINCT ?s WHERE { ?s ?p ?o }";

    let climb = query_as("stranger", Some("admin"), query, &store).await;
    assert!(climb.contains("open-row"), "{climb}");
    assert!(!climb.contains("restricted-row"), "{climb}");

    let delegated = query_as("admin", Some("stranger"), query, &store).await;
    assert!(delegated.contains("open-row"), "{delegated}");
    assert!(!delegated.contains("restricted-row"), "{delegated}");

    let to_reader = query_as("admin", Some("owner-user"), query, &store).await;
    assert!(to_reader.contains("restricted-row"), "{to_reader}");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// When the newest version of a digital twin is restricted, a caller who may
/// not read it sees no version of that twin, not the older readable one
/// (without include_retired, which keeps older versions that pass the other
/// filters).
#[tokio::test]
async fn local_sparql_does_not_fall_back_to_an_older_readable_version() {
    use crate::traits::MemoryPayload;
    let (tmp, store) = store_with_open_and_restricted("version").await;
    let twin = |version: u64, metadata_extra: Value| {
        let mut metadata = json!({ "digital_twin": { "id": "pump-1", "version": version } });
        if let (Some(m), Some(extra)) = (metadata.as_object_mut(), metadata_extra.as_object()) {
            for (k, v) in extra {
                m.insert(k.clone(), v.clone());
            }
        }
        MemoryPayload {
            content: format!("pump twin v{version}"),
            user_id: "u1".to_string(),
            memory_type: "digital_twin".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata,
        }
    };
    store
        .upsert(
            "sparql-read",
            "twin-v1",
            vec![0.1, 0.2, 0.3, 0.4],
            twin(1, json!({})),
        )
        .await
        .expect("twin v1");
    store
        .upsert(
            "sparql-read",
            "twin-v2",
            vec![0.1, 0.2, 0.3, 0.4],
            twin(2, json!({ "visible_to": ["owner-user"] })),
        )
        .await
        .expect("twin v2");

    let stranger = subjects_as("stranger", &store).await;
    assert!(stranger.contains("open-row"), "{stranger}");
    assert!(!stranger.contains("twin-v1"), "{stranger}");
    assert!(!stranger.contains("twin-v2"), "{stranger}");

    let reader = subjects_as("owner-user", &store).await;
    assert!(
        reader.contains("urn:neurostrata:memory:twin-v2"),
        "{reader}"
    );
    assert!(!reader.contains("twin-v1"), "{reader}");

    // include_retired keeps older versions that pass the other filters; each
    // is shown if readable.
    let history = |principal: &'static str| {
        let store = store.clone();
        async move {
            with_authenticated_principal(
                principal,
                handle_sparql_query(
                    &json!({
                        "query": "SELECT DISTINCT ?s WHERE { ?s ?p ?o }",
                        "namespace": "sparql-read",
                        "include_retired": true,
                    }),
                    store,
                ),
            )
            .await
        }
    };
    let stranger_history = history("stranger").await;
    assert!(
        stranger_history.contains("urn:neurostrata:memory:twin-v1"),
        "{stranger_history}"
    );
    assert!(!stranger_history.contains("twin-v2"), "{stranger_history}");
    let reader_history = history("owner-user").await;
    assert!(reader_history.contains("twin-v1"), "{reader_history}");
    assert!(reader_history.contains("twin-v2"), "{reader_history}");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A restricted concept's row, labels and text do not reach a caller who may
/// not read it, and the taxonomy does not derive a narrower link from it. A readable concept's own links, written in its own
/// metadata, still name their targets: the caller already reads that row.
#[tokio::test]
async fn local_sparql_leaves_out_restricted_concept_data() {
    use crate::traits::MemoryPayload;
    let (tmp, store) = store_with_open_and_restricted("taxonomy").await;
    let concept = |slug: &str, links: Value, extra: Value| {
        let mut spec = json!({
            "slug": slug,
            "pref_label": format!("{slug} label"),
            "definition": format!("{slug} definition"),
        });
        if let (Some(spec), Some(links)) = (spec.as_object_mut(), links.as_object()) {
            for (k, v) in links {
                spec.insert(k.clone(), v.clone());
            }
        }
        let mut metadata = json!({ "concept": spec });
        if let (Some(m), Some(extra)) = (metadata.as_object_mut(), extra.as_object()) {
            for (k, v) in extra {
                m.insert(k.clone(), v.clone());
            }
        }
        MemoryPayload {
            content: format!("{slug} concept"),
            user_id: "u1".to_string(),
            memory_type: "concept".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata,
        }
    };
    store
        .upsert(
            "sparql-read",
            "open-parent",
            vec![0.1, 0.2, 0.3, 0.4],
            concept("open-parent", json!({}), json!({})),
        )
        .await
        .expect("parent concept");
    store
        .upsert(
            "sparql-read",
            "secret-child",
            vec![0.1, 0.2, 0.3, 0.4],
            concept(
                "secret-child",
                json!({ "broader": ["open-parent"] }),
                json!({ "visible_to": ["owner-user"] }),
            ),
        )
        .await
        .expect("child concept");
    store
        .upsert(
            "sparql-read",
            "secret-root",
            vec![0.1, 0.2, 0.3, 0.4],
            concept(
                "Secret Root",
                json!({}),
                json!({ "visible_to": ["owner-user"] }),
            ),
        )
        .await
        .expect("restricted root concept");
    store
        .upsert(
            "sparql-read",
            "open-leaf",
            vec![0.1, 0.2, 0.3, 0.4],
            concept(
                "open-leaf",
                json!({
                    "broader": ["Secret_Root"],
                    "related": ["secret-child"],
                    "contrasts_with": ["secret-child"],
                }),
                json!({}),
            ),
        )
        .await
        .expect("open leaf concept");
    let all = "SELECT ?s ?p ?o WHERE { ?s ?p ?o }";

    let stranger = query_as("stranger", None, all, &store).await;
    assert!(stranger.contains("open-parent"), "{stranger}");
    assert!(stranger.contains("open-leaf"), "{stranger}");
    for hidden in [
        "urn:neurostrata:memory:secret-child",
        "urn:neurostrata:memory:secret-root",
        "secret-child label",
        "secret-child definition",
        "secret-child concept",
        "Secret Root label",
        "Secret Root definition",
        "Secret Root concept",
    ] {
        assert!(
            !stranger.contains(hidden),
            "stranger sees {hidden}: {stranger}"
        );
    }
    let stranger_links = result_links(&stranger);
    assert!(
        !stranger_links.iter().any(|(s, p, o)| s
            == "urn:neurostrata:concept:sparql-read:open-parent"
            && p == "http://www.w3.org/2004/02/skos/core#narrower"
            && o == "urn:neurostrata:concept:sparql-read:secret-child"),
        "taxonomy derived a link from a restricted row: {stranger_links:?}"
    );
    assert!(
        stranger_links.iter().any(
            |(s, p, o)| s == "urn:neurostrata:concept:sparql-read:open-leaf"
                && p == "http://www.w3.org/2004/02/skos/core#broader"
                && o == "urn:neurostrata:concept:sparql-read:Secret_Root"
        ),
        "the readable row's own link stays: {stranger_links:?}"
    );

    let reader = query_as("owner-user", None, all, &store).await;
    let reader_links = result_links(&reader);
    let leaf = "urn:neurostrata:concept:sparql-read:open-leaf";
    for (predicate, target) in [
        (
            "http://www.w3.org/2004/02/skos/core#broader",
            "urn:neurostrata:concept:sparql-read:Secret_Root",
        ),
        (
            "http://www.w3.org/2004/02/skos/core#related",
            "urn:neurostrata:concept:sparql-read:secret-child",
        ),
        (
            "urn:neurostrata:ns#contrastsWith",
            "urn:neurostrata:concept:sparql-read:secret-child",
        ),
    ] {
        assert!(
            reader_links
                .iter()
                .any(|(s, p, o)| s == leaf && p == predicate && o == target),
            "reader misses {predicate} {target}: {reader_links:?}"
        );
    }
    assert!(
        reader_links.iter().any(
            |(s, p, o)| s == "urn:neurostrata:concept:sparql-read:open-parent"
                && p == "http://www.w3.org/2004/02/skos/core#narrower"
                && o == "urn:neurostrata:concept:sparql-read:secret-child"
        ),
        "reader misses open-parent narrower secret-child: {reader_links:?}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A caller who may read no concept gets none of a restricted concept's data;
/// a readable thesis still shows the canonical concepts its own metadata names.
#[tokio::test]
async fn local_sparql_thesis_keeps_its_own_links_without_restricted_data() {
    use crate::traits::MemoryPayload;
    let (tmp, store) = store_with_open_and_restricted("thesis").await;
    let row = |memory_type: &str, metadata: Value| MemoryPayload {
        content: format!("{memory_type} row"),
        user_id: "u1".to_string(),
        memory_type: memory_type.to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    store
        .upsert(
            "sparql-read",
            "open-thesis",
            vec![0.1, 0.2, 0.3, 0.4],
            row(
                "thesis",
                json!({ "thesis": { "canonical_concepts": ["secret-only"] } }),
            ),
        )
        .await
        .expect("thesis");
    store
        .upsert(
            "sparql-read",
            "secret-only",
            vec![0.1, 0.2, 0.3, 0.4],
            row(
                "concept",
                json!({
                    "concept": {
                        "slug": "secret-only",
                        "pref_label": "secret-only label",
                        "definition": "secret-only definition",
                    },
                    "visible_to": ["owner-user"],
                }),
            ),
        )
        .await
        .expect("restricted concept");
    let all = "SELECT ?s ?p ?o WHERE { ?s ?p ?o }";

    let stranger = query_as("stranger", None, all, &store).await;
    assert!(stranger.contains("open-thesis"), "{stranger}");
    for hidden in [
        "urn:neurostrata:memory:secret-only",
        "secret-only label",
        "secret-only definition",
    ] {
        assert!(
            !stranger.contains(hidden),
            "stranger sees {hidden}: {stranger}"
        );
    }
    assert!(
        result_links(&stranger)
            .iter()
            .any(|(s, p, o)| s == "urn:neurostrata:memory:open-thesis"
                && p == "urn:neurostrata:ns#canonicalConcept"
                && o == "secret-only"),
        "the thesis's own link stays: {stranger}"
    );

    let reader = query_as("owner-user", None, all, &store).await;
    assert!(
        result_links(&reader)
            .iter()
            .any(|(s, p, o)| s == "urn:neurostrata:memory:open-thesis"
                && p == "urn:neurostrata:ns#canonicalConcept"
                && o == "secret-only"),
        "{reader}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A readable twin's derived values come only from neighbors the caller may
/// read: a restricted child adds nothing to a stranger's sum.
#[tokio::test]
async fn local_sparql_twin_reducer_leaves_out_a_restricted_neighbor() {
    use crate::traits::MemoryPayload;
    let tmp = std::env::temp_dir().join(format!("ns-sparql-read-reducer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let store = crate::store::ladybug::LadybugStore::for_testing(&tmp, 4).expect("store");
    store.init("sparql-read").await.expect("init");
    let rows = [
        (
            "s-loop",
            "digital_twin_schema",
            json!({ "twin_schema": { "kind": "object_schema", "schema_id": "cooling-loop",
                "reducers": { "total_power_kw": { "agg": "Sum", "relation": "CONTAINS",
                    "direction": "outgoing", "target_interface_or_schema": "cooling-pump",
                    "source_variable": "power_kw", "unit": "kW" } } } }),
        ),
        (
            "s-pump",
            "digital_twin_schema",
            json!({ "twin_schema": { "kind": "object_schema", "schema_id": "cooling-pump",
                "variables": { "power_kw": { "min": 0.0, "max": 500.0, "unit": "kW" } } } }),
        ),
        (
            "r-loop",
            "digital_twin",
            json!({ "twin": { "id": "loop-1", "version": 1, "schema_id": "cooling-loop",
                "variables": {} },
                "bi_directional_anchors": { "contains": ["pump-open", "pump-secret"] } }),
        ),
        (
            "r-open",
            "digital_twin",
            json!({ "twin": { "id": "pump-open", "version": 1, "schema_id": "cooling-pump",
                "variables": { "power_kw": 10.0 } } }),
        ),
        (
            "r-secret",
            "digital_twin",
            json!({ "twin": { "id": "pump-secret", "version": 1, "schema_id": "cooling-pump",
                "variables": { "power_kw": 15.5 } }, "visible_to": ["owner-user"] }),
        ),
    ];
    for (id, memory_type, metadata) in rows {
        store
            .upsert(
                "sparql-read",
                id,
                vec![0.1, 0.2, 0.3, 0.4],
                MemoryPayload {
                    content: "twin reducer read check".to_string(),
                    user_id: "u1".to_string(),
                    memory_type: memory_type.to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata,
                },
            )
            .await
            .expect("upsert");
    }
    let store: Arc<dyn VectorStore> = Arc::new(store);
    let total = |reply: String| -> f64 {
        let reply: Value = serde_json::from_str(&reply).expect("reply json");
        let results: Value = serde_json::from_str(reply["results"].as_str().expect("results"))
            .expect("results json");
        let bindings = results["results"]["bindings"].as_array().expect("bindings");
        assert_eq!(bindings.len(), 1, "{results}");
        bindings[0]["v"]["value"]
            .as_str()
            .expect("value")
            .parse()
            .expect("number")
    };
    let query = "SELECT ?v WHERE { <urn:neurostrata:memory:r-loop> ?p ?v \
        FILTER(STRENDS(STR(?p), \"twinDerived_total_power_kw\")) }";
    assert_eq!(total(query_as("stranger", None, query, &store).await), 10.0);
    assert_eq!(
        total(query_as("owner-user", None, query, &store).await),
        25.5
    );
    let _ = std::fs::remove_dir_all(&tmp);
}
