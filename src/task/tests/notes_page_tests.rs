//! Paged task notes: `index` on every note, `notes_before` / `notes_limit` /
//! `notes_query` pages with a character budget that never cuts a note, and a
//! fresh claim that returns the latest notes, the handoff and a pointer to
//! older pages instead of the whole history (neurostrata-7psu).
use super::*;
use crate::task::notes_page::{TASK_NOTES_MAX_LIMIT, TASK_NOTES_PAGE_MAX_CHARS};

/// Appends notes to the stored history directly, as task_update would.
async fn push_notes(store: &Arc<dyn VectorStore>, id: &str, notes: &[String]) {
    let notes = notes.to_vec();
    edit_task(store, id, move |t| {
        if !t["history"].is_array() {
            t["history"] = json!([]);
        }
        let history = t["history"].as_array_mut().unwrap();
        for note in notes {
            history.push(json!({
                "from": "open", "to": "open", "at": "2026-12-30T10:00:00Z",
                "by": "agent-a", "session": "ses_a", "note": note,
            }));
        }
    })
    .await;
}

async fn task_with_notes(notes: &[String]) -> (Arc<dyn VectorStore>, String) {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    push_notes(&store, &id, notes).await;
    (store, id)
}

fn numbered(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("note {i}")).collect()
}

async fn get(store: &Arc<dyn VectorStore>, id: &str, extra: Value) -> String {
    let mut args = json!({ "id": id, "namespace": "MyProj" });
    for (k, v) in extra.as_object().unwrap() {
        args[k] = v.clone();
    }
    handle_task_get(args, store.clone()).await
}

async fn get_json(store: &Arc<dyn VectorStore>, id: &str, extra: Value) -> Value {
    let text = get(store, id, extra).await;
    serde_json::from_str(&text).unwrap_or_else(|_| panic!("json reply: {text}"))
}

fn indices(task: &Value) -> Vec<u64> {
    task["history"]
        .as_array()
        .expect("history")
        .iter()
        .map(|n| n["index"].as_u64().expect("index"))
        .collect()
}

#[tokio::test]
async fn every_note_task_get_returns_carries_its_stable_index() {
    let (store, id) = task_with_notes(&numbered(8)).await;
    let read = get_json(&store, &id, json!({})).await;
    assert_eq!(indices(&read["task"]), vec![3, 4, 5, 6, 7], "{read}");
    assert_eq!(read["task"]["history"][0]["note"], "note 3", "{read}");
    let all = get_json(&store, &id, json!({ "include_history": true })).await;
    assert_eq!(indices(&all["task"]), (0..8).collect::<Vec<u64>>(), "{all}");
    // Appending a note moves no index.
    push_notes(&store, &id, &["note 8".to_string()]).await;
    let read = get_json(&store, &id, json!({})).await;
    assert_eq!(indices(&read["task"]), vec![4, 5, 6, 7, 8], "{read}");
    assert_eq!(read["task"]["history"][0]["note"], "note 4", "{read}");
    assert_eq!(read["task"]["history_count"], json!(9), "{read}");
}

#[tokio::test]
async fn notes_before_pages_chain_down_to_note_zero() {
    let (store, id) = task_with_notes(&numbered(12)).await;
    let page = get_json(&store, &id, json!({ "notes_before": 7 })).await;
    assert_eq!(indices(&page["task"]), vec![2, 3, 4, 5, 6], "{page}");
    assert_eq!(page["task"]["history"][4]["note"], "note 6", "{page}");
    assert_eq!(page["task"]["next_before"], json!(2), "{page}");
    assert_eq!(page["task"]["history_count"], json!(12), "{page}");
    let last = get_json(&store, &id, json!({ "notes_before": 2 })).await;
    assert_eq!(indices(&last["task"]), vec![0, 1], "{last}");
    assert!(last["task"].get("next_before").is_none(), "{last}");
    // A page that ends exactly at note 0 has no next page either.
    let exact = get_json(&store, &id, json!({ "notes_before": 5 })).await;
    assert_eq!(indices(&exact["task"]), vec![0, 1, 2, 3, 4], "{exact}");
    assert!(exact["task"].get("next_before").is_none(), "{exact}");
    let empty = get_json(&store, &id, json!({ "notes_before": 0 })).await;
    assert_eq!(indices(&empty["task"]), Vec::<u64>::new(), "{empty}");
    assert!(empty["task"].get("next_before").is_none(), "{empty}");
}

/// A handoff below the latest five comes back as last_handoff on a default
/// read, but never on a page, by position or by query.
#[tokio::test]
async fn paged_reads_carry_no_last_handoff() {
    let mut notes = vec![HANDOFF.to_string()];
    notes.extend(numbered(11));
    let (store, id) = task_with_notes(&notes).await;
    let default = get_json(&store, &id, json!({})).await;
    assert_eq!(
        default["task"]["last_handoff"]["index"],
        json!(0),
        "{default}"
    );
    for extra in [
        json!({ "notes_before": 7 }),
        json!({ "notes_limit": 3 }),
        json!({ "notes_query": "note 1" }),
    ] {
        let page = get_json(&store, &id, extra.clone()).await;
        assert!(
            page["task"].get("last_handoff").is_none(),
            "{extra}: {page}"
        );
    }
}

const HANDOFF: &str = "handoff (compact, 2026-12-09T10:00:00Z): status in_progress.";

/// Only a well-formed handoff counts: a later ordinary note that starts with
/// "handoff (" neither hides the real one nor stands in for it, on task_get
/// and on a fresh claim.
#[tokio::test]
async fn only_a_well_formed_handoff_is_last_handoff() {
    let mut notes = vec![HANDOFF.to_string(), "handoff (old draft".to_string()];
    notes.extend(numbered(6));
    notes.push("handoff (draft) needs review".to_string());
    let (store, id) = task_with_notes(&notes).await;
    let read = get_json(&store, &id, json!({})).await;
    assert_eq!(
        read["task"]["last_handoff"]["note"],
        json!(HANDOFF),
        "{read}"
    );
    assert_eq!(read["task"]["last_handoff"]["index"], json!(0), "{read}");
    let reply: Value = serde_json::from_str(&claim_as(&store, &id, "ses_b").await).unwrap();
    assert_eq!(
        reply["task"]["last_handoff"]["note"],
        json!(HANDOFF),
        "{reply}"
    );

    // A malformed note alone is no handoff.
    let mut notes = vec!["handoff (old draft".to_string()];
    notes.extend(numbered(6));
    let (store, id) = task_with_notes(&notes).await;
    let read = get_json(&store, &id, json!({})).await;
    assert!(read["task"].get("last_handoff").is_none(), "{read}");
}

/// notes_query folds case one character at a time, so a capital sigma
/// matches whether the stored word ends in a final or a medial sigma.
#[tokio::test]
async fn notes_query_folds_the_final_sigma() {
    let notes = vec![
        "ΟΣΑ".to_string(),
        "ο λόγος".to_string(),
        "unrelated".to_string(),
    ];
    let (store, id) = task_with_notes(&notes).await;
    // Whole-string lowercasing would make the query "ος" and miss "ΟΣΑ".
    let page = get_json(&store, &id, json!({ "notes_query": "ΟΣ" })).await;
    assert_eq!(indices(&page["task"]), vec![0, 1], "{page}");
    let page = get_json(&store, &id, json!({ "notes_query": "ΛΌΓΟΣ" })).await;
    assert_eq!(indices(&page["task"]), vec![1], "{page}");
    let page = get_json(&store, &id, json!({ "notes_query": "λόγοσ" })).await;
    assert_eq!(indices(&page["task"]), vec![1], "{page}");
}

/// A paging argument sent as null counts as left out.
#[tokio::test]
async fn null_paging_arguments_count_as_left_out() {
    let (store, id) = task_with_notes(&numbered(8)).await;
    let all = get_json(
        &store,
        &id,
        json!({ "include_history": true, "notes_limit": null,
                "notes_before": null, "notes_query": null }),
    )
    .await;
    assert_eq!(indices(&all["task"]), (0..8).collect::<Vec<u64>>(), "{all}");
    let default = get_json(&store, &id, json!({ "notes_before": null })).await;
    assert_eq!(indices(&default["task"]), vec![3, 4, 5, 6, 7], "{default}");
}

/// A stored history that is not a list is returned as stored with a count of
/// 0, as task_get did before paging; it is not shown as an empty history.
#[tokio::test]
async fn a_malformed_stored_history_is_returned_as_stored() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    edit_task(&store, &id, |t| {
        t["history"] = json!({ "note": "recover me" })
    })
    .await;
    for extra in [
        json!({}),
        json!({ "include_history": true }),
        json!({ "notes_limit": 2 }),
    ] {
        let read = get_json(&store, &id, extra.clone()).await;
        assert_eq!(
            read["task"]["history"],
            json!({ "note": "recover me" }),
            "{extra}: {read}"
        );
        assert_eq!(read["task"]["history_count"], json!(0), "{extra}: {read}");
    }
}

#[tokio::test]
async fn notes_limit_sizes_the_page() {
    let (store, id) = task_with_notes(&numbered(30)).await;
    let page = get_json(
        &store,
        &id,
        json!({ "notes_before": 30, "notes_limit": 20 }),
    )
    .await;
    assert_eq!(
        indices(&page["task"]),
        (10..30).collect::<Vec<u64>>(),
        "{page}"
    );
    assert_eq!(page["task"]["next_before"], json!(10), "{page}");
    let one = get_json(&store, &id, json!({ "notes_before": 10, "notes_limit": 1 })).await;
    assert_eq!(indices(&one["task"]), vec![9], "{one}");
    assert_eq!(one["task"]["next_before"], json!(9), "{one}");
    // notes_limit alone pages from the newest note.
    let newest = get_json(&store, &id, json!({ "notes_limit": 3 })).await;
    assert_eq!(indices(&newest["task"]), vec![27, 28, 29], "{newest}");
}

#[tokio::test]
async fn bad_paging_arguments_are_refused() {
    let (store, id) = task_with_notes(&numbered(3)).await;
    for (extra, needle) in [
        (
            json!({ "notes_before": -1 }),
            "'notes_before' must be a non-negative integer",
        ),
        (
            json!({ "notes_before": "3" }),
            "'notes_before' must be a non-negative integer",
        ),
        (
            json!({ "notes_before": 2.5 }),
            "'notes_before' must be a non-negative integer",
        ),
        (
            json!({ "notes_limit": 0 }),
            "'notes_limit' must be an integer from 1 to 20",
        ),
        (
            json!({ "notes_limit": TASK_NOTES_MAX_LIMIT + 1 }),
            "'notes_limit' must be an integer from 1 to 20",
        ),
        (
            json!({ "notes_limit": -5 }),
            "'notes_limit' must be an integer from 1 to 20",
        ),
        (
            json!({ "notes_limit": "5" }),
            "'notes_limit' must be an integer from 1 to 20",
        ),
        (
            json!({ "notes_query": "" }),
            "'notes_query' must be a non-empty string",
        ),
        (
            json!({ "notes_query": "   " }),
            "'notes_query' must be a non-empty string",
        ),
        (
            json!({ "notes_query": 7 }),
            "'notes_query' must be a non-empty string",
        ),
        (
            json!({ "include_history": true, "notes_before": 2 }),
            "cannot be combined",
        ),
        (
            json!({ "include_history": true, "notes_limit": 2 }),
            "cannot be combined",
        ),
        (
            json!({ "include_history": true, "notes_query": "note" }),
            "cannot be combined",
        ),
    ] {
        let reply = get(&store, &id, extra.clone()).await;
        assert!(reply.starts_with("ERROR:"), "{extra}: {reply}");
        assert!(reply.contains(needle), "{extra}: {reply}");
    }
    // include_history: false with paging is a page.
    let page = get_json(
        &store,
        &id,
        json!({ "include_history": false, "notes_limit": 1 }),
    )
    .await;
    assert_eq!(indices(&page["task"]), vec![2], "{page}");
}

#[tokio::test]
async fn the_character_budget_ends_a_page_early_and_the_next_resumes() {
    // Each note is a third of the budget plus a bit: two fit, a third does not.
    let size = TASK_NOTES_PAGE_MAX_CHARS / 3 + 10;
    let notes: Vec<String> = (0..6)
        .map(|i| format!("{i}{}", "x".repeat(size - 1)))
        .collect();
    let (store, id) = task_with_notes(&notes).await;
    let page = get_json(&store, &id, json!({ "notes_before": 6, "notes_limit": 20 })).await;
    assert_eq!(indices(&page["task"]), vec![4, 5], "{page}");
    assert_eq!(page["task"]["next_before"], json!(4));
    let next = get_json(&store, &id, json!({ "notes_before": 4, "notes_limit": 20 })).await;
    assert_eq!(indices(&next["task"]), vec![2, 3]);
    assert_eq!(next["task"]["next_before"], json!(2));
    // Notes come back whole.
    assert_eq!(next["task"]["history"][0]["note"], json!(notes[2]));
}

#[tokio::test]
async fn a_note_bigger_than_the_budget_comes_alone_and_whole() {
    let huge = "y".repeat(TASK_NOTES_PAGE_MAX_CHARS + 5_000);
    let notes = vec![
        "small 0".to_string(),
        huge.clone(),
        "small 2".to_string(),
        "small 3".to_string(),
    ];
    let (store, id) = task_with_notes(&notes).await;
    // The two small notes fill the page; the huge one waits for its own.
    let page = get_json(&store, &id, json!({ "notes_before": 4 })).await;
    assert_eq!(indices(&page["task"]), vec![2, 3], "{page}");
    assert_eq!(page["task"]["next_before"], json!(2), "{page}");
    let alone = get_json(&store, &id, json!({ "notes_before": 2 })).await;
    assert_eq!(indices(&alone["task"]), vec![1]);
    assert_eq!(alone["task"]["history"][0]["note"], json!(huge));
    assert_eq!(alone["task"]["next_before"], json!(1));
    let rest = get_json(&store, &id, json!({ "notes_before": 1 })).await;
    assert_eq!(indices(&rest["task"]), vec![0]);
}

#[tokio::test]
async fn notes_query_finds_notes_case_insensitively_and_pages() {
    let notes: Vec<String> = (0..12)
        .map(|i| {
            if i % 2 == 0 {
                format!("{i}: the Parser fix")
            } else {
                format!("{i}: unrelated")
            }
        })
        .collect();
    let (store, id) = task_with_notes(&notes).await;
    let page = get_json(
        &store,
        &id,
        json!({ "notes_query": "PARSER", "notes_limit": 3 }),
    )
    .await;
    assert_eq!(indices(&page["task"]), vec![6, 8, 10], "{page}");
    assert_eq!(page["task"]["next_before"], json!(6), "{page}");
    let next = get_json(
        &store,
        &id,
        json!({ "notes_query": "parser", "notes_limit": 3, "notes_before": 6 }),
    )
    .await;
    assert_eq!(indices(&next["task"]), vec![0, 2, 4], "{next}");
    assert!(next["task"].get("next_before").is_none(), "{next}");
    let none = get_json(&store, &id, json!({ "notes_query": "no such text" })).await;
    assert_eq!(indices(&none["task"]), Vec::<u64>::new(), "{none}");
    assert!(none["task"].get("next_before").is_none(), "{none}");
    assert_eq!(none["task"]["history_count"], json!(12), "{none}");
}

#[tokio::test]
async fn a_fresh_claim_returns_the_latest_notes_the_handoff_and_a_pointer_to_older_ones() {
    let handoff = format!(
        "handoff (compact, 2026-12-09T10:00:00Z): status in_progress. {}",
        "detail ".repeat(400)
    );
    let mut notes = vec![handoff.clone()];
    notes.extend(numbered(10));
    let (store, id) = task_with_notes(&notes).await;
    let reply: Value = serde_json::from_str(&claim_as(&store, &id, "ses_b").await).unwrap();
    let task = &reply["task"];
    assert_eq!(reply["claimed"], json!(true), "{reply}");
    // 11 notes plus the claim's own transition.
    assert_eq!(task["history_count"], json!(12), "{reply}");
    assert_eq!(indices(task), vec![7, 8, 9, 10, 11], "{reply}");
    assert_eq!(task["last_handoff"]["note"], json!(handoff), "{reply}");
    assert_eq!(task["last_handoff"]["index"], json!(0), "{reply}");
    assert_eq!(
        task["older_notes"],
        json!("7 older notes: read them with neurostrata_task_get, notes_before: 7 (notes_limit 1-20 a page, default 5), or notes_query: <text> to find one."),
        "{reply}"
    );
    // The pointer works: notes_before 7 returns the page below.
    let page = get_json(&store, &id, json!({ "notes_before": 7 })).await;
    assert_eq!(indices(&page["task"]), vec![2, 3, 4, 5, 6], "{page}");
}

#[tokio::test]
async fn a_fresh_claim_of_a_short_task_has_no_older_notes_line() {
    let (store, id) = task_with_notes(&numbered(3)).await;
    let reply: Value = serde_json::from_str(&claim_as(&store, &id, "ses_b").await).unwrap();
    let task = &reply["task"];
    assert_eq!(task["history_count"], json!(4), "{reply}");
    assert_eq!(indices(task), vec![0, 1, 2, 3], "{reply}");
    assert!(task.get("older_notes").is_none(), "{reply}");
    assert!(task.get("last_handoff").is_none(), "{reply}");
}
