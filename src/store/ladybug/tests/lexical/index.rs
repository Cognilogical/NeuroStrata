use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use serde_json::json;

#[tokio::test]
async fn lexical_search_ranks_symbols_filters_namespaces_and_rebuilds() {
    let store = retired_test_store().await;

    let mut rule = retired_test_payload(
        "rule",
        "owner",
        json!({"symbol": "searchIndex", "domain": "auth"}),
    );
    rule.content = "the lexical engine ranks documents".to_string();
    rule.location = "src/fts/mod.rs".to_string();
    store
        .upsert("probe", "rule-1", vec![0.0; 4], rule)
        .await
        .unwrap();

    let mut other = retired_test_payload("rule", "owner", json!({"domain": "auth"}));
    other.content = "the lexical engine is documented elsewhere".to_string();
    store
        .upsert("probe", "rule-2", vec![0.0; 4], other)
        .await
        .unwrap();

    let mut foreign = retired_test_payload("rule", "owner", json!({}));
    foreign.content = "searchIndex in another namespace".to_string();
    store
        .upsert("other", "rule-3", vec![0.0; 4], foreign)
        .await
        .unwrap();

    let outcome = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "searchIndex",
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 2,
        })
        .await
        .expect("lexical search");
    assert_eq!(outcome.results.len(), 1);
    assert_eq!(outcome.results[0].id, "rule-1");
    assert!(
        outcome.results[0]
            .evidence
            .as_ref()
            .unwrap()
            .iter()
            .any(|e| e.derivation.iter().any(|d| d == "lexical-inhouse"))
    );

    let rebuilt = store
        .rebuild_lexical_index(Some("probe"))
        .await
        .expect("rebuild the lexical index");
    assert_eq!(rebuilt, 2);
}

#[tokio::test]
async fn lexical_mutations_keep_a_loaded_index_in_step() {
    let store = retired_test_store().await;
    let mut payload = retired_test_payload("rule", "owner", json!({}));
    payload.content = "alpha term".to_string();
    store
        .upsert("probe", "rule-1", vec![0.0; 4], payload.clone())
        .await
        .unwrap();

    // Force the lazy index to load, then mutate through the normal write paths.
    assert_eq!(
        store
            .search_lexical(crate::traits::LexicalSearchRequest {
                namespace: "probe",
                query: "alpha",
                limit: 10,
                include_tasks: false,
                include_archived: false,
                domains: &[],
                principal: "admin",
                fuzzy_max_distance: 2
            })
            .await
            .unwrap()
            .results
            .len(),
        1
    );

    payload.content = "beta term".to_string();
    store
        .upsert("probe", "rule-1", vec![0.0; 4], payload)
        .await
        .unwrap();
    assert!(
        store
            .search_lexical(crate::traits::LexicalSearchRequest {
                namespace: "probe",
                query: "alpha",
                limit: 10,
                include_tasks: false,
                include_archived: false,
                domains: &[],
                principal: "admin",
                fuzzy_max_distance: 2
            })
            .await
            .unwrap()
            .results
            .is_empty()
    );
    assert_eq!(
        store
            .search_lexical(crate::traits::LexicalSearchRequest {
                namespace: "probe",
                query: "beta",
                limit: 10,
                include_tasks: false,
                include_archived: false,
                domains: &[],
                principal: "admin",
                fuzzy_max_distance: 2
            })
            .await
            .unwrap()
            .results
            .len(),
        1
    );

    store.delete("probe", "rule-1").await.unwrap();
    assert!(
        store
            .search_lexical(crate::traits::LexicalSearchRequest {
                namespace: "probe",
                query: "beta",
                limit: 10,
                include_tasks: false,
                include_archived: false,
                domains: &[],
                principal: "admin",
                fuzzy_max_distance: 2
            })
            .await
            .unwrap()
            .results
            .is_empty()
    );
}

/// Two searches can load a namespace at the same time. The later load must
/// leave the rows alone that are there already: replacing them all took
/// most of a minute on a real project. It still brings a newer row.
#[tokio::test]
async fn a_second_load_replaces_only_the_rows_that_changed() {
    let dir = std::env::temp_dir().join(format!("ns-second-load-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");
    let save = |id: &'static str, content: &str| {
        let metadata = json!({"domain": ["b", "a"], "symbol": id, "visible_to": ["owner"]});
        let mut payload = retired_test_payload("fact", "owner", metadata);
        payload.content = content.to_string();
        store.upsert("probe", id, vec![1.0, 0.0, 0.0, 0.0], payload)
    };
    for id in ["first", "second", "third"] {
        save(id, "shared old").await.unwrap();
    }
    // A replaced row goes to the end of its terms' lists.
    let rows_with = |term: &str| {
        let index = store.lexical.read().unwrap();
        let postings = index.namespaces["probe"].postings.get(term);
        postings
            .into_iter()
            .flatten()
            .map(|posting| posting.doc_id.clone())
            .collect::<Vec<_>>()
    };
    store.ensure_lexical_loaded("probe").await.unwrap();
    let loaded = rows_with("shared");
    assert_eq!(loaded.len(), 3);
    // An order that no load gives, so a load that replaces every row shows.
    {
        let mut index = store.lexical.write().unwrap();
        let first = index.namespaces["probe"].docs[&loaded[0]].clone();
        assert!(index.remove("probe", &first.id));
        index.add(first);
    }
    let [second, third, first] = <[String; 3]>::try_from(rows_with("shared")).unwrap();
    assert_eq!(
        [&first, &second, &third],
        [&loaded[0], &loaded[1], &loaded[2]]
    );

    // As if this load had started before the other one was done.
    store.lexical_loaded.write().unwrap().remove("probe");
    store.ensure_lexical_loaded("probe").await.unwrap();
    assert_eq!(rows_with("shared"), [second.as_str(), &third, &first]);

    store.lexical_loaded.write().unwrap().remove("probe");
    let id = ["first", "second", "third"]
        .into_iter()
        .find(|id| third.ends_with(*id))
        .unwrap();
    save(id, "shared new").await.unwrap();
    store.ensure_lexical_loaded("probe").await.unwrap();
    assert_eq!(rows_with("shared"), [second.as_str(), &first, &third]);
    assert_eq!(rows_with("new"), [third.as_str()]);
}

/// Without the generation pointers a load cannot tell superseded rows
/// apart, so it must not index them and count the namespace as loaded.
#[tokio::test]
async fn a_load_that_cannot_read_the_generations_does_not_count() {
    let dir = std::env::temp_dir().join(format!("ns-no-pointers-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");
    store
        .write_with_deadline("dropping the pointers", |conn| {
            conn.query("DROP TABLE IngestGeneration")?;
            Ok(())
        })
        .await
        .unwrap();
    store.ensure_lexical_loaded("probe").await.unwrap_err();
    assert!(!store.lexical_loaded.read().unwrap().contains("probe"));
}

/// A lexical search must fail closed when the active-generation pointers
/// cannot be read: an empty snapshot would otherwise skip generation
/// filtering and admit superseded or staged rows.
#[tokio::test]
async fn lexical_search_fails_closed_when_generations_cannot_be_read() {
    let root = tempfile::tempdir().unwrap();
    let store =
        LadybugStore::for_testing(root.path().join("no-gen.lbug"), 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");
    // Warm the loaded partition first, so the read under test is the
    // search path's own generation snapshot rather than the index load.
    let initial = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "anything",
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 0,
        })
        .await
        .expect("initial search loads the partition");
    assert!(initial.results.is_empty());
    store
        .write_with_deadline("dropping the pointers", |conn| {
            conn.query("DROP TABLE IngestGeneration")?;
            Ok(())
        })
        .await
        .unwrap();
    let result = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "anything",
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 0,
        })
        .await;
    assert!(
        result.is_err(),
        "lexical search must not skip generation filtering on read error"
    );
}
