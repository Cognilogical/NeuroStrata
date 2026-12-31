use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use serde_json::json;

/// The snapshot's two narrow reads return exactly what a full listing
/// filtered in memory returns, in the same order: the exclusion drops only
/// the named types, keeps a row of those types that mentions one of the
/// keys, and the unqualified-ingested read keeps only ingested rows whose
/// id does not name the namespace.
#[tokio::test]
async fn list_excluding_types_and_list_unqualified_ingested_match_a_full_listing() {
    let store = retired_test_store().await;
    for (id, memory_type, user_id, metadata) in [
        ("a-rule", "rule", "agent", json!({})),
        ("probe::src/a.rs", "file", "auto-ingestor", json!({})),
        (
            "probe::src/b.rs",
            "file",
            "auto-ingestor",
            json!({ "pinned": true }),
        ),
        ("probe::src/a.rs::f", "code_ast", "auto-ingestor", json!({})),
        (
            "probe::src/a.rs::g",
            "code_ast",
            "auto-ingestor",
            json!({ "access_count": 2 }),
        ),
        ("legacy.rs", "file", "auto-ingestor", json!({})),
        ("legacy-dir", "directory", "auto-ingestor", json!({})),
        ("a-guard-event", "guard_event", "agent", json!({})),
        ("b-fact", "fact", "agent", json!({ "access_count": 1 })),
    ] {
        store
            .upsert(
                "probe",
                id,
                vec![0.1; 4],
                retired_test_payload(memory_type, user_id, metadata),
            )
            .await
            .unwrap();
    }
    let ids =
        |rows: &[SearchResult]| -> Vec<String> { rows.iter().map(|r| r.id.clone()).collect() };
    let all = store.list("probe", None, None).await.unwrap();

    let exclude = ["code_ast", "file", "guard_event"];
    let keys = ["pinned", "access_count"];
    let narrowed = store
        .list_excluding_types("probe", &exclude, &keys)
        .await
        .unwrap();
    let expected: Vec<SearchResult> = all
        .iter()
        .filter(|r| {
            !exclude.contains(&r.payload.memory_type.as_str())
                || keys
                    .iter()
                    .any(|k| r.payload.metadata.to_string().contains(k))
        })
        .cloned()
        .collect();
    assert_eq!(
        ids(&narrowed),
        ids(&expected),
        "same rows in the same order"
    );
    let mut sorted = ids(&narrowed);
    sorted.sort();
    assert_eq!(
        sorted,
        vec![
            "a-rule".to_string(),
            "b-fact".to_string(),
            "legacy-dir".to_string(),
            "probe::src/a.rs::g".to_string(),
            "probe::src/b.rs".to_string(),
        ]
    );
    assert_eq!(
        ids(&store.list_excluding_types("probe", &[], &[]).await.unwrap()),
        ids(&all),
        "excluding nothing is the same as list"
    );
    assert_eq!(
        ids(&store
            .list_excluding_types("probe", &["it's"], &["o'k"])
            .await
            .unwrap()),
        ids(&all),
        "a quote in a type name or key is escaped, not an error"
    );

    let stale = store.list_unqualified_ingested("probe").await.unwrap();
    let mut stale_ids = ids(&stale);
    stale_ids.sort();
    assert_eq!(
        stale_ids,
        vec!["legacy-dir".to_string(), "legacy.rs".to_string()]
    );
}

/// A filtered list never returns a row the unfiltered list shadows. Two
/// worktrees (sources) keep one active generation each in one namespace
/// and share a bare id; only the older generation's row was read (it has
/// an access count, or a pin). The whole list keeps the newer row, which
/// carries neither key, so the narrow read and `list_pinned` must return
/// neither row. Covers both the pointer case and a store with no
/// generation pointers, where every scoped row is reachable.
#[tokio::test]
async fn a_filtered_list_drops_a_row_whose_newer_generation_twin_it_filtered_out() {
    for with_pointers in [true, false] {
        let store = retired_test_store().await;
        let old_id = crate::parser::ingest::generation_scoped_id("probe", 1, "src/x.rs::f");
        let new_id = crate::parser::ingest::generation_scoped_id("probe", 2, "src/x.rs::f");
        let lone_id = crate::parser::ingest::generation_scoped_id("probe", 1, "src/y.rs::g");
        for (id, metadata) in [
            (
                &old_id,
                json!({ "source_key": "source-a", "access_count": 3, "pinned": true }),
            ),
            (&new_id, json!({ "source_key": "source-b" })),
            (
                &lone_id,
                json!({ "source_key": "source-a", "access_count": 1, "pinned": true }),
            ),
        ] {
            store
                .upsert(
                    "probe",
                    id,
                    vec![0.1; 4],
                    retired_test_payload("code_ast", "auto-ingestor", metadata),
                )
                .await
                .unwrap();
        }
        if with_pointers {
            store
                .publish_generation("probe", "source-a", 1)
                .await
                .unwrap();
            store
                .publish_generation("probe", "source-b", 2)
                .await
                .unwrap();
        }
        let ids = |rows: Vec<SearchResult>| -> Vec<String> {
            let mut ids: Vec<String> = rows.into_iter().map(|r| r.id).collect();
            ids.sort();
            ids
        };
        let all = ids(store.list("probe", None, None).await.unwrap());
        assert!(all.contains(&new_id) && !all.contains(&old_id), "{all:?}");
        assert_eq!(
            ids(store
                .list_excluding_types("probe", &["code_ast"], &["access_count"])
                .await
                .unwrap()),
            vec![lone_id.clone()],
            "with_pointers={with_pointers}"
        );
        assert_eq!(
            ids(store.list_pinned("probe").await.unwrap()),
            vec![lone_id.clone()],
            "with_pointers={with_pointers}"
        );
    }
}

/// `list_pinned` narrows in the engine with `metadata CONTAINS 'pinned'`
/// and its caller keeps a row only when `metadata.pinned` is the boolean
/// `true`. The narrowing is safe only if it never drops a row the caller
/// would keep, so this seeds rows where `pinned` is true, false, and absent,
/// and checks that the caller sees the same pinned rows it would from a
/// full listing.
#[tokio::test]
async fn list_pinned_keeps_every_pinned_row_and_drops_rows_that_never_mention_pinned() {
    use std::collections::BTreeSet;
    let store = retired_test_store().await;
    for (id, memory_type, meta) in [
        ("pinned-true", "rule", json!({ "pinned": true })),
        (
            "pinned-true-fact",
            "fact",
            json!({ "source": "x", "pinned": true }),
        ),
        ("pinned-false", "rule", json!({ "pinned": false })),
        ("no-key", "rule", json!({})),
        ("other-key", "rule", json!({ "note": "nothing here" })),
    ] {
        store
            .upsert(
                "probe",
                id,
                vec![0.1; 4],
                retired_test_payload(memory_type, "agent", meta),
            )
            .await
            .unwrap();
    }

    let pinned_ids = |rows: &[SearchResult]| -> BTreeSet<String> {
        rows.iter()
            .filter(|r| crate::task::is_pinned_memory(&r.payload.metadata))
            .map(|r| r.id.clone())
            .collect()
    };
    let all = store.list("probe", None, None).await.unwrap();
    let narrowed = store.list_pinned("probe").await.unwrap();
    assert_eq!(
        pinned_ids(&narrowed),
        pinned_ids(&all),
        "the caller sees the same pinned rows as from a full listing"
    );
    assert_eq!(
        pinned_ids(&all),
        BTreeSet::from(["pinned-true".to_string(), "pinned-true-fact".to_string()])
    );

    let narrowed_ids: BTreeSet<String> = narrowed.iter().map(|r| r.id.clone()).collect();
    assert!(
        narrowed_ids.contains("pinned-false"),
        "a superset: a pinned:false row mentions the word"
    );
    assert!(
        !narrowed_ids.contains("no-key"),
        "a row with no metadata keys is dropped"
    );
    assert!(
        !narrowed_ids.contains("other-key"),
        "a row that never mentions pinned is dropped"
    );

    // list_rows with its other filters: type, and a needle that matches nothing.
    let rules_only = store
        .list_rows("probe", None, Some("rule"), Some("pinned"))
        .await
        .unwrap();
    assert!(
        rules_only.iter().all(|r| r.payload.memory_type == "rule"),
        "the type filter still applies"
    );
    assert!(rules_only.iter().any(|r| r.id == "pinned-true"));
    assert!(!rules_only.iter().any(|r| r.id == "pinned-true-fact"));
    assert!(
        store
            .list_rows("probe", None, None, Some("no-such-word-in-any-row"))
            .await
            .unwrap()
            .is_empty(),
        "a needle that no row contains returns nothing"
    );
    assert_eq!(
        store
            .list_rows("probe", None, None, None)
            .await
            .unwrap()
            .len(),
        all.len(),
        "no needle is the same as list"
    );
}

/// One read of several `(namespace, memory_type)` pairs returns, for each
/// pair, the rows `list(namespace, None, Some(memory_type))` returns, in one
/// read turn. Generation-scoped rows exercise the dedup and shadow check
/// across types: a newer twin of another requested type, a newer twin of a
/// type not requested, twins of equal generation, and the same bare id in
/// both namespaces. A repeated pair gets the rows again; a type no row has
/// gives an empty listing. Row order within a scan is not stable, so rows
/// are compared as sets.
#[tokio::test]
async fn list_typed_pairs_matches_one_listing_per_pair() {
    let store = retired_test_store().await;
    for (namespace, id, memory_type, metadata) in [
        (
            "probe",
            "t-1",
            "task",
            json!({ "task": { "status": "open" } }),
        ),
        ("probe", "r-2", "rule", json!({})),
        (
            "probe",
            "g-3",
            "guard_rule",
            json!({ "trigger_pattern": "x" }),
        ),
        ("probe", "f-4", "fact", json!({})),
        ("probe", "r-5", "rule", json!({ "archived": true })),
        (
            "probe",
            "t-6",
            "task",
            json!({ "task": { "status": "in_progress" } }),
        ),
        ("probe", "probe::1::x", "rule", json!({})),
        ("probe", "probe::2::x", "guard_rule", json!({})),
        ("probe", "probe::1::y", "rule", json!({})),
        ("probe", "probe::2::y", "fact", json!({})),
        ("probe", "probe::1::z", "rule", json!({})),
        ("probe", "probe::1::w", "rule", json!({})),
        ("probe", "probe::2::w", "rule", json!({})),
        ("probe", "probe::01::z", "guard_rule", json!({})),
        ("global", "r-7", "rule", json!({})),
        ("global", "g-8", "guard_rule", json!({})),
        ("global", "f-9", "fact", json!({})),
        ("global", "global::3::x", "rule", json!({})),
        ("global", "global::1::x", "guard_rule", json!({})),
    ] {
        store
            .upsert(
                namespace,
                id,
                vec![0.1; 4],
                retired_test_payload(memory_type, "agent", metadata),
            )
            .await
            .unwrap();
    }
    let ids = |rows: &[SearchResult]| -> Vec<String> {
        let mut ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
        ids.sort();
        ids
    };
    let pairs = [
        ("probe", "task"),
        ("probe", "rule"),
        ("probe", "guard_rule"),
        ("global", "rule"),
        ("global", "guard_rule"),
        ("probe", "rule"),
        ("probe", "it's"),
    ];

    let before = store.read_attempts_for_tests();
    let listed = store.list_typed_pairs(&pairs).await.unwrap();
    assert_eq!(store.read_attempts_for_tests() - before, 1, "one read turn");

    assert_eq!(listed.len(), pairs.len());
    let mut scoped_seen = 0;
    for (listing, (namespace, memory_type)) in listed.iter().zip(pairs) {
        assert_eq!(
            (listing.namespace.as_str(), listing.memory_type.as_str()),
            (namespace, memory_type)
        );
        let one = store
            .list(namespace, None, Some(memory_type))
            .await
            .unwrap();
        assert_eq!(
            ids(&listing.rows),
            ids(&one),
            "{namespace}/{memory_type}: the same rows"
        );
        scoped_seen += listing.rows.iter().filter(|r| r.id.contains("::")).count();
    }
    assert!(scoped_seen > 0, "the scoped rows took part");
    assert_eq!(ids(&listed[0].rows), ["t-1", "t-6"]);
    let probe_rules = ids(&listed[1].rows);
    assert!(
        probe_rules.contains(&"probe::2::w".to_string())
            && !probe_rules.contains(&"probe::1::w".to_string()),
        "the newer twin of the same type replaces the older: {probe_rules:?}"
    );
    assert_eq!(ids(&listed[1].rows), ids(&listed[5].rows), "a repeat");
    assert!(listed[6].rows.is_empty());
    assert!(store.list_typed_pairs(&[]).await.unwrap().is_empty());
}

/// Each namespace's rows are judged by that namespace's own active
/// generations: `probe` publishes generation 2 and `global` generation 1, so
/// one read lists `probe`'s generation 2 rows and `global`'s generation 1
/// rows, exactly as `list` does in each namespace.
#[tokio::test]
async fn list_typed_pairs_judges_each_namespace_by_its_own_generations() {
    let store = retired_test_store().await;
    let seed = |namespace: &'static str, generation: u64, path: &'static str| {
        let store = &store;
        async move {
            let mut row = retired_test_payload("file", "auto-ingestor", json!({}));
            row.location = path.to_string();
            store
                .upsert(
                    namespace,
                    &format!("{namespace}::{generation}::{path}"),
                    vec![0.0; 4],
                    row,
                )
                .await
                .unwrap();
        }
    };
    seed("probe", 1, "src/a.rs").await;
    store
        .publish_generation("probe", "source-a", 1)
        .await
        .unwrap();
    seed("probe", 2, "src/a.rs").await;
    seed("probe", 2, "src/b.rs").await;
    store
        .publish_generation("probe", "source-a", 2)
        .await
        .unwrap();
    seed("global", 1, "src/g.rs").await;
    store
        .publish_generation("global", "source-a", 1)
        .await
        .unwrap();
    seed("global", 2, "src/g.rs").await;

    let ids = |rows: &[SearchResult]| -> Vec<String> {
        let mut ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
        ids.sort();
        ids
    };
    let pairs = [("probe", "file"), ("global", "file")];
    let listed = store.list_typed_pairs(&pairs).await.unwrap();
    for (listing, (namespace, memory_type)) in listed.iter().zip(pairs) {
        let one = store
            .list(namespace, None, Some(memory_type))
            .await
            .unwrap();
        assert_eq!(ids(&listing.rows), ids(&one), "{namespace}");
    }
    assert_eq!(
        ids(&listed[0].rows),
        ["probe::2::src/a.rs", "probe::2::src/b.rs"]
    );
    assert_eq!(ids(&listed[1].rows), ["global::1::src/g.rs"]);
}
