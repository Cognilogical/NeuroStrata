use super::*;
use crate::store::ladybug::tests::common::{
    retired_test_payload, retired_test_store, seed_foreign_prefixed_row,
};
use crate::store::ladybug::tests::records::audit_test_payload;
use serde_json::json;

/// The lean path must store the same row `upsert` would for an audit
/// record: same fields, same metadata after the write-time stamping.
#[tokio::test]
async fn append_record_stores_the_row_upsert_would() {
    let store = retired_test_store().await;
    store
        .upsert(
            "ns-a",
            "ns-a::guard_event::via-upsert",
            vec![0.0; 4],
            audit_test_payload("t-1"),
        )
        .await
        .expect("upsert the reference row");
    store
        .append_record(
            "ns-a",
            "ns-a::guard_event::via-append",
            vec![0.0; 4],
            audit_test_payload("t-1"),
        )
        .await
        .expect("append the same record");
    let (_, upserted) = store
        .get("ns-a", "ns-a::guard_event::via-upsert")
        .await
        .unwrap()
        .expect("the upserted row exists");
    let (vector, appended) = store
        .get("ns-a", "ns-a::guard_event::via-append")
        .await
        .unwrap()
        .expect("the appended row exists");
    assert_eq!(vector, vec![0.0; 4]);
    assert_eq!(appended.content, upserted.content);
    assert_eq!(appended.user_id, upserted.user_id);
    assert_eq!(appended.memory_type, upserted.memory_type);
    assert_eq!(appended.agent_name, upserted.agent_name);
    assert_eq!(appended.metadata, upserted.metadata);
}

/// `CREATE` is the id check: an existing id, in this namespace or under
/// another namespace's prefix, is refused and the stored row is untouched.
#[tokio::test]
async fn append_record_never_overwrites_or_moves_a_row() {
    let store = retired_test_store().await;
    let mut original = audit_test_payload("t-original");
    original.content = "the original row".to_string();
    store
        .upsert("ns-a", "ns-a::guard_event::taken", vec![0.0; 4], original)
        .await
        .expect("seed the row");
    let err = store
        .append_record(
            "ns-a",
            "ns-a::guard_event::taken",
            vec![0.0; 4],
            audit_test_payload("t-2"),
        )
        .await
        .expect_err("an existing id is refused");
    assert!(
        err.to_string().to_lowercase().contains("primary key"),
        "the engine's CREATE refuses the duplicate: {err}"
    );
    let err = store
        .append_record(
            "ns-b",
            "ns-a::guard_event::taken",
            vec![0.0; 4],
            audit_test_payload("t-3"),
        )
        .await
        .expect_err("another namespace's id is refused");
    // Refused by the id's namespace prefix, before any statement runs.
    assert!(
        !err.to_string().to_lowercase().contains("primary key"),
        "the prefix check refuses it, not CREATE: {err}"
    );
    let (_, kept) = store
        .get("ns-a", "ns-a::guard_event::taken")
        .await
        .unwrap()
        .expect("the row is still in ns-a");
    assert_eq!(kept.content, "the original row");
    assert!(
        store
            .get("ns-b", "ns-a::guard_event::taken")
            .await
            .unwrap()
            .is_none()
    );
}

/// Edges, topology and domain are what `upsert` resolves before writing;
/// the lean path refuses them instead of storing them unresolved.
#[tokio::test]
async fn append_record_refuses_metadata_it_does_not_resolve() {
    let store = retired_test_store().await;
    for key in [
        "related_to",
        "contained_by",
        "governs",
        "extracted_from",
        "depends_on",
        "topology",
        "domain",
        "mentions",
    ] {
        let mut payload = audit_test_payload("t-4");
        payload.metadata[key] = json!(["src/main.rs"]);
        let id = format!("ns-a::guard_event::{key}");
        let err = store
            .append_record("ns-a", &id, vec![0.0; 4], payload)
            .await
            .expect_err("metadata to resolve is refused");
        assert!(err.to_string().contains(key), "unexpected error: {err}");
        assert!(
            store.get("ns-a", &id).await.unwrap().is_none(),
            "nothing is written"
        );
    }
    let mut action = audit_test_payload("t-9");
    action.memory_type = "action_type".to_string();
    let err = store
        .append_record("ns-a", "ns-a::action", vec![0.0; 4], action)
        .await
        .expect_err("an action type refreshes the ontology; it goes through upsert");
    assert!(
        err.to_string().contains("ontology"),
        "unexpected error: {err}"
    );
    let registry = crate::registry::registry_row_id("ns-a");
    let err = store
        .put_record("ns-a", &registry, vec![0.0; 4], audit_test_payload("t-10"))
        .await
        .expect_err("the registry row refreshes the ontology; it goes through upsert");
    assert!(
        err.to_string().contains("ontology"),
        "unexpected error: {err}"
    );
}

/// `put_record` keeps one row per id: the first write creates it, the
/// next updates it in place, and the row reads back as `upsert` writes it.
#[tokio::test]
async fn put_record_creates_then_updates_one_row_like_upsert() {
    let store = retired_test_store().await;
    let mut first = audit_test_payload("t-5");
    first.content = "first flip".to_string();
    store
        .put_record("ns-a", "ns-a::flag", vec![0.0; 4], first)
        .await
        .expect("the first put creates the row");
    let mut second = audit_test_payload("t-6");
    second.content = "second flip".to_string();
    store
        .put_record("ns-a", "ns-a::flag", vec![0.0; 4], second.clone())
        .await
        .expect("the second put updates it");
    store
        .upsert("ns-a", "ns-a::flag-via-upsert", vec![0.0; 4], second)
        .await
        .expect("upsert the reference row");

    let (_, put) = store
        .get("ns-a", "ns-a::flag")
        .await
        .unwrap()
        .expect("the row exists");
    let (_, upserted) = store
        .get("ns-a", "ns-a::flag-via-upsert")
        .await
        .unwrap()
        .expect("the reference row exists");
    assert_eq!(put.content, "second flip", "updated in place");
    assert_eq!(put.user_id, upserted.user_id);
    assert_eq!(put.memory_type, upserted.memory_type);
    assert_eq!(put.agent_name, upserted.agent_name);
    assert_eq!(put.metadata, upserted.metadata);
    let rows = store
        .list("ns-a", None, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.id == "ns-a::flag")
        .count();
    assert_eq!(rows, 1, "two puts leave one row");
}

/// #632 J-P3-4/J-P3-15: the machine-record paths agree with `upsert` on
/// the empty vector -- `vec![]` means metadata-only (not a zero-length
/// embedding), and a metadata-only replace of a vector-bearing row
/// preserves the stored embedding instead of erasing it.
#[tokio::test]
async fn machine_record_writes_preserve_a_stored_embedding_on_metadata_only_updates() {
    let store = retired_test_store().await;
    let real = vec![0.25, 0.5, 0.75, 1.0];
    store
        .upsert(
            "ns-a",
            "ns-a::flag",
            real.clone(),
            audit_test_payload("t-real"),
        )
        .await
        .expect("seed a real vector");

    let mut update = audit_test_payload("t-real");
    update.content = "metadata only".to_string();
    store
        .put_record("ns-a", "ns-a::flag", vec![], update)
        .await
        .expect("an empty vector is metadata-only, not a width error");
    let (vector, row) = store
        .get("ns-a", "ns-a::flag")
        .await
        .unwrap()
        .expect("the row exists");
    assert_eq!(vector, real, "the stored embedding survives the replace");
    assert_eq!(row.content, "metadata only", "the metadata did update");

    store
        .append_record(
            "ns-a",
            "ns-a::guard_event::empty",
            vec![],
            audit_test_payload("t-empty"),
        )
        .await
        .expect("a new metadata-only row is accepted");
    let (vector, _) = store
        .get("ns-a", "ns-a::guard_event::empty")
        .await
        .unwrap()
        .expect("the appended row exists");
    assert_eq!(
        vector,
        vec![0.0; 4],
        "an empty vector is normalised to the store's width"
    );
}

/// An update in place removes the row's mention-detector links (it gets
/// no new ones) and keeps every other link.
#[tokio::test]
async fn put_record_drops_old_mention_links_and_keeps_the_rest() {
    let store = retired_test_store().await;
    store
        .put_record(
            "ns-a",
            "ns-a::flag",
            vec![0.0; 4],
            audit_test_payload("t-11"),
        )
        .await
        .expect("create the row");
    store
        .upsert(
            "ns-a",
            "ns-a::target",
            vec![0.0; 4],
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .expect("seed a link target");
    store
            .with_conn(|conn| {
                for extractor in ["mention-detector", "upsert"] {
                    conn.query(&format!(
                        "MATCH (a:Memory {{id: 'ns-a::flag'}}), (b:Memory {{id: 'ns-a::target'}}) CREATE (a)-[:RELATES_TO {{source: 'ns-a', extractor: '{extractor}'}}]->(b)"
                    ))?;
                }
                Ok(())
            })
            .await
            .expect("seed one mention link and one declared link");

    store
        .put_record(
            "ns-a",
            "ns-a::flag",
            vec![0.0; 4],
            audit_test_payload("t-12"),
        )
        .await
        .expect("update in place");

    let extractors: Vec<String> = store
        .with_conn(|conn| {
            let rows = conn.query(
                "MATCH (a:Memory {id: 'ns-a::flag'})-[r:RELATES_TO]->(b:Memory) RETURN r.extractor",
            )?;
            let mut out = Vec::new();
            for row in rows {
                let row = row.row_result()?;
                out.push(format!("{}", row[0]));
            }
            Ok(out)
        })
        .await
        .expect("read the links");
    assert_eq!(extractors, vec!["upsert".to_string()]);
}

/// A row with this id that another namespace owns is refused inside the
/// write turn, and left untouched.
#[tokio::test]
async fn put_record_never_moves_another_namespaces_row() {
    let store = retired_test_store().await;
    let mut seeded = audit_test_payload("t-7");
    seeded.content = "owned by ns-a".to_string();
    seed_foreign_prefixed_row(&store, "ns-a", "ns-b::flag", &seeded).await;
    let err = store
        .put_record(
            "ns-b",
            "ns-b::flag",
            vec![0.0; 4],
            audit_test_payload("t-8"),
        )
        .await
        .expect_err("another namespace's row is refused");
    assert!(
        err.to_string().contains("cross-namespace"),
        "unexpected error: {err}"
    );
    let (_, kept) = store
        .get("ns-a", "ns-b::flag")
        .await
        .unwrap()
        .expect("the row is still in ns-a");
    assert_eq!(kept.content, "owned by ns-a");
}

/// #632 J-P3-15: `write_machine_record` treats `vec![]` exactly as
/// `upsert` does -- metadata-only, normalised to the store's zero vector --
/// rather than rejecting an input the other write path accepts.
#[tokio::test]
async fn write_machine_record_treats_empty_vector_as_metadata_only() {
    let store = retired_test_store().await;
    let payload = retired_test_payload("fact", "agent", json!({}));
    store
        .write_machine_record("probe", "mem-1", vec![], payload, false)
        .await
        .expect("an empty vector is metadata-only, not an error");
    let (vector, fetched) = store.get("probe", "mem-1").await.unwrap().unwrap();
    assert_eq!(fetched.content, "a fact row");
    assert_eq!(vector, vec![0.0; 4], "normalised to the store's width");
    // An empty vector must not flip the sidecar to data-bearing.
    match store.cached_store_state() {
        CachedStoreState::Recorded(recorded) => assert!(
            !recorded.has_data,
            "an empty vector must leave the sidecar metadata-only"
        ),
        // A fresh test store has no sidecar yet: nothing has recorded data.
        CachedStoreState::FreshUnrecorded => {}
        _ => panic!("unexpected store state after a metadata-only write"),
    }
}

/// #587: an all-zero vector of the correct length is treated as
/// metadata-only so the store does not prematurely mark itself data-bearing.
#[tokio::test]
async fn write_machine_record_all_zero_vector_is_metadata_only() {
    let store = retired_test_store().await;
    let payload = retired_test_payload("fact", "agent", json!({}));
    store
        .write_machine_record("probe", "mem-1", vec![0.0; 4], payload, false)
        .await
        .expect("all-zero vector is accepted");
    let (_, fetched) = store.get("probe", "mem-1").await.unwrap().unwrap();
    assert_eq!(fetched.content, "a fact row");
    // An all-zero vector must not flip the sidecar to data-bearing.
    match store.cached_store_state() {
        CachedStoreState::Recorded(recorded) => assert!(
            !recorded.has_data,
            "an all-zero vector must leave the sidecar metadata-only"
        ),
        // A fresh test store has no sidecar yet: nothing has recorded data.
        CachedStoreState::FreshUnrecorded => {}
        _ => panic!("unexpected store state after a metadata-only write"),
    }
}
