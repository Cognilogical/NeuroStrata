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
                let together =
                    resolve_declared_targets(conn, namespace, targets.iter().map(String::as_str));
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

/// A failed lookup must not report good links as broken: only the links whose
/// targets sit in a batch that could not be read are `unresolvable`.
#[tokio::test]
async fn a_failed_target_lookup_marks_only_its_own_links() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            for (id, metadata) in [("target", "{}"), ("source", r#"{"related_to": ["target"]}"#)] {
                conn.query(&format!("CREATE (:Memory {{id: '{id}', namespace: 'probe', memory_type: 'fact', metadata: '{metadata}'}})"))?;
            }
            Ok(())
        })
        .await
        .unwrap();
    assert!(store.dangling_edges("probe").await.unwrap().is_empty());

    // Only the lookup of the targets reads this column.
    store
        .with_conn(|conn| {
            conn.query("ALTER TABLE Memory DROP memory_type")?;
            Ok(())
        })
        .await
        .unwrap();
    let reply = store.dangling_edges("probe").await.unwrap();
    let reasons: Vec<&str> = reply.iter().filter_map(|e| e["reason"].as_str()).collect();
    assert_eq!(reasons, ["unresolvable"], "{reply:?}");

    // Past one batch, only the targets of the batch that failed are. A
    // qualified target of another project is looked up as written.
    store
        .with_conn(|conn| {
            let mut targets: Vec<String> = (0..TARGET_LOOKUP_BATCH)
                .map(|i| format!("other::a{i:04}"))
                .collect();
            targets.push("other::zzz-lost".to_string());
            let resolutions = resolve_declared_targets_with(
                conn,
                "probe",
                targets.iter().map(String::as_str),
                // The table is broken by now: answer the other batches here.
                |_, batch| {
                    if batch.iter().any(|id| id.as_str() == "other::zzz-lost") {
                        anyhow::bail!("this batch failed");
                    }
                    Ok(HashMap::new())
                },
            );
            for target in &targets {
                let failed = matches!(
                    resolutions[target.as_str()],
                    crate::traits::TargetResolution::Failed(_)
                );
                assert_eq!(failed, target == "other::zzz-lost", "{target}");
            }

            // A qualified target found as written resolves even when the batch
            // with its bare path failed, as its own lookup stopped at the
            // exact id. One not found there still fails on that batch.
            let mut targets: Vec<String> = (0..TARGET_LOOKUP_BATCH)
                .map(|i| format!("pm{i:04}"))
                .collect();
            targets.extend(["probe::plain.rs", "probe::x/plain.rs"].map(str::to_string));
            let resolutions = resolve_declared_targets_with(
                conn,
                "probe",
                targets.iter().map(String::as_str),
                |_, batch| {
                    let has = |wanted: &str| batch.iter().any(|id| id.as_str() == wanted);
                    assert!(!(has("plain.rs") && has("probe::plain.rs")), "one batch");
                    if has("plain.rs") {
                        anyhow::bail!("this batch failed");
                    }
                    let mut found = HashMap::new();
                    if has("probe::plain.rs") {
                        found.insert(
                            "probe::plain.rs".to_string(),
                            LinkedNode {
                                namespace: Some("probe".to_string()),
                                memory_type: "file".to_string(),
                            },
                        );
                    }
                    Ok(found)
                },
            );
            assert!(matches!(
                &resolutions["probe::plain.rs"],
                crate::traits::TargetResolution::Resolved(id) if id == "probe::plain.rs"
            ));
            assert!(matches!(
                resolutions["probe::x/plain.rs"],
                crate::traits::TargetResolution::Failed(_)
            ));
            Ok(())
        })
        .await
        .unwrap();
}

/// Reading the types together finds what `get` finds one by one, a row
/// known by an older id included, and nothing else. A row with no namespace
/// is not found under the empty one.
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

/// A short id of at least 7 bytes counts as a link when exactly one active
/// memory of the namespace starts with it.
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
