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
    let wanted = ["target".to_string()].into();
    let got = store.link_target_types("probe", wanted).await.unwrap();
    assert!(got.types.is_empty(), "{got:?}");
    assert!(
        got.unread["target"].contains("link target type could not be read: target"),
        "{got:?}"
    );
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

/// When the active generation cannot be read, every target left to infer
/// fails, even one stored under the path as written, since a
/// generation-scoped row would outrank it. A qualified target found as
/// written needs no generation.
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
                    "x",
                ]
                .into_iter(),
                |_, batch| {
                    Ok(found_in_probe(&[
                        "probe::kept",
                        "kept-bare",
                        "src/c.rs",
                        "x",
                        "probe::3::x",
                    ])
                    .into_iter()
                    .filter(|(id, _)| batch.contains(&id.as_str()))
                    .collect())
                },
            );
            assert!(
                matches!(&resolutions["probe::kept"], TargetResolution::Resolved(id) if id == "probe::kept"),
                "{:?}",
                resolutions["probe::kept"]
            );
            assert!(matches!(resolutions["other::gone"], TargetResolution::Missing));
            // The first target, in sorted order, carries the error; the rest
            // name it instead of repeating it.
            assert!(
                matches!(&resolutions["kept-bare"], TargetResolution::Failed(e) if e == "generation read failed"),
                "{:?}",
                resolutions["kept-bare"]
            );
            for target in ["probe::src/b.rs", "probe::src/c.rs", "src/a.rs", "x"] {
                assert!(
                    matches!(&resolutions[target], TargetResolution::Failed(e) if e == "active generation read failed; see kept-bare"),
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
                    memory_type: Ok("fact".to_string()),
                };
                Ok([(batch[0].to_string(), node)].into())
            };
            let (nodes, unread) = linked_nodes_with(conn, &ids, &reader);
            assert!(unread.is_empty(), "the singles read fine: {unread:?}");
            assert_eq!(nodes.len(), 2);
            Ok(())
        })
        .await
        .unwrap();
}

/// The type read stops at the first id it cannot read: when every read fails,
/// it costs one batch read and one single read, not one per id.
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
            let (nodes, unread) = linked_nodes_with(conn, &ids, &failing);
            assert!(nodes.is_empty());
            assert_eq!(unread.len(), 1, "{unread:?}");
            assert_eq!(reads.get(), 2);
            Ok(())
        })
        .await
        .unwrap();
}

/// When only the last id of a batch fails, the batch is read again one id at
/// a time up to it: one batch read plus one single read per id.
#[tokio::test]
async fn a_type_read_failing_on_the_last_id_reads_each_id_once() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            let ids: std::collections::BTreeSet<String> = (0..TARGET_LOOKUP_BATCH)
                .map(|i| format!("m{i:04}"))
                .collect();
            let last = ids.iter().next_back().unwrap().clone();
            let reads = std::cell::Cell::new(0);
            let reader = |_: &Connection, batch: &[&str]| -> Result<HashMap<String, LinkedNode>> {
                reads.set(reads.get() + 1);
                if batch.contains(&last.as_str()) {
                    anyhow::bail!("the last id is broken");
                }
                Ok(batch
                    .iter()
                    .map(|id| {
                        let node = LinkedNode {
                            memory_type: Ok("fact".to_string()),
                        };
                        (id.to_string(), node)
                    })
                    .collect())
            };
            let (nodes, unread) = linked_nodes_with(conn, &ids, &reader);
            assert_eq!(nodes.len(), TARGET_LOOKUP_BATCH - 1);
            assert_eq!(unread.keys().collect::<Vec<_>>(), [&last], "{unread:?}");
            assert_eq!(reads.get(), 1 + TARGET_LOOKUP_BATCH);
            Ok(())
        })
        .await
        .unwrap();
}

/// A failed batch of one id is not read again: the failure costs one read.
#[tokio::test]
async fn a_type_read_failing_on_a_single_id_reads_it_once() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            let ids: std::collections::BTreeSet<String> = ["m0000".to_string()].into();
            let reads = std::cell::Cell::new(0);
            let reader = |_: &Connection, _: &[&str]| -> Result<HashMap<String, LinkedNode>> {
                reads.set(reads.get() + 1);
                anyhow::bail!("the only id is broken")
            };
            let (nodes, unread) = linked_nodes_with(conn, &ids, &reader);
            assert!(nodes.is_empty());
            assert_eq!(unread.keys().collect::<Vec<_>>(), ["m0000"], "{unread:?}");
            assert_eq!(reads.get(), 1);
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

/// A link into another project is judged by the type of the row it names
/// there, the row the broken-link check finds: a fact extracted from a fact is
/// a role mismatch. A row of that project stored under a bare id is not what
/// `other::bare` names, so that link is broken and gets no role warning.
#[tokio::test]
async fn a_link_into_another_project_is_judged_by_its_target_type() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            for id in ["other::plain", "bare"] {
                conn.query(&format!("CREATE (:Memory {{id: '{id}', namespace: 'other', memory_type: 'fact', content: 'x', metadata: '{{}}'}})"))?;
            }
            conn.query(r#"CREATE (:Memory {id: 'declarer', namespace: 'probe', memory_type: 'fact', content: 'a fact', metadata: '{"extracted_from": ["other::plain", "other::bare"]}'})"#)?;
            Ok(())
        })
        .await
        .unwrap();
    // Each declaration alone, so a check that stripped the namespace (and
    // judged `other::bare` by the fact stored under `bare`) would fail here.
    let plain = declaring_row(json!({ "extracted_from": ["other::plain"] }));
    let warnings = store.shape_warnings_for("probe", &[plain]).await.unwrap();
    let mismatches: Vec<_> = warnings
        .iter()
        .filter(|w| w["field"] == "metadata.extracted_from")
        .collect();
    assert_eq!(mismatches.len(), 1, "{warnings:?}");
    assert!(
        mismatches[0]["why"].as_str().is_some_and(
            |why| why.contains("endpoint role mismatch") && why.contains("target=fact")
        ),
        "{warnings:?}"
    );
    let bare = declaring_row(json!({ "extracted_from": ["other::bare"] }));
    let warnings = store.shape_warnings_for("probe", &[bare]).await.unwrap();
    assert!(
        !warnings
            .iter()
            .any(|w| w["field"] == "metadata.extracted_from"),
        "{warnings:?}"
    );
    let broken: Vec<String> = store
        .dangling_edges("probe")
        .await
        .unwrap()
        .iter()
        .map(|d| d["declared_target"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(broken, ["other::bare"]);
}

/// A row named `declarer` of type fact that declares `metadata`.
fn declaring_row(metadata: serde_json::Value) -> SearchResult {
    let row = json!({
        "content": "a fact", "user_id": "u", "location": "", "location_lines": "",
        "memory_type": "fact", "metadata": metadata,
    });
    SearchResult {
        id: "declarer".to_string(),
        score: 0.0,
        payload: serde_json::from_value(row).unwrap(),
        evidence: None,
    }
}

/// A generation-scoped link is judged by its own row, not by a row stored
/// under the id left after stripping the first namespace (`3::src/...`).
/// A fact extracted from a fact is a mismatch; from a task it is not.
#[tokio::test]
async fn a_generation_scoped_link_is_judged_by_its_own_row() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            for (id, kind) in [
                ("probe::3::src/a.rs", "fact"),
                ("3::src/a.rs", "task"),
                ("probe::3::src/t.rs", "task"),
                ("3::src/t.rs", "fact"),
            ] {
                conn.query(&format!("CREATE (:Memory {{id: '{id}', namespace: 'probe', memory_type: '{kind}', content: 'x', metadata: '{{}}'}})"))?;
            }
            conn.query("CREATE (:IngestGeneration {id: 'probe:src', namespace: 'probe', source_key: 'src', active_generation: 3})")?;
            Ok(())
        })
        .await
        .unwrap();
    for (target, warned) in [("probe::3::src/a.rs", true), ("probe::3::src/t.rs", false)] {
        let row = declaring_row(json!({ "extracted_from": [target] }));
        let warnings = store.shape_warnings_for("probe", &[row]).await.unwrap();
        let mismatch = warnings
            .iter()
            .any(|w| w["field"] == "metadata.extracted_from");
        assert_eq!(mismatch, warned, "{target}: {warnings:?}");
    }
}

/// The shape check reads the type of exactly the row the broken-link check
/// resolves, for every spelling of a target: a plain id, a path, a target
/// qualified with this or another namespace, a generation-scoped one, a short
/// id, a missing and an ambiguous one. Every row has its own type, so a type
/// names the row it came from.
#[tokio::test]
async fn the_shape_check_reads_the_row_the_link_check_resolves() {
    let store = retired_test_store().await;
    // (target, row whose type the shape check reads, broken-link reason)
    let cases: [(&str, Option<&str>, Option<&str>); 10] = [
        ("plain", Some("plain"), None),
        ("src/path.rs", Some("probe::3::src/path.rs"), None),
        ("probe::src/q.rs", Some("probe::src/q.rs"), None),
        ("probe::src/own.rs", Some("src/own.rs"), None),
        ("other::3::src/b.rs", Some("other::3::src/b.rs"), None),
        ("probe::3::src/a.rs", Some("probe::3::src/a.rs"), None),
        ("other::bare-other", None, Some("missing")),
        ("abcdefgh", None, None),
        ("nowhere.rs", None, Some("missing")),
        ("x/lib/dup.rs", None, Some("ambiguous")),
    ];
    let targets: Vec<&str> = cases.iter().map(|(target, _, _)| *target).collect();
    let declared = json!({ "related_to": targets }).to_string();
    store
        .with_conn(move |conn| {
            for (id, namespace) in [
                ("probe::3::src/a.rs", "probe"),
                ("3::src/a.rs", "probe"),
                ("plain", "probe"),
                ("probe::3::src/path.rs", "probe"),
                ("src/own.rs", "probe"),
                ("probe::src/q.rs", "probe"),
                ("abcdefgh-1", "probe"),
                ("probe::3::lib/dup.rs", "probe"),
                ("dup.rs", "probe"),
                ("other::3::src/b.rs", "other"),
                ("bare-other", "other"),
            ] {
                conn.query(&format!(
                    "CREATE (:Memory {{id: '{id}', namespace: '{namespace}', memory_type: 't:{id}', content: 'x', metadata: '{{}}'}})"
                ))?;
            }
            conn.query("CREATE (:IngestGeneration {id: 'probe:src', namespace: 'probe', source_key: 'src', active_generation: 3})")?;
            conn.query(&format!(
                "CREATE (:Memory {{id: 'declarer', namespace: 'probe', memory_type: 'fact', content: 'x', metadata: '{}'}})",
                escape_ladybug_string(&declared)
            ))?;
            Ok(())
        })
        .await
        .unwrap();
    let broken: HashMap<String, String> = store
        .dangling_edges("probe")
        .await
        .unwrap()
        .iter()
        .map(|d| {
            (
                d["declared_target"].as_str().unwrap().to_string(),
                d["reason"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let types = store
        .link_target_types("probe", targets.iter().map(|t| t.to_string()).collect())
        .await
        .unwrap()
        .types;
    for (target, row, reason) in cases {
        assert_eq!(
            broken.get(target).map(String::as_str),
            reason,
            "broken-link check on {target}"
        );
        assert_eq!(
            types.get(target).cloned(),
            row.map(|id| format!("t:{id}")),
            "shape check on {target}"
        );
    }
    assert_eq!(types.len(), 6, "{types:?}");
}

/// A legacy alias is not a link target: a target whose canonical id is
/// found only through the alias map is missing to the broken-link check, and
/// the shape check reads no type for it, so it gives no endpoint warning.
#[tokio::test]
async fn a_target_known_only_by_its_legacy_alias_is_missing() {
    // A store that has written once has its alias table.
    let (_dir, store) = crate::store::ladybug::tests::common::searchable_store().await;
    let declared = json!({ "extracted_from": ["probe::lib/x.rs"] });
    let stored = declared.to_string();
    store
        .with_conn(move |conn| {
            conn.query("CREATE (:Memory {id: 'legacy-x', namespace: 'probe', memory_type: 'fact', content: 'x', metadata: '{}'})")?;
            conn.query("CREATE (:LegacyIdAlias {canonical_id: 'probe::lib/x.rs', id: 'legacy-x', namespace: 'probe'})")?;
            conn.query(&format!(
                "CREATE (:Memory {{id: 'declarer', namespace: 'probe', memory_type: 'fact', content: 'x', metadata: '{}'}})",
                escape_ladybug_string(&stored)
            ))?;
            Ok(())
        })
        .await
        .unwrap();
    store.invalidate_legacy_aliases();
    assert_eq!(
        store
            .resolve_legacy_alias("probe", "probe::lib/x.rs")
            .await
            .unwrap()
            .as_deref(),
        Some("legacy-x"),
        "the alias map names the row"
    );
    let broken = store.dangling_edges("probe").await.unwrap();
    assert!(
        broken
            .iter()
            .any(|d| d["declared_target"] == "probe::lib/x.rs" && d["reason"] == "missing"),
        "{broken:?}"
    );
    let got = store
        .link_target_types("probe", ["probe::lib/x.rs".to_string()].into())
        .await
        .unwrap();
    assert!(got.types.is_empty() && got.unread.is_empty(), "{got:?}");
    let warnings = store
        .shape_warnings_for("probe", &[declaring_row(declared)])
        .await
        .unwrap();
    assert!(
        !warnings
            .iter()
            .any(|w| w["field"] == "metadata.extracted_from"),
        "{warnings:?}"
    );
}

/// A row with no namespace, as an older binary left it, is found as the
/// broken-link check finds it, and the shape check judges a link to it with
/// the type `get` reads.
#[tokio::test]
async fn a_row_with_no_namespace_is_judged_as_get_reads_it() {
    use crate::store::ladybug::tests::common::{insert_row, memory_ddl, open, seed};
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("x", None, r#"{"namespace":"probe"}"#)],
    );
    let store = open(&db);
    let row = declaring_row(json!({ "extracted_from": ["x"] }));
    let warnings = store.shape_warnings_for("probe", &[row]).await.unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w["id"] == "declarer" && w["field"] == "metadata.extracted_from"),
        "{warnings:?}"
    );
    let (_, alone) = store.get("probe", "x").await.unwrap().expect("get finds x");
    let types = store
        .link_target_types("probe", ["x".to_string()].into())
        .await
        .unwrap()
        .types;
    assert_eq!(types.get("x"), Some(&alone.memory_type));
}

/// A failed type read keeps the engine's message, and its warning adds the
/// advice for a full buffer pool, as `get` does.
#[tokio::test]
async fn a_failed_type_read_keeps_its_cause() {
    let store = retired_test_store().await;
    let got = store
        .with_conn(|conn| {
            let ids: std::collections::BTreeSet<String> = ["target".to_string()].into();
            let full = |_: &Connection, _: &[&str]| -> Result<HashMap<String, LinkedNode>> {
                anyhow::bail!(
                    "Buffer manager exception: Unable to allocate memory! The buffer pool is full and no memory could be freed!"
                )
            };
            let resolutions = [(
                "target",
                crate::traits::TargetResolution::Resolved("target".to_string()),
            )]
            .into_iter()
            .collect();
            Ok(resolved_link_types_with(conn, resolutions, |conn, _| {
                linked_nodes_with(conn, &ids, &full)
            }))
        })
        .await
        .unwrap();
    assert!(got.types.is_empty());
    let text = &got.unread["target"];
    assert!(text.contains("The buffer pool is full"), "{text}");
    assert!(text.contains("store.buffer_pool_bytes"), "{text}");
}

/// A short failure reason names a long id only by its first 128 bytes, cut
/// on a char boundary, so many reasons do not each copy the whole id.
#[test]
fn a_short_failure_reason_bounds_the_id_it_names() {
    assert_eq!(failed_id_ref("probe::a"), "probe::a");
    let long = format!("{}é{}", "a".repeat(127), "z".repeat(70_000));
    let got = failed_id_ref(&long);
    assert_eq!(got, format!("{}...", "a".repeat(127)));
}

/// A failed resolution keeps the engine's advice too, as a failed type read
/// does: a full buffer pool met while resolving still names the setting.
#[tokio::test]
async fn a_failed_resolution_keeps_its_cause() {
    let store = retired_test_store().await;
    let reason = store
        .with_conn(|conn| {
            let full = |_: &Connection, _: &[&str]| -> Result<HashMap<String, Option<String>>> {
                anyhow::bail!(
                    "Buffer manager exception: Unable to allocate memory! The buffer pool is full and no memory could be freed!"
                )
            };
            let resolutions =
                resolve_declared_targets_with(conn, "probe", Ok(0), ["probe::x"].into_iter(), full);
            assert!(matches!(
                &resolutions["probe::x"],
                crate::traits::TargetResolution::Failed(_)
            ));
            let got = resolved_link_types_with(conn, resolutions, |_, _| Default::default());
            Ok(got.unread["probe::x"].clone())
        })
        .await
        .unwrap();
    assert!(reason.contains("The buffer pool is full"), "{reason}");
    assert!(reason.contains("store.buffer_pool_bytes"), "{reason}");
}

/// On a store whose generation read fails, the broken-link check reports
/// every unqualified link as `unresolvable`, even one whose row exists as
/// written, and still finds a qualified link that exists as written. The
/// shape check reports the failed target instead of reading it as clean.
#[tokio::test]
async fn a_failed_generation_read_reaches_the_link_check() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            for (id, metadata) in [
                ("target", "{}"),
                ("probe::kept", "{}"),
                (
                    "source",
                    r#"{"related_to": ["target", "src/a.rs", "probe::kept"]}"#,
                ),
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
    assert_eq!(
        broken,
        [("target", "unresolvable"), ("src/a.rs", "unresolvable")],
        "{reply:?}"
    );
    let kept = store
        .link_target_types("probe", ["probe::kept".to_string()].into())
        .await
        .unwrap()
        .types;
    assert_eq!(kept.get("probe::kept").map(String::as_str), Some("fact"));
    let got = store
        .link_target_types("probe", ["target".to_string()].into())
        .await
        .unwrap();
    assert!(got.types.is_empty(), "{got:?}");
    assert!(
        got.unread["target"].contains("link target could not be resolved: target"),
        "{got:?}"
    );
}

/// A store with no `IngestGeneration` table has published no generation: a
/// plain target resolves as generation 0, in both checks, rather than failing.
#[tokio::test]
async fn a_store_without_the_generation_table_reads_as_generation_zero() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            for (id, metadata) in [("target", "{}"), ("source", r#"{"related_to": ["target"]}"#)] {
                conn.query(&format!("CREATE (:Memory {{id: '{id}', namespace: 'probe', memory_type: 'fact', metadata: '{metadata}'}})"))?;
            }
            conn.query("DROP TABLE IngestGeneration")?;
            Ok(())
        })
        .await
        .unwrap();
    let reply = store.dangling_edges("probe").await.unwrap();
    assert!(reply.is_empty(), "{reply:?}");
    let types = store
        .link_target_types("probe", ["target".to_string()].into())
        .await
        .unwrap()
        .types;
    assert_eq!(types.get("target").map(String::as_str), Some("fact"));
}

/// A resolved target whose memory type is NULL has no role to judge, so it
/// is reported as unread rather than judged by the text of a NULL.
#[tokio::test]
async fn a_target_with_a_null_type_is_reported_unread() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            conn.query(
                "CREATE (:Memory {id: 'probe::untyped', namespace: 'probe', metadata: '{}'})",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let got = store
        .link_target_types("probe", ["probe::untyped".to_string()].into())
        .await
        .unwrap();
    assert!(got.types.is_empty(), "{got:?}");
    let text = &got.unread["probe::untyped"];
    assert!(
        text.contains("link target type could not be read: probe::untyped"),
        "{text}"
    );
    assert!(text.contains("no string memory type"), "{text}");
}

/// A legacy row with no namespace whose id carries the quarantine prefix is
/// found by the broken-link check, and the shape check finds it too, alone
/// or alongside other targets.
#[tokio::test]
async fn a_quarantine_spelled_legacy_row_resolves_as_the_link_check_finds_it() {
    let store = retired_test_store().await;
    let legacy = format!("{QUARANTINE_NAMESPACE}::x");
    let declared = json!({ "related_to": [legacy.clone(), "target"] }).to_string();
    store
        .with_conn({
            let legacy = legacy.clone();
            move |conn| {
                conn.query(&format!(
                    "CREATE (:Memory {{id: '{}', memory_type: 'legacy', metadata: '{{}}'}})",
                    escape_ladybug_string(&legacy)
                ))?;
                conn.query("CREATE (:Memory {id: 'target', namespace: 'probe', memory_type: 'fact', metadata: '{}'})")?;
                conn.query(&format!(
                    "CREATE (:Memory {{id: 'source', namespace: 'probe', memory_type: 'fact', metadata: '{}'}})",
                    escape_ladybug_string(&declared)
                ))?;
                Ok(())
            }
        })
        .await
        .unwrap();
    let reply = store.dangling_edges("probe").await.unwrap();
    assert!(reply.is_empty(), "{reply:?}");
    let types = store
        .link_target_types("probe", [legacy.clone(), "target".to_string()].into())
        .await
        .unwrap()
        .types;
    assert_eq!(types.get(&legacy).map(String::as_str), Some("legacy"));
    assert_eq!(types.get("target").map(String::as_str), Some("fact"));
    let alone = store
        .link_target_types("probe", [legacy.clone()].into())
        .await
        .unwrap()
        .types;
    assert_eq!(alone.get(&legacy).map(String::as_str), Some("legacy"));
}

/// A NULL or negative generation pointer is skipped, as the write path skips
/// it: beside a valid pointer the valid one counts, and a namespace with only
/// such pointers reads as generation 0. Both checks then agree with the
/// write-path lookup.
#[tokio::test]
async fn a_null_or_negative_generation_pointer_is_skipped_as_on_write() {
    for bad in ["", ", active_generation: -1"] {
        for with_valid in [false, true] {
            let store = retired_test_store().await;
            store
                .with_conn(move |conn| {
                    for (id, memory_type, metadata) in [
                        ("x", "bare", "{}"),
                        ("probe::3::x", "scoped", "{}"),
                        ("source", "fact", r#"{"related_to": ["x"]}"#),
                    ] {
                        conn.query(&format!("CREATE (:Memory {{id: '{id}', namespace: 'probe', memory_type: '{memory_type}', metadata: '{metadata}'}})"))?;
                    }
                    conn.query(&format!("CREATE (:IngestGeneration {{id: 'probe:bad', namespace: 'probe', source_key: 'bad'{bad}}})"))?;
                    if with_valid {
                        conn.query("CREATE (:IngestGeneration {id: 'probe:src', namespace: 'probe', source_key: 'src', active_generation: 3})")?;
                    }
                    Ok(())
                })
                .await
                .unwrap();
            let case = format!("{bad:?} with_valid={with_valid}");
            let on_write = store
                .with_conn(|conn| Ok(resolve_target_on_write(conn, "probe", "x")))
                .await
                .unwrap();
            let want = if with_valid { "probe::3::x" } else { "x" };
            assert!(
                matches!(&on_write, crate::traits::TargetResolution::Resolved(id) if id == want),
                "{case}: {on_write:?}"
            );
            let reply = store.dangling_edges("probe").await.unwrap();
            assert!(reply.is_empty(), "{case}: {reply:?}");
            let got = store
                .link_target_types("probe", ["x".to_string()].into())
                .await
                .unwrap();
            let want_type = if with_valid { "scoped" } else { "bare" };
            assert_eq!(
                got.types.get("x").map(String::as_str),
                Some(want_type),
                "{case}: {got:?}"
            );
        }
    }
}

/// One untyped target is reported on its own; the targets read after it are
/// still judged.
#[tokio::test]
async fn an_untyped_target_does_not_stop_the_type_read() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            conn.query("CREATE (:Memory {id: 'probe::a', namespace: 'probe', metadata: '{}'})")?;
            for id in ["probe::b", "probe::z"] {
                conn.query(&format!("CREATE (:Memory {{id: '{id}', namespace: 'probe', memory_type: 'fact', metadata: '{{}}'}})"))?;
            }
            Ok(())
        })
        .await
        .unwrap();
    let row = declaring_row(json!({ "extracted_from": ["probe::a", "probe::b", "probe::z"] }));
    let warnings = store.shape_warnings_for("probe", &[row]).await.unwrap();
    let whys: Vec<&str> = warnings
        .iter()
        .filter(|w| w["field"] == "metadata.extracted_from")
        .filter_map(|w| w["why"].as_str())
        .collect();
    assert!(
        whys.iter().any(|why| why
            .starts_with("link target type could not be read: probe::a: no string memory type")),
        "{whys:?}"
    );
    assert_eq!(
        whys.iter()
            .filter(|why| why.contains("endpoint role mismatch"))
            .count(),
        2,
        "{whys:?}"
    );
}

/// A generation-scoped row outranks the row stored under the path as
/// written, so an unqualified target needs the generation to be judged.
#[tokio::test]
async fn a_scoped_row_outranks_the_bare_row_and_needs_the_generation() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            for (id, memory_type) in [("x", "bare"), ("probe::3::x", "scoped")] {
                conn.query(&format!("CREATE (:Memory {{id: '{id}', namespace: 'probe', memory_type: '{memory_type}', metadata: '{{}}'}})"))?;
            }
            conn.query("CREATE (:IngestGeneration {id: 'probe:src', namespace: 'probe', source_key: 'src', active_generation: 3})")?;
            Ok(())
        })
        .await
        .unwrap();
    let types = store
        .link_target_types("probe", ["x".to_string()].into())
        .await
        .unwrap()
        .types;
    assert_eq!(types.get("x").map(String::as_str), Some("scoped"));
    store
        .with_conn(|conn| {
            conn.query("ALTER TABLE IngestGeneration DROP active_generation")?;
            Ok(())
        })
        .await
        .unwrap();
    let got = store
        .link_target_types("probe", ["x".to_string()].into())
        .await
        .unwrap();
    assert!(got.types.is_empty(), "{got:?}");
    assert!(got.unread.contains_key("x"), "{got:?}");
}

/// A target whose read fails in the shape check's own turn is reported with
/// its cause, and the other targets are still judged.
#[tokio::test]
async fn a_failed_target_read_is_reported_per_target() {
    let store = retired_test_store().await;
    let got = store
        .with_conn(|conn| {
            conn.query("CREATE (:Memory {id: 'probe::target', namespace: 'probe', memory_type: 'fact', metadata: '{}'})")?;
            let resolutions = resolve_declared_targets_with(
                conn,
                "probe",
                Ok(0),
                ["probe::target", "probe::broken"].into_iter(),
                |_, batch| {
                    if batch.contains(&"probe::broken") {
                        anyhow::bail!("injected read failure");
                    }
                    Ok(found_in_probe(&["probe::target"])
                        .into_iter()
                        .filter(|(id, _)| batch.contains(&id.as_str()))
                        .collect())
                },
            );
            Ok(resolved_link_types(conn, resolutions))
        })
        .await
        .unwrap();
    assert_eq!(
        got.types.get("probe::target").map(String::as_str),
        Some("fact")
    );
    let text = &got.unread["probe::broken"];
    assert!(
        text.contains("link target could not be resolved: probe::broken"),
        "{text}"
    );
    assert!(text.contains("injected read failure"), "{text}");
}

/// When the type read stops at a real read failure, every target still gets
/// its own warning: the failing id carries its error, and each id after it
/// gets a short reason naming that id instead of the error again.
#[tokio::test]
async fn a_stopped_type_read_warns_for_every_target() {
    let store = retired_test_store().await;
    let got = store
        .with_conn(|conn| {
            let resolutions = ["probe::a", "probe::b", "probe::c"]
                .into_iter()
                .map(|id| {
                    (
                        id,
                        crate::traits::TargetResolution::Resolved(id.to_string()),
                    )
                })
                .collect();
            let failing = |_: &Connection, batch: &[&str]| -> Result<HashMap<String, LinkedNode>> {
                if batch.contains(&"probe::a") {
                    anyhow::bail!("injected type read failure");
                }
                Ok(HashMap::new())
            };
            Ok(resolved_link_types_with(conn, resolutions, |conn, ids| {
                linked_nodes_with(conn, ids, &failing)
            }))
        })
        .await
        .unwrap();
    assert!(got.types.is_empty(), "{got:?}");
    assert_eq!(got.unread.len(), 3, "{got:?}");
    let failed = &got.unread["probe::a"];
    assert!(
        failed.contains("link target type could not be read: probe::a:"),
        "{failed}"
    );
    assert!(failed.contains("injected type read failure"), "{failed}");
    assert!(!failed.contains("type read stopped at"), "{failed}");
    for skipped in ["probe::b", "probe::c"] {
        let text = &got.unread[skipped];
        assert_eq!(
            text,
            &format!(
                "link target type could not be read: {skipped}: type read stopped at probe::a"
            )
        );
    }
}

/// After a stopped type read, later targets name the declared target that
/// carries the full error, not the stored id it resolved to.
#[tokio::test]
async fn a_stopped_type_read_names_the_declared_target() {
    let store = retired_test_store().await;
    let got = store
        .with_conn(|conn| {
            let resolutions = [("a", "probe::3::a"), ("b", "probe::3::b")]
                .into_iter()
                .map(|(target, stored)| {
                    (
                        target,
                        crate::traits::TargetResolution::Resolved(stored.to_string()),
                    )
                })
                .collect();
            let failing = |_: &Connection, batch: &[&str]| -> Result<HashMap<String, LinkedNode>> {
                if batch.contains(&"probe::3::a") {
                    anyhow::bail!("injected type read failure");
                }
                Ok(HashMap::new())
            };
            Ok(resolved_link_types_with(conn, resolutions, |conn, ids| {
                linked_nodes_with(conn, ids, &failing)
            }))
        })
        .await
        .unwrap();
    assert!(
        got.unread["a"].contains("injected type read failure"),
        "{got:?}"
    );
    assert_eq!(
        got.unread["b"],
        "link target type could not be read: b: type read stopped at a"
    );
}

/// A failed generation read costs only the links that need it: each gets its
/// own warning, a link that needs no generation is still judged, and the
/// other warnings stay, a SHACL warning on an unrelated row included.
#[tokio::test]
async fn a_failed_link_keeps_the_other_shape_warnings() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            for (id, memory_type) in [("x", "fact"), ("probe::kept", "fact")] {
                conn.query(&format!("CREATE (:Memory {{id: '{id}', namespace: 'probe', memory_type: '{memory_type}', metadata: '{{}}'}})"))?;
            }
            conn.query("ALTER TABLE IngestGeneration DROP active_generation")?;
            Ok(())
        })
        .await
        .unwrap();
    let declarer = declaring_row(json!({
        "related_to": ["x"],
        "extracted_from": ["probe::kept"],
    }));
    let mut unrelated = declaring_row(json!({}));
    unrelated.id = "unrelated".to_string();
    unrelated.payload.content = String::new();
    let warnings = store
        .shape_warnings_for("probe", &[declarer, unrelated])
        .await
        .unwrap();
    assert!(
        warnings.iter().any(|w| w["id"] == "declarer"
            && w["field"] == "metadata.related_to"
            && w["why"]
                .as_str()
                .is_some_and(|why| why.starts_with("link target could not be resolved: x: "))),
        "{warnings:?}"
    );
    assert!(
        warnings.iter().any(|w| w["id"] == "declarer"
            && w["field"] == "metadata.extracted_from"
            && w["why"]
                .as_str()
                .is_some_and(|why| why.contains("endpoint role mismatch"))),
        "{warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w["id"] == "unrelated" && w["field"] == "content"),
        "{warnings:?}"
    );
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

/// When ordinary resolution finds nothing (`Missing`), a short id of at least
/// 7 bytes counts as a link if exactly one memory of the namespace that is
/// neither archived nor retired starts with it. Only rows with a string id and
/// string metadata are considered.
#[tokio::test]
async fn a_short_id_is_no_broken_link_when_one_memory_starts_with_it() {
    let store = retired_test_store().await;
    for (id, metadata) in [
        ("abcdefgh-1", json!({})),
        ("twinned-1", json!({})),
        ("twinned-2", json!({})),
        // The only match of its short id, but archived or retired.
        ("archived-1", json!({"archived": true})),
        ("retiredx-1", json!({"retired": true})),
    ] {
        let row = retired_test_payload("fact", "agent", metadata);
        store.upsert("probe", id, vec![0.1; 4], row).await.unwrap();
    }
    let row = retired_test_payload(
        "rule",
        "agent",
        json!({"related_to": ["abcdefgh", "twinned", "abcdef", "archived", "retiredx"]}),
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
    assert_eq!(broken, ["twinned", "abcdef", "archived", "retiredx"]);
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

/// The one short-id rule every caller uses: at least 7 bytes, and exactly one
/// known id starts with it. A short id that is too short is never counted.
#[test]
fn the_short_id_rule_needs_seven_bytes_and_one_match() {
    let known: std::collections::BTreeSet<String> = ["uvwxyz-1", "shared-1", "shared-2"]
        .map(str::to_string)
        .into();
    // Length 6 vs 7: the same unique match counts only from 7 bytes.
    assert!(!short_id_names_one(&known, "uvwxyz"));
    assert!(short_id_names_one(&known, "uvwxyz-"));
    assert!(!short_id_names_one_by("uvwxyz", |_| panic!("not counted")));
    assert!(short_id_names_one_by("uvwxyz-", |_| 1));
    // Ambiguous: two ids start with it.
    assert!(!short_id_names_one(&known, "shared-"));
    assert!(!short_id_names_one_by("shared-", |_| 2));
    // None: no id starts with it.
    assert!(!short_id_names_one(&known, "missing"));
    assert!(!short_id_names_one_by("missing", |_| 0));
}

/// Types are read past one batch: more resolvable rows than one batch holds
/// all get their type.
#[tokio::test]
async fn link_target_types_are_read_past_one_batch() {
    let store = retired_test_store().await;
    let count = TARGET_LOOKUP_BATCH + 100;
    store
        .with_conn(move |conn| {
            for i in 0..count {
                let kind = if i % 2 == 0 { "fact" } else { "rule" };
                conn.query(&format!("CREATE (:Memory {{id: 'm{i:04}', namespace: 'probe', memory_type: '{kind}', content: '', metadata: '{{}}'}})"))?;
            }
            Ok(())
        })
        .await
        .unwrap();
    let wanted: std::collections::BTreeSet<String> =
        (0..count).map(|i| format!("probe::m{i:04}")).collect();
    let types = store
        .link_target_types("probe", wanted)
        .await
        .unwrap()
        .types;
    let expected: HashMap<String, String> = (0..count)
        .map(|i| {
            let kind = if i % 2 == 0 { "fact" } else { "rule" };
            (format!("probe::m{i:04}"), kind.to_string())
        })
        .collect();
    assert_eq!(types, expected);
}
