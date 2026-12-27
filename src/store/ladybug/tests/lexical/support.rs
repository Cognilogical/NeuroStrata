use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use serde_json::json;

pub(in crate::store::ladybug::tests) fn tantivy_exclusion_payload(
    content: &str,
    metadata: Value,
) -> MemoryPayload {
    MemoryPayload {
        content: content.to_string(),
        user_id: "tester".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    }
}

pub(in crate::store::ladybug::tests) async fn corrupted_index_search_ids(
    class: &str,
) -> Vec<String> {
    let store = retired_test_store().await;
    let (id, mut payload) = match class {
        "visible_to" => (
            "corrupt-visible-to",
            retired_test_payload("fact", "owner", json!({"visible_to": ["alice"]})),
        ),
        "registry" => (
            "corrupt-registry",
            retired_test_payload(
                "fact",
                "owner",
                crate::registry::registry_metadata(&["auth".to_string()]),
            ),
        ),
        "archived" => (
            "corrupt-archived",
            retired_test_payload("fact", "owner", json!({"archived": true})),
        ),
        "archived-int" => (
            "corrupt-archived-int",
            retired_test_payload("fact", "owner", json!({"archived": 1})),
        ),
        "valid_to" => (
            "corrupt-valid-to",
            retired_test_payload("fact", "owner", json!({"valid_to": 1})),
        ),
        "conflicting" => (
            "corrupt-conflicting",
            retired_test_payload("fact", "owner", json!({"mesh": {"conflict": true}})),
        ),
        "structural" => (
            "corrupt-structural",
            retired_test_payload("directory", "owner", json!({})),
        ),
        other => panic!("unknown corruption class {other}"),
    };
    payload.content = "corrupttoken corrupted row".to_string();
    store
        .upsert("probe", id, vec![0.0; 4], payload.clone())
        .await
        .unwrap();
    // Force the namespace into the loaded set, then seed/replace the
    // index doc directly (registry/conflicting/structural rows never
    // enter via add/upsert, so the doctored doc is upserted here).
    store.ensure_lexical_loaded("probe").await.unwrap();
    let mut doctored = LadybugStore::lexical_doc("probe", id, &payload);
    match class {
        "visible_to" => doctored.visible_to = Vec::new(),
        "registry" => doctored.registry = false,
        "archived" | "archived-int" => doctored.archived = false,
        "valid_to" => {
            doctored.valid_to = Some(chrono::Utc::now().timestamp() + 3600);
        }
        "conflicting" => doctored.conflicting = false,
        "structural" => doctored.structural = false,
        _ => unreachable!(),
    }
    store
        .lexical
        .write()
        .expect("lexical index lock")
        .upsert(doctored);
    // Pin the precondition: the doctored index doc must actually be
    // matched by the raw lexical query. Without this assertion the
    // backstop tests would pass vacuously if the query never reached
    // the corrupted row at all.
    let raw_options = crate::fts::SearchOptions {
        principal: "admin".to_string(),
        include_tasks: true,
        include_archived: true,
        limit: 10,
        ..crate::fts::SearchOptions::default()
    };
    let raw_ids = store
        .lexical
        .read()
        .expect("lexical index lock")
        .search("probe", "corrupttoken", &raw_options)
        .hits
        .into_iter()
        .map(|hit| hit.id)
        .collect::<Vec<_>>();
    assert!(
            raw_ids.iter().any(|raw_id| raw_id == id),
            "doctored index doc for class {class} must be matched by the raw query before the backstop can be tested, got: {raw_ids:?}"
        );
    let outcome = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "corrupttoken",
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "bob",
            fuzzy_max_distance: 2,
        })
        .await
        .expect("lexical search as bob");
    outcome.results.iter().map(|r| r.id.clone()).collect()
}
