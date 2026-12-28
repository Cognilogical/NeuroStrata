//! Tests of session reports that meet a task replaced after the session listing.

use super::*;

/// A task replaced after the session listing is closed: an end or a
/// handover that reads it under the lock leaves it as it is, since its
/// claim lives on in the replacement. The end goes on to the replacement
/// in the same pass; the handover is not acknowledged, so its replay
/// finds the replacement.
#[tokio::test]
async fn session_writes_skip_a_task_replaced_after_the_listing() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    seed(&f.store, "t-2", ("ses-b", None), &f.root(), NOW).await;
    send(&f, "admin", event("end", "ses-b", &f.root()), NOW + 1).await;
    let flaky = Arc::new(FlakyStore::over(f.store.clone()));
    let store: Arc<dyn VectorStore> = flaky.clone();
    let listing = f.store.list(NS, None, Some("task")).await.unwrap();
    // t-1's replacement carries the claim, as a supersede leaves it.
    let (vector, row) = f.store.get(NS, "t-1").await.unwrap().unwrap();
    f.store.upsert(NS, "t-1-new", vector, row).await.unwrap();
    for id in ["t-1", "t-2"] {
        let (vector, mut row) = f.store.get(NS, id).await.unwrap().unwrap();
        row.metadata["valid_to"] = json!(NOW - 10);
        row.metadata["superseded_by"] = json!(format!("{id}-new"));
        f.store.upsert(NS, id, vector, row).await.unwrap();
    }
    *flaky.stale_list.lock().unwrap() = Some(listing);
    let (_, t1) = f.store.get(NS, "t-1").await.unwrap().unwrap();
    let (_, t2) = f.store.get(NS, "t-2").await.unwrap().unwrap();

    let handoffs = |row: &crate::traits::MemoryPayload| {
        row.metadata["task"]["history"]
            .as_array()
            .map(|h| {
                h.iter()
                    .filter(|e| {
                        e["note"]
                            .as_str()
                            .is_some_and(|n| n.starts_with("handoff ("))
                    })
                    .count()
            })
            .unwrap_or(0)
    };
    let (_, new_before) = f.store.get(NS, "t-1-new").await.unwrap().unwrap();
    let mut end = event("end", "ses-a", &f.root());
    end["excerpt"] = json!("Done");
    let end = SessionEvent::from_json(&end);
    let ended = handle_session_event_at(end, store.clone(), "admin", NOW + 5).await;
    assert_eq!(
        ended["ok"],
        json!(true),
        "the end reaches the replacement: {ended}"
    );
    assert!(
        claim_of(&f.store, "t-1-new").await.ended.is_some(),
        "the replacement's claim is ended: {ended}"
    );
    // The handoff goes where the work went on: the replacement is the target.
    let (_, new_after) = f.store.get(NS, "t-1-new").await.unwrap().unwrap();
    assert!(
        handoffs(&new_after) > handoffs(&new_before),
        "the replacement carries the handoff: {}",
        new_after.metadata
    );
    let mut start = event("start", "ses-c", &f.root());
    start["replaces"] = json!("ses-b");
    let started = handle_session_event_at(
        SessionEvent::from_json(&start),
        store.clone(),
        "admin",
        NOW + 6,
    )
    .await;
    assert_eq!(
        started["ok"],
        json!(false),
        "the start is replayed: {started}"
    );

    let (_, t1_after) = f.store.get(NS, "t-1").await.unwrap().unwrap();
    let (_, t2_after) = f.store.get(NS, "t-2").await.unwrap().unwrap();
    assert_eq!(t1_after.metadata, t1.metadata);
    assert_eq!(t2_after.metadata, t2.metadata);
}

/// An end that follows a replaced row leaves a replacement another
/// session holds exactly as it is.
#[tokio::test]
async fn a_session_end_leaves_another_sessions_replacement_alone() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    seed(&f.store, "t-1-new", ("ses-b", None), &f.root(), NOW).await;
    let flaky = Arc::new(FlakyStore::over(f.store.clone()));
    let store: Arc<dyn VectorStore> = flaky.clone();
    let listing = f.store.list(NS, None, Some("task")).await.unwrap();
    let (vector, mut row) = f.store.get(NS, "t-1").await.unwrap().unwrap();
    row.metadata["valid_to"] = json!(NOW - 10);
    row.metadata["superseded_by"] = json!("t-1-new");
    f.store.upsert(NS, "t-1", vector, row).await.unwrap();
    *flaky.stale_list.lock().unwrap() = Some(listing);
    let (_, before) = f.store.get(NS, "t-1-new").await.unwrap().unwrap();

    let end = SessionEvent::from_json(&event("end", "ses-a", &f.root()));
    let ended = handle_session_event_at(end, store, "admin", NOW + 5).await;
    assert_eq!(ended["ok"], json!(true), "{ended}");
    assert!(
        !ended["did"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["task_id"] == json!("t-1-new")),
        "{ended}"
    );
    let (_, after) = f.store.get(NS, "t-1-new").await.unwrap().unwrap();
    assert_eq!(after.metadata, before.metadata);
}

/// A replacement named by another spelling of its id resolves to a row the
/// end's lock on that spelling does not cover: the end goes on to that row
/// under its own lock and ends its claim in the same pass.
#[tokio::test]
async fn a_replacement_named_by_another_spelling_is_ended_under_its_own_lock() {
    let f = fixture().await;
    let canonical = format!("{NS}::t-1-new");
    let spelling = format!("{}::t-1-new", NS.to_uppercase());
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let flaky = Arc::new(FlakyStore::over(f.store.clone()));
    let store: Arc<dyn VectorStore> = flaky.clone();
    let listing = f.store.list(NS, None, Some("task")).await.unwrap();
    seed(&f.store, &canonical, ("ses-a", None), &f.root(), NOW).await;
    let (vector, mut row) = f.store.get(NS, "t-1").await.unwrap().unwrap();
    row.metadata["valid_to"] = json!(NOW - 10);
    row.metadata["superseded_by"] = json!(spelling);
    f.store.upsert(NS, "t-1", vector, row).await.unwrap();
    *flaky.stale_list.lock().unwrap() = Some(listing);

    let end = SessionEvent::from_json(&event("end", "ses-a", &f.root()));
    let ended = handle_session_event_at(end, store, "admin", NOW + 5).await;
    assert_eq!(ended["ok"], json!(true), "{ended}");
    assert!(
        claim_of(&f.store, &canonical).await.ended.is_some(),
        "{ended}"
    );
}

/// A start whose listing names a legacy spelling of a row's id: it resolves
/// to the canonical row, which the handover's lock on the spelling does not
/// cover, so that row is left as it is and the start replays.
#[tokio::test]
async fn a_start_leaves_a_row_another_spelling_resolves_to() {
    let f = fixture().await;
    let canonical = format!("{NS}::t-9");
    seed(&f.store, &canonical, ("ses-b", None), &f.root(), NOW).await;
    send(&f, "admin", event("end", "ses-b", &f.root()), NOW + 1).await;
    assert!(claim_of(&f.store, &canonical).await.ended.is_some());
    let flaky = Arc::new(FlakyStore::over(f.store.clone()));
    let store: Arc<dyn VectorStore> = flaky.clone();
    let mut listing = f.store.list(NS, None, Some("task")).await.unwrap();
    for row in listing.iter_mut().filter(|r| r.id == canonical) {
        row.id = format!("{}::t-9", NS.to_uppercase());
    }
    *flaky.stale_list.lock().unwrap() = Some(listing);
    let (_, before) = f.store.get(NS, &canonical).await.unwrap().unwrap();

    let mut start = event("start", "ses-c", &f.root());
    start["replaces"] = json!("ses-b");
    let started =
        handle_session_event_at(SessionEvent::from_json(&start), store, "admin", NOW + 6).await;
    assert!(started.to_string().contains("resolves to"), "{started}");
    let (_, after) = f.store.get(NS, &canonical).await.unwrap().unwrap();
    assert_eq!(after.metadata, before.metadata);
}
