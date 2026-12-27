use super::*;
use crate::store::ladybug::tests::common::retired_test_payload;
use serde_json::json;

async fn fresh_store() -> (tempfile::TempDir, LadybugStore) {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = LadybugStore::for_testing(dir.path().join("db"), 4).expect("open temp database");
    (dir, store)
}

fn search_row(memory_type: &str, content: &str, metadata: Value) -> MemoryPayload {
    let mut payload = retired_test_payload(memory_type, "owner", metadata);
    payload.content = content.to_string();
    payload
}

async fn searchable_store() -> (tempfile::TempDir, LadybugStore) {
    let (dir, store) = fresh_store().await;
    store.init("probe").await.unwrap();
    let row = search_row("fact", "elsewhere", json!({}));
    store
        .upsert("elsewhere", "marker", vec![1.0, 0.0, 0.0, 0.0], row)
        .await
        .unwrap();
    (dir, store)
}

/// A legacy row asked for under both its bare and its qualified id comes
/// back under each, so a caller checking either spelling finds it; a
/// failed alias lookup fails the read instead of leaving the row out.
#[tokio::test]
async fn get_many_answers_every_spelling_and_fails_on_a_failed_alias_lookup() {
    let (_dir, store) = searchable_store().await;
    store
        .write_with_deadline("seeding", |conn| {
            conn.query("CREATE (:Memory {id: 'src/a.rs', namespace: 'probe', content: 'legacy', user_id: 'owner', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{\"visible_to\": [\"alice\"]}'})")?;
            conn.query("CREATE (:LegacyIdAlias {canonical_id: 'probe::src/a.rs', id: 'src/a.rs', namespace: 'probe'})")?;
            Ok(())
        })
        .await
        .unwrap();
    store.invalidate_legacy_aliases();
    let ids = ["src/a.rs", "probe::src/a.rs"].map(String::from);
    let mut found: Vec<String> = store
        .get_many(&["probe"], &ids)
        .await
        .unwrap()
        .into_iter()
        .map(|(id, row)| {
            assert_eq!(row.content, "legacy");
            assert!(crate::rebac::is_restricted(&row.metadata));
            id
        })
        .collect();
    found.sort();
    assert_eq!(found, ["probe::src/a.rs", "src/a.rs"]);

    store.invalidate_legacy_aliases();
    store
        .legacy_alias_load_failures
        .store(1, std::sync::atomic::Ordering::Relaxed);
    store
        .get_many(&["probe"], &["probe::src/a.rs".to_string()])
        .await
        .unwrap_err();
}

/// Metadata that does not read as an object (cut off, or valid JSON that is
/// not an object) reads as restricted. The repair must leave it alone, not
/// rebuild it from `{}` and so drop the access list it held.
#[test]
fn repair_hygiene_leaves_unreadable_metadata_alone() {
    for meta_str in [r#"{"visible_to":["alice"],"source":"#, "[1,2]", "\"text\""] {
        let row = HygieneRow {
            id: "r1".to_string(),
            mtype: "rule".to_string(),
            loc: "src/x.rs".to_string(),
            content: "kept".to_string(),
            content_empty: true,
            meta_str: meta_str.to_string(),
        };
        let mut writes = Vec::new();
        plan_hygiene_row(&row, "probe", &PrefetchedView::default(), &mut writes);
        assert!(
            writes.is_empty(),
            "{meta_str}: planned a write over unreadable metadata"
        );
    }
}

/// Empty, blank and JSON `null` metadata read as public empty metadata, so
/// the repair still fills a rule's missing source there.
#[test]
fn repair_hygiene_still_repairs_empty_and_null_metadata() {
    for meta_str in ["", "  ", "null"] {
        let row = HygieneRow {
            id: "r1".to_string(),
            mtype: "rule".to_string(),
            loc: "src/x.rs".to_string(),
            content: "kept".to_string(),
            content_empty: false,
            meta_str: meta_str.to_string(),
        };
        let mut writes = Vec::new();
        plan_hygiene_row(&row, "probe", &PrefetchedView::default(), &mut writes);
        let Some(HygieneWrite::Row { meta_q, .. }) = writes.pop() else {
            panic!("{meta_str:?}: expected a row write");
        };
        assert!(meta_q.contains("src/x.rs"), "{meta_str:?}: {meta_q}");
    }
}
