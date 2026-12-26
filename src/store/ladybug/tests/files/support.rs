use super::*;
use crate::store::ladybug::tests::common::retired_test_payload;
use serde_json::json;

#[allow(clippy::too_many_arguments)]
pub(in crate::store::ladybug::tests) async fn per_form_retrieval_baseline(
    store: &LadybugStore,
    source: Option<&str>,
    forms: &[String],
    symbol: Option<&str>,
    include_ancestors: bool,
    types: &[String],
    exclude: &[String],
    limit: usize,
) -> Result<MultiFormMemoryRetrieval> {
    let mut normalized_forms = HashSet::new();
    let mut out = MultiFormMemoryRetrieval::default();
    let mut first_error = None;
    let mut any_success = false;
    for form in forms {
        let path = crate::parser::ingest::normalize_node_path(form);
        if !normalized_forms.insert(path.clone()) {
            continue;
        }
        match store
            .raw_memories_for_single_form(
                "probe",
                source,
                &path,
                symbol,
                include_ancestors,
                types,
                exclude,
            )
            .await
        {
            Ok((hits, truncated)) => {
                any_success = true;
                out.hits.extend(hits);
                out.candidate_truncated |= truncated;
            }
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    if let (false, Some(error)) = (any_success, first_error) {
        return Err(error);
    }
    crate::graph_read::memories_for_file::rank_hits(&mut out.hits);
    let mut seen = HashSet::new();
    out.hits.retain(|hit| seen.insert(hit.id.clone()));
    out.hits
        .truncate(limit.min(crate::graph_read::memories_for_file::MAX_LIMIT));
    store
        .enrich_conceptual_bridges("probe", &mut out.hits)
        .await;
    Ok(out)
}

pub(in crate::store::ladybug::tests) fn observable_form_retrieval(
    result: Result<MultiFormMemoryRetrieval>,
) -> Result<String, String> {
    let result = result.map_err(|error| format!("{error:#}"))?;
    let census: Vec<_> = result.hits.iter().map(|hit| hit.linked_files).collect();
    Ok(serde_json::to_string(&(result.hits, census, result.candidate_truncated)).unwrap())
}

pub(in crate::store::ladybug::tests) async fn seed_form_cap_rows(
    store: &LadybugStore,
    path: &'static str,
    prefix: &'static str,
    count: usize,
) {
    store.with_conn(move |conn| {
            let metadata = escape_ladybug_string(&json!({"governs": [path]}).to_string());
            conn.query(&format!(
                "UNWIND range(1, {count}) AS n CREATE (:Memory {{id: '{prefix}' + string(n), namespace: 'probe', content: 'cap fixture', memory_type: 'fact', location: '', metadata: '{metadata}'}})"
            ))?;
            Ok(())
        }).await.unwrap();
}

/// The bridge loop before it cached reads per pass, kept as the oracle
/// for `enrich_conceptual_bridges`.
pub(in crate::store::ladybug::tests) async fn bridges_without_cache(
    store: &LadybugStore,
    namespace: &str,
    hits: &mut [crate::graph_read::memories_for_file::MemoryHit],
) {
    for hit in hits.iter_mut() {
        let mut bridges: Vec<crate::graph_read::memories_for_file::ConceptualBridge> =
            Vec::with_capacity(2);
        let mut seen_targets: std::collections::HashSet<String> = std::collections::HashSet::new();
        let relations_vec: Vec<String> = [
            "GOVERNS",
            "CONTAINS",
            "RELATES_TO",
            "EXTRACTED_FROM",
            "DEPENDS_ON",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        if let Ok(related) = store
            .related(crate::traits::RelatedRequest {
                namespace,
                seed: &hit.id,
                relations: &relations_vec,
                direction: crate::graph_read::related::Direction::Both,
                max_hops: 1,
                memory_types: &[],
                limit: 50,
                cursor: None,
                cross_namespace: &crate::graph_read::traversal::CrossNamespacePolicy::default(),
            })
            .await
        {
            let via_ids: Vec<&str> = related
                .nodes
                .iter()
                .filter(|n| n.id != hit.id)
                .map(|n| n.id.as_str())
                .collect();
            for via_id in &via_ids {
                if bridges.len() >= 2 {
                    break;
                }
                let relations_vec: Vec<String> = [
                    "GOVERNS",
                    "CONTAINS",
                    "RELATES_TO",
                    "EXTRACTED_FROM",
                    "DEPENDS_ON",
                ]
                .iter()
                .map(|s| s.to_string())
                .collect();
                if let Ok(related2) = store
                    .related(crate::traits::RelatedRequest {
                        namespace,
                        seed: via_id,
                        relations: &relations_vec,
                        direction: crate::graph_read::related::Direction::Both,
                        max_hops: 1,
                        memory_types: &[],
                        limit: 50,
                        cursor: None,
                        cross_namespace:
                            &crate::graph_read::traversal::CrossNamespacePolicy::default(),
                    })
                    .await
                {
                    for target_node in &related2.nodes {
                        if bridges.len() >= 2 {
                            break;
                        }
                        if target_node.id == hit.id || target_node.id == *via_id {
                            continue;
                        }
                        if seen_targets.contains(&target_node.id) {
                            continue;
                        }
                        if let Ok(Some((_, target_payload))) =
                            store.get(namespace, &target_node.id).await
                        {
                            let is_normative = matches!(
                                target_payload.memory_type.as_str(),
                                "rule" | "fact" | "decision" | "procedure"
                            );
                            if !is_normative {
                                continue;
                            }
                            // Cross-domain token sets for the jaccard < 0.35 filter.
                            let target_domain =
                                crate::domain::domain_keys(&target_payload.metadata);
                            let mut target_tokens: std::collections::HashSet<String> =
                                std::collections::HashSet::new();
                            for d in &target_domain {
                                target_tokens.insert(d.clone());
                            }
                            target_tokens.extend(crate::task::feature_tokens(
                                &target_payload.metadata,
                                &target_payload.location,
                            ));
                            let mut seed_tokens: std::collections::HashSet<String> =
                                std::collections::HashSet::new();
                            seed_tokens.extend(crate::task::feature_tokens(&hit.metadata, ""));
                            if !target_tokens.is_empty() {
                                let sim =
                                    crate::task::jaccard_similarity(&seed_tokens, &target_tokens);
                                if sim >= 0.35 {
                                    continue;
                                }
                            }
                            seen_targets.insert(target_node.id.clone());
                            let target_type = target_payload.memory_type.clone();
                            let target_summary = if target_payload.content.chars().count() > 160 {
                                target_payload.content.chars().take(160).collect::<String>()
                            } else {
                                target_payload.content.clone()
                            };
                            bridges.push(crate::graph_read::memories_for_file::ConceptualBridge {
                                source_id: hit.id.clone(),
                                via_id: via_id.to_string(),
                                target_id: target_node.id.clone(),
                                target_domain: target_domain.first().cloned().unwrap_or_default(),
                                target_type,
                                target_summary,
                                path: format!("{} -> {} -> {}", hit.id, via_id, target_node.id),
                            });
                        }
                    }
                }
            }
        }
        hit.conceptual_bridges = bridges;
    }
}

/// Seeds the nodes and rules the census tests read: two files and one
/// directory under `probe`, one file under another namespace, and three
/// rules with different fan-out shapes (a directory link, a
/// cross-namespace link, a `RELATES_TO` link).
pub(in crate::store::ladybug::tests) async fn census_fixture(store: &LadybugStore) {
    for (namespace, path, mem_type) in [
        ("probe", "src/a.rs", "file"),
        ("probe", "src/b.rs", "file"),
        ("probe", "src/pkg", "directory"),
        ("other", "src/a.rs", "file"),
    ] {
        let mut payload = retired_test_payload(mem_type, "auto-ingestor", json!({}));
        payload.location = path.to_string();
        store
            .upsert(
                namespace,
                &format!("{}::{}", namespace, path),
                vec![0.0; 4],
                payload,
            )
            .await
            .unwrap();
    }
    store
        .upsert(
            "probe",
            "dir_rule",
            vec![0.0; 4],
            retired_test_payload(
                "rule",
                "agent",
                json!({
                    "governs": ["probe::src/pkg", "probe::src/a.rs"],
                    "valid_from": 1_700_000_000,
                }),
            ),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "cross_rule",
            vec![0.0; 4],
            retired_test_payload(
                "rule",
                "agent",
                json!({
                    "governs": ["probe::src/a.rs", "other::src/a.rs"],
                    "valid_from": 1_700_000_000,
                }),
            ),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "rel_rule",
            vec![0.0; 4],
            retired_test_payload(
                "rule",
                "agent",
                json!({
                    "relates_to": ["probe::src/a.rs"],
                    "valid_from": 1_700_000_000,
                }),
            ),
        )
        .await
        .unwrap();
    // The `RELATES_TO` edge is written directly: the upsert records the
    // declaration in the metadata, but the edge itself is what the census
    // reads.
    store
            .with_conn(|conn| {
                conn.query(
                    "MATCH (a:Memory {id: 'rel_rule'}), (b:Memory {id: 'probe::src/a.rs'}) MERGE (a)-[r:RELATES_TO]->(b) ON CREATE SET r.source = 'probe', r.valid_from = 0, r.valid_to = 0, r.generation = 0, r.extractor = 'test', r.confidence = 1.0, r.evidence_id = 'rel_rule', r.origin = 'local'",
                )?;
                Ok(())
            })
            .await
            .expect("seed the relates-to edge");
}

/// A fallback-only corpus: rows whose `metadata.governs` names the path
/// but whose edge never materialised.
///
/// A `fact` is used on purpose: a `rule` naming a missing target
/// materialises a stub file node, and the hit would come from the edge
/// path instead of the fallback.
pub(in crate::store::ladybug::tests) async fn fallback_corpus(store: &LadybugStore, count: usize) {
    for i in 0..count {
        store
            .upsert(
                "probe",
                &format!("fallback-{i:04}"),
                vec![0.0; 4],
                retired_test_payload(
                    "fact",
                    "agent",
                    json!({
                        "governs": ["src/a.rs"],
                        "valid_from": 1_700_000_000,
                    }),
                ),
            )
            .await
            .unwrap();
    }
}
