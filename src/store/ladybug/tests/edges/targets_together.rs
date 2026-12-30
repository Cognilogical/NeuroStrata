//! The broken-link check and the shape check read link targets together by
//! key; they must answer as the one-by-one lookups do.
use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use serde_json::json;

/// The batched lookup answers as one lookup per target does, for every kind
/// of target and past one batch. A row with no namespace is in no namespace,
/// not even the empty one.
#[tokio::test]
async fn declared_targets_resolve_together_as_they_do_one_by_one() {
    let store = retired_test_store().await;
    let nodes = [
        ("probe::3::src/a.rs", "probe"),
        ("probe::2::src/old.rs", "probe"),
        ("probe::3::lib/dup.rs", "probe"),
        ("dup.rs", "probe"),
        ("main.rs", "probe"),
        ("elsewhere.rs", "other"),
        ("other::3::src/b.rs", "other"),
        ("it's \\ odd", "probe"),
        ("hidden.rs", QUARANTINE_NAMESPACE),
        ("probe::plain.rs", "probe"),
        ("blank", ""),
    ];
    let seeds: Vec<String> = nodes
        .iter()
        .map(|(id, namespace)| {
            format!(
                "CREATE (:Memory {{id: '{}', namespace: '{namespace}', memory_type: 'file', metadata: '{{}}'}})",
                escape_ladybug_string(id)
            )
        })
        .chain(["CREATE (:Memory {id: 'lost', memory_type: 'file', metadata: '{}'})".to_string()])
        .chain(["CREATE (:IngestGeneration {id: 'probe:src', namespace: 'probe', source_key: 'src', active_generation: 3})".to_string()])
        .collect();
    let mut targets: Vec<String> = nodes.iter().map(|(id, _)| id.to_string()).collect();
    targets.extend(
        [
            "src/a.rs",
            "src\\a.rs",
            "C:/work/src/a.rs",
            "src/old.rs",
            "x/lib/dup.rs",
            "deep/src/main.rs",
            "x/elsewhere.rs",
            "src/b.rs",
            "src/hidden.rs",
            "probe::src/a.rs",
            "probe::src/none.rs",
            "probe::2::src/a.rs",
            "other::src/b.rs",
            "none.rs",
            "",
            "lost",
            "x/lost",
            "x/blank",
            "::lost",
            "::blank",
        ]
        .map(str::to_string),
    );
    targets.extend((0..TARGET_LOOKUP_BATCH).map(|i| format!("gone/{i}.rs")));
    store
        .with_conn(move |conn| {
            for seed in &seeds {
                conn.query(seed)?;
            }
            let kind = |resolution: &crate::traits::TargetResolution| match resolution {
                crate::traits::TargetResolution::Ambiguous(ids) => {
                    let mut ids = ids.clone();
                    ids.sort();
                    format!("ambiguous {ids:?}")
                }
                other => format!("{other:?}"),
            };
            let mut kinds = std::collections::BTreeSet::new();
            for namespace in ["probe", ""] {
                let together = resolve_declared_targets(
                    conn,
                    namespace,
                    Ok(active_generation_of(conn, namespace)),
                    targets.iter().map(String::as_str),
                );
                let own_prefix = format!("{namespace}::");
                for target in &targets {
                    let alone = if target.contains(crate::parser::ingest::NAMESPACE_SEPARATOR) {
                        if exact_target_exists(conn, target)? {
                            crate::traits::TargetResolution::Resolved(target.clone())
                        } else if let Some(path) = target.strip_prefix(&own_prefix) {
                            resolve_target_on_write(conn, namespace, path)
                        } else {
                            crate::traits::TargetResolution::Missing
                        }
                    } else {
                        resolve_target_on_write(conn, namespace, target)
                    };
                    let alone = kind(&alone);
                    assert_eq!(
                        kind(&together[target.as_str()]),
                        alone,
                        "{namespace:?} {target}"
                    );
                    kinds.insert(alone.split(['(', ' ']).next().unwrap().to_string());
                }
            }
            assert_eq!(kinds.len(), 3, "resolved, missing and ambiguous: {kinds:?}");
            Ok(())
        })
        .await
        .unwrap();
}

/// The link check reads no column it does not need: a store without
/// `memory_type` still finds its links, while reading types fails.
#[tokio::test]
async fn the_link_check_reads_no_type_column() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            for (id, metadata) in [("target", "{}"), ("source", r#"{"related_to": ["target"]}"#)] {
                conn.query(&format!("CREATE (:Memory {{id: '{id}', namespace: 'probe', memory_type: 'fact', metadata: '{metadata}'}})"))?;
            }
            conn.query("CREATE NODE TABLE IF NOT EXISTS LegacyIdAlias (id STRING, namespace STRING, canonical_id STRING, PRIMARY KEY (canonical_id))")?;
            conn.query("ALTER TABLE Memory DROP memory_type")?;
            Ok(())
        })
        .await
        .unwrap();
    let reply = store.dangling_edges("probe").await.unwrap();
    assert!(reply.is_empty(), "{reply:?}");
    let wanted = [("probe".to_string(), "target".to_string())].into();
    assert!(store.memory_types(wanted).await.is_err());
}

fn found_in_probe(ids: &[&str]) -> HashMap<String, Option<String>> {
    ids.iter()
        .map(|id| (id.to_string(), Some("probe".to_string())))
        .collect()
}

/// A failed batch is read again one id at a time, so only the links whose
/// own ids cannot be read are `unresolvable`. A qualified target found as
/// written resolves even when the read of its bare path fails.
#[tokio::test]
async fn a_failed_target_lookup_marks_only_its_own_links() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            use crate::traits::TargetResolution;
            let mut targets: Vec<String> = (0..TARGET_LOOKUP_BATCH)
                .map(|i| format!("other::a{i:04}"))
                .collect();
            targets.push("other::a0250-lost".to_string());
            let resolutions = resolve_declared_targets_with(
                conn,
                "probe",
                Ok(0),
                targets.iter().map(String::as_str),
                |_, batch| {
                    if batch.contains(&"other::a0250-lost") {
                        anyhow::bail!("this batch failed");
                    }
                    Ok(HashMap::new())
                },
            );
            for target in &targets {
                let failed = matches!(resolutions[target.as_str()], TargetResolution::Failed(_));
                assert_eq!(failed, target == "other::a0250-lost", "{target}");
            }

            let targets = ["probe::plain.rs", "probe::x/plain.rs", "y/z.rs"];
            let resolutions = resolve_declared_targets_with(
                conn,
                "probe",
                Ok(0),
                targets.into_iter(),
                |_, batch| {
                    if batch.contains(&"plain.rs") {
                        anyhow::bail!("this batch failed");
                    }
                    Ok(found_in_probe(&["probe::plain.rs", "z.rs"])
                        .into_iter()
                        .filter(|(id, _)| batch.contains(&id.as_str()))
                        .collect())
                },
            );
            assert!(matches!(
                &resolutions["probe::plain.rs"],
                TargetResolution::Resolved(id) if id == "probe::plain.rs"
            ));
            assert!(matches!(
                resolutions["probe::x/plain.rs"],
                TargetResolution::Failed(_)
            ));
            assert!(matches!(
                &resolutions["y/z.rs"],
                TargetResolution::Resolved(id) if id == "z.rs"
            ));
            Ok(())
        })
        .await
        .unwrap();
}

/// A qualified target found as written is not expanded into paths: a long
/// one costs one id, not one per suffix.
#[tokio::test]
async fn a_qualified_target_found_as_written_reads_one_id() {
    let store = retired_test_store().await;
    let long = format!("probe::{}x.rs", "a/".repeat(2000));
    store
        .with_conn(move |conn| {
            let read = std::cell::Cell::new(0);
            let resolutions = resolve_declared_targets_with(
                conn,
                "probe",
                Ok(3),
                [long.as_str()].into_iter(),
                |_, batch| {
                    read.set(read.get() + batch.len());
                    Ok(found_in_probe(&[long.as_str()]))
                },
            );
            assert!(matches!(
                &resolutions[long.as_str()],
                crate::traits::TargetResolution::Resolved(id) if *id == long
            ));
            assert_eq!(read.get(), 1);
            Ok(())
        })
        .await
        .unwrap();
}

/// When the active generation cannot be read, a target that needs it fails;
/// one that exists as written does not.
#[tokio::test]
async fn a_failed_generation_read_fails_only_the_targets_that_need_it() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            use crate::traits::TargetResolution;
            let resolutions = resolve_declared_targets_with(
                conn,
                "probe",
                Err("generation read failed".to_string()),
                [
                    "probe::kept",
                    "other::gone",
                    "src/a.rs",
                    "probe::src/b.rs",
                    "kept-bare",
                    "probe::src/c.rs",
                ]
                .into_iter(),
                |_, batch| {
                    Ok(found_in_probe(&["probe::kept", "kept-bare", "src/c.rs"])
                        .into_iter()
                        .filter(|(id, _)| batch.contains(&id.as_str()))
                        .collect())
                },
            );
            for target in ["probe::kept", "kept-bare", "probe::src/c.rs"] {
                assert!(
                    matches!(resolutions[target], TargetResolution::Resolved(_)),
                    "{target}: {:?}",
                    resolutions[target]
                );
            }
            assert!(matches!(resolutions["other::gone"], TargetResolution::Missing));
            for target in ["src/a.rs", "probe::src/b.rs"] {
                assert!(
                    matches!(&resolutions[target], TargetResolution::Failed(e) if e == "generation read failed"),
                    "{target}: {:?}",
                    resolutions[target]
                );
            }
            Ok(())
        })
        .await
        .unwrap();
}

/// An id the qualified pass read is not read again for a path: one answer
/// serves both declarations.
#[tokio::test]
async fn an_id_read_once_serves_every_target_that_needs_it() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            let asked = std::cell::RefCell::new(Vec::new());
            let resolutions = resolve_declared_targets_with(
                conn,
                "probe",
                Ok(3),
                ["probe::3::a.rs", "a.rs"].into_iter(),
                |_, batch| {
                    if batch.contains(&"probe::3::a.rs") && !asked.borrow().is_empty() {
                        anyhow::bail!("read twice");
                    }
                    asked.borrow_mut().extend(batch.iter().map(|id| id.to_string()));
                    Ok(found_in_probe(&["probe::3::a.rs"])
                        .into_iter()
                        .filter(|(id, _)| batch.contains(&id.as_str()))
                        .collect())
                },
            );
            for target in ["probe::3::a.rs", "a.rs"] {
                assert!(
                    matches!(&resolutions[target], crate::traits::TargetResolution::Resolved(id) if id == "probe::3::a.rs"),
                    "{target}: {:?}",
                    resolutions[target]
                );
            }
            let asked = asked.into_inner();
            assert_eq!(asked.iter().filter(|id| *id == "probe::3::a.rs").count(), 1, "{asked:?}");
            Ok(())
        })
        .await
        .unwrap();
}

/// A failed batch of the type read whose ids read fine on their own is no
/// error.
#[tokio::test]
async fn the_type_read_recovers_a_failed_batch_one_id_at_a_time() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            let ids: std::collections::BTreeSet<String> = ["a".to_string(), "b".to_string()].into();
            let reader = |_: &Connection, batch: &[&str]| -> Result<HashMap<String, LinkedNode>> {
                if batch.len() > 1 {
                    anyhow::bail!("this batch failed");
                }
                let node = LinkedNode {
                    namespace: Some("probe".to_string()),
                    memory_type: "fact".to_string(),
                };
                Ok([(batch[0].to_string(), node)].into())
            };
            let nodes = linked_nodes_with(conn, &ids, &reader).expect("the singles read fine");
            assert_eq!(nodes.len(), 2);
            Ok(())
        })
        .await
        .unwrap();
}

/// The type read stops at the first id it cannot read: a failing store costs
/// one batch read and one single read, not one per id.
#[tokio::test]
async fn the_type_read_stops_at_the_first_unread_id() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            let ids: std::collections::BTreeSet<String> = (0..TARGET_LOOKUP_BATCH * 2)
                .map(|i| format!("m{i:04}"))
                .collect();
            let reads = std::cell::Cell::new(0);
            let failing = |_: &Connection, _: &[&str]| -> Result<HashMap<String, LinkedNode>> {
                reads.set(reads.get() + 1);
                anyhow::bail!("the store is broken")
            };
            assert!(linked_nodes_with(conn, &ids, &failing).is_err());
            assert_eq!(reads.get(), 2);
            Ok(())
        })
        .await
        .unwrap();
}

/// Under a lasting failure, an id that failed on its own is not read again
/// by a later chunk: each id costs one single read, and every link that
/// needs a failed id is `unresolvable`.
#[tokio::test]
async fn an_id_that_failed_alone_is_not_read_again() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            // Path targets sharing a file name span more than one chunk.
            let targets: Vec<String> = (0..200).map(|i| format!("dir{i:03}/shared.rs")).collect();
            let batches = std::cell::Cell::new(0);
            let singles = std::cell::RefCell::new(Vec::new());
            let resolutions = resolve_declared_targets_with(
                conn,
                "probe",
                Ok(3),
                targets.iter().map(String::as_str),
                |_, batch| {
                    if batch.len() == 1 {
                        singles.borrow_mut().push(batch[0].to_string());
                    } else {
                        batches.set(batches.get() + 1);
                    }
                    anyhow::bail!("the store is broken")
                },
            );
            assert!(targets.iter().all(|t| matches!(
                resolutions[t.as_str()],
                crate::traits::TargetResolution::Failed(_)
            )));
            let singles = singles.into_inner();
            let distinct: std::collections::BTreeSet<&String> = singles.iter().collect();
            assert_eq!(distinct.len(), singles.len(), "an id was read alone twice");
            assert!(singles.iter().any(|id| id == "shared.rs"));
            assert!(batches.get() > 1, "the targets span more than one chunk");
            Ok(())
        })
        .await
        .unwrap();
}

/// An id found in one chunk is reused by later chunks, so a shared suffix
/// that resolved once resolves for every link, even if reading it again
/// would fail.
#[tokio::test]
async fn an_id_found_in_one_chunk_serves_the_later_ones() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            let targets: Vec<String> = (0..200).map(|i| format!("dir{i:03}/shared.rs")).collect();
            let batches = std::cell::Cell::new(0);
            let asked = std::cell::Cell::new(0);
            let resolutions = resolve_declared_targets_with(
                conn,
                "probe",
                Ok(3),
                targets.iter().map(String::as_str),
                |_, batch| {
                    batches.set(batches.get() + 1);
                    if !batch.contains(&"shared.rs") {
                        return Ok(HashMap::new());
                    }
                    asked.set(asked.get() + 1);
                    if asked.get() > 1 {
                        anyhow::bail!("read again");
                    }
                    Ok(found_in_probe(&["shared.rs"]))
                },
            );
            assert!(batches.get() > 1, "the targets span more than one chunk");
            for target in &targets {
                assert!(
                    matches!(&resolutions[target.as_str()], crate::traits::TargetResolution::Resolved(id) if id == "shared.rs"),
                    "{target}: {:?}",
                    resolutions[target.as_str()]
                );
            }
            Ok(())
        })
        .await
        .unwrap();
}

/// As on main, a target fails when any of its candidate reads fails, even if
/// a higher-priority candidate was found.
#[tokio::test]
async fn a_failed_candidate_fails_the_target_even_when_a_better_one_was_found() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            let resolutions = resolve_declared_targets_with(
                conn,
                "probe",
                Ok(3),
                ["x/plain.rs"].into_iter(),
                |_, batch| {
                    if batch == ["plain.rs"] {
                        anyhow::bail!("plain.rs could not be read");
                    }
                    if batch.contains(&"plain.rs") {
                        anyhow::bail!("this batch failed");
                    }
                    Ok(found_in_probe(&["probe::3::x/plain.rs"])
                        .into_iter()
                        .filter(|(id, _)| batch.contains(&id.as_str()))
                        .collect())
                },
            );
            assert!(
                matches!(&resolutions["x/plain.rs"], crate::traits::TargetResolution::Failed(e) if e == "plain.rs could not be read"),
                "{:?}",
                resolutions["x/plain.rs"]
            );
            Ok(())
        })
        .await
        .unwrap();
}

/// A link into another project is judged by the type of its target there:
/// a fact extracted from a fact is a role mismatch.
#[tokio::test]
async fn a_link_into_another_project_is_judged_by_its_target_type() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            conn.query("CREATE (:Memory {id: 'plain', namespace: 'other', memory_type: 'fact', content: 'x', metadata: '{}', embedding: CAST([0.1, 0.1, 0.1, 0.1] AS FLOAT[4])})")?;
            conn.query("CREATE NODE TABLE IF NOT EXISTS LegacyIdAlias (id STRING, namespace STRING, canonical_id STRING, PRIMARY KEY (canonical_id))")?;
            Ok(())
        })
        .await
        .unwrap();
    let row = serde_json::json!({
        "content": "a fact", "user_id": "u", "location": "", "location_lines": "",
        "memory_type": "fact", "metadata": { "extracted_from": ["other::plain"] },
    });
    let row = SearchResult {
        id: "declarer".to_string(),
        score: 0.0,
        payload: serde_json::from_value(row).unwrap(),
        evidence: None,
    };
    let warnings = store.shape_warnings_for("probe", &[row]).await.unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w["id"] == "declarer" && w["field"] == "metadata.extracted_from"),
        "{warnings:?}"
    );
}

/// On a cold alias cache, loading the aliases can recover a row with no
/// namespace that the first type read missed. The type read finds it, as
/// `get` does, and the shape check judges a link to it.
#[tokio::test]
async fn a_row_recovered_by_the_alias_load_is_read_again() {
    use crate::store::ladybug::tests::common::{insert_row, memory_ddl, open, seed};
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("x", None, r#"{"namespace":"probe"}"#)],
    );
    let store = open(&db);
    let row = serde_json::json!({
        "content": "a fact", "user_id": "u", "location": "", "location_lines": "",
        "memory_type": "fact", "metadata": { "extracted_from": ["x"] },
    });
    let row = SearchResult {
        id: "declarer".to_string(),
        score: 0.0,
        payload: serde_json::from_value(row).unwrap(),
        evidence: None,
    };
    let warnings = store.shape_warnings_for("probe", &[row]).await.unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w["id"] == "declarer" && w["field"] == "metadata.extracted_from"),
        "{warnings:?}"
    );
    let (_, alone) = store.get("probe", "x").await.unwrap().expect("get finds x");
    let types = store
        .memory_types([("probe".to_string(), "x".to_string())].into())
        .await
        .unwrap();
    assert_eq!(
        types.get(&("probe".to_string(), "x".to_string())),
        Some(&alone.memory_type)
    );
}

/// The alias fallback prefers the asked id when both rows exist.
#[test]
fn the_asked_id_beats_its_alias() {
    let asked = ("probe".to_string(), "probe::src/x.rs".to_string());
    let stored = ("probe".to_string(), "src/x.rs".to_string());
    let both: HashMap<(String, String), String> = [
        (asked.clone(), "rule".to_string()),
        (stored.clone(), "file".to_string()),
    ]
    .into();
    assert_eq!(
        asked_else_alias(&both, &asked, &stored).map(String::as_str),
        Some("rule")
    );
    let alias_only: HashMap<(String, String), String> =
        [(stored.clone(), "file".to_string())].into();
    assert_eq!(
        asked_else_alias(&alias_only, &asked, &stored).map(String::as_str),
        Some("file")
    );
}

/// A failed type read keeps the engine's message, so a full buffer pool
/// still gets its advice on the way out of the store turn, as `get` does.
#[tokio::test]
async fn a_failed_type_read_keeps_its_cause() {
    let store = retired_test_store().await;
    let err = store
        .with_conn(|conn| {
            let ids: std::collections::BTreeSet<String> = ["target".to_string()].into();
            let full = |_: &Connection, _: &[&str]| -> Result<HashMap<String, LinkedNode>> {
                anyhow::bail!(
                    "Buffer manager exception: Unable to allocate memory! The buffer pool is full and no memory could be freed!"
                )
            };
            linked_nodes_with(conn, &ids, &full)
        })
        .await
        .err()
        .expect("the read fails");
    let text = err.to_string();
    assert!(text.contains("could not read link target target"), "{text}");
    assert!(text.contains("The buffer pool is full"), "{text}");
    assert!(text.contains("store.buffer_pool_bytes"), "{text}");
}

/// On a store whose generation read fails, the broken-link check reports a
/// path link as `unresolvable` and still finds a link that exists as written.
#[tokio::test]
async fn a_failed_generation_read_reaches_the_link_check() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            for (id, metadata) in [
                ("target", "{}"),
                ("source", r#"{"related_to": ["target", "src/a.rs"]}"#),
            ] {
                conn.query(&format!("CREATE (:Memory {{id: '{id}', namespace: 'probe', memory_type: 'fact', metadata: '{metadata}'}})"))?;
            }
            conn.query("ALTER TABLE IngestGeneration DROP active_generation")?;
            Ok(())
        })
        .await
        .unwrap();
    let reply = store.dangling_edges("probe").await.unwrap();
    let broken: Vec<(&str, &str)> = reply
        .iter()
        .map(|e| {
            (
                e["declared_target"].as_str().unwrap(),
                e["reason"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(broken, [("src/a.rs", "unresolvable")], "{reply:?}");
}

/// The keyed lookup reads the table on its primary key, not with a scan.
#[tokio::test]
async fn link_targets_are_looked_up_on_the_primary_key() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            for i in 0..50 {
                conn.query(&format!("CREATE (:Memory {{id: 'n{i}', namespace: 'probe', memory_type: 'fact', metadata: '{{}}'}})"))?;
            }
            let query = keyed_lookup_query(&["n1", "n2"], "b.namespace");
            let mut plan = String::new();
            for row in conn.query(&format!("EXPLAIN {query}"))? {
                for cell in row.row_result()? {
                    plan.push_str(&format!("{cell}\n"));
                }
            }
            assert!(
                plan.contains("QUERY_PRIMARY_KEY_LOOKUP") && !plan.contains("SCAN_NODE_TABLE"),
                "{plan}"
            );
            Ok(())
        })
        .await
        .unwrap();
}

/// Reading the types together finds the namespace and type `get` finds one by
/// one, a row known by an older id included, and nothing else. A row with no
/// namespace is not found under the empty one. Embeddings are not compared.
#[tokio::test]
async fn memory_types_are_read_together_as_get_reads_them() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            for (id, namespace, kind) in [
                ("plain", "probe", "fact"),
                ("src/bare.rs", "probe", "file"),
                ("probe::src/new.rs", "probe", "file"),
                ("foreign", "other", "task"),
                ("held", QUARANTINE_NAMESPACE, "fact"),
                ("blank", "", "fact"),
            ] {
                conn.query(&format!("CREATE (:Memory {{id: '{id}', namespace: '{namespace}', memory_type: '{kind}', content: '', metadata: '{{}}', embedding: CAST([0.1, 0.1, 0.1, 0.1] AS FLOAT[4])}})"))?;
            }
            conn.query("CREATE (:Memory {id: 'lost', memory_type: 'fact', content: '', metadata: '{}', embedding: CAST([0.1, 0.1, 0.1, 0.1] AS FLOAT[4])})")?;
            conn.query("CREATE NODE TABLE IF NOT EXISTS LegacyIdAlias (id STRING, namespace STRING, canonical_id STRING, PRIMARY KEY (canonical_id))")?;
            conn.query("CREATE (:LegacyIdAlias {id: 'src/bare.rs', canonical_id: 'probe::src/bare.rs', namespace: 'probe'})")?;
            Ok(())
        })
        .await
        .unwrap();
    store.load_legacy_aliases().await.unwrap();
    let mut wanted = std::collections::BTreeSet::new();
    for namespace in ["probe", "other", QUARANTINE_NAMESPACE, ""] {
        for id in [
            "plain",
            "src/bare.rs",
            "probe::src/bare.rs",
            "src/new.rs",
            "probe::src/new.rs",
            "foreign",
            "held",
            "blank",
            "lost",
            "gone",
        ] {
            wanted.insert((namespace.to_string(), id.to_string()));
        }
    }
    let types = store.memory_types(wanted.clone()).await.unwrap();
    for key in &wanted {
        let alone = store
            .get(&key.0, &key.1)
            .await
            .unwrap()
            .map(|(_, row)| row.memory_type);
        assert_eq!(types.get(key).cloned(), alone, "{key:?}");
    }
    let aliased = ("probe".to_string(), "probe::src/bare.rs".to_string());
    assert_eq!(types.get(&aliased).map(String::as_str), Some("file"));
    assert!(types.contains_key(&(String::new(), "blank".to_string())));
    assert!(!types.contains_key(&(String::new(), "lost".to_string())));
    assert!(types.len() > 3 && types.len() < wanted.len());
}

/// When ordinary resolution finds nothing (`Missing`), a short id of at least
/// 7 bytes counts as a link if exactly one memory of the namespace that is
/// neither archived nor retired starts with it. Only rows with a string id and
/// string metadata are considered.
#[tokio::test]
async fn a_short_id_is_no_broken_link_when_one_memory_starts_with_it() {
    let store = retired_test_store().await;
    for id in ["abcdefgh-1", "twinned-1", "twinned-2"] {
        let row = retired_test_payload("fact", "agent", json!({}));
        store.upsert("probe", id, vec![0.1; 4], row).await.unwrap();
    }
    let row = retired_test_payload(
        "rule",
        "agent",
        json!({"related_to": ["abcdefgh", "twinned", "abcdef"]}),
    );
    store
        .upsert("probe", "declarer", vec![0.1; 4], row)
        .await
        .unwrap();
    let broken: Vec<String> = store
        .dangling_edges("probe")
        .await
        .unwrap()
        .iter()
        .map(|d| d["declared_target"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(broken, ["twinned", "abcdef"]);
}

/// The short-id rule looks at two ids after the short one; it must answer as
/// counting every id that starts with it did.
#[test]
fn a_short_id_names_one_id_as_counting_them_all_does() {
    let known: std::collections::BTreeSet<String> = [
        "abcdefgh-1",
        "abcdefgh-2",
        "abcdefgh-10",
        "abcdefghij",
        "abcdefgz",
        "twinned-1",
        "twinned-2",
        "twinned",
        "solo-id-1",
        "solo-id-1x",
        "zzzzzzz",
        "a",
        "",
    ]
    .map(str::to_string)
    .into();
    let mut short_ids: std::collections::BTreeSet<String> = known
        .iter()
        .flat_map(|id| (0..=id.len()).map(|cut| id[..cut].to_string()))
        .collect();
    short_ids.extend(["abcdefgi", "solo-id-2", "zzzzzzzz", "~~~~~~~"].map(str::to_string));
    let mut answers = std::collections::BTreeSet::new();
    for short_id in &short_ids {
        let counted = short_id.len() >= 7
            && known
                .iter()
                .filter(|id| id.starts_with(short_id.as_str()))
                .count()
                == 1;
        assert_eq!(
            short_id_names_one(&known, short_id),
            counted,
            "{short_id:?}"
        );
        answers.insert(counted);
    }
    assert_eq!(answers.len(), 2, "both answers occur");
}

/// Types are read past one batch: rows in the first and the last are found.
#[tokio::test]
async fn memory_types_are_read_past_one_batch() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            for (id, kind) in [("aaa-first", "fact"), ("zzz-last", "rule")] {
                conn.query(&format!("CREATE (:Memory {{id: '{id}', namespace: 'probe', memory_type: '{kind}', content: '', metadata: '{{}}', embedding: CAST([0.1, 0.1, 0.1, 0.1] AS FLOAT[4])}})"))?;
            }
            conn.query("CREATE NODE TABLE IF NOT EXISTS LegacyIdAlias (id STRING, namespace STRING, canonical_id STRING, PRIMARY KEY (canonical_id))")?;
            Ok(())
        })
        .await
        .unwrap();
    let mut wanted: std::collections::BTreeSet<(String, String)> = (0..TARGET_LOOKUP_BATCH + 100)
        .map(|i| ("probe".to_string(), format!("m{i:04}")))
        .collect();
    wanted.insert(("probe".to_string(), "aaa-first".to_string()));
    wanted.insert(("probe".to_string(), "zzz-last".to_string()));
    let types = store.memory_types(wanted).await.unwrap();
    let expected: HashMap<(String, String), String> = [
        (
            ("probe".to_string(), "aaa-first".to_string()),
            "fact".to_string(),
        ),
        (
            ("probe".to_string(), "zzz-last".to_string()),
            "rule".to_string(),
        ),
    ]
    .into();
    assert_eq!(types, expected);
}
