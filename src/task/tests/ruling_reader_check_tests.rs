use super::*;

/// A `task_update` note that reads as a ruling, as `principal` sees it.
async fn update_reply_for_reader(
    store: &Arc<dyn VectorStore>,
    task_id: &str,
    note: &str,
    principal: &str,
) -> Value {
    let reply = with_authenticated_principal_for_test(
        principal,
        handle_task_update(
            json!({
                "namespace": "MyProj", "id": task_id,
                "session_id": format!("ses-{principal}"), "note": note
            }),
            emb(),
            store.clone(),
        ),
    )
    .await;
    serde_json::from_str(&reply).expect("json reply")
}

/// The ruling nudge quotes a Golden Rule whole, so a rule restricted to
/// another principal must not appear in the note's reply at all: no text, no
/// preview, no id. The listed reader still gets it whole.
#[tokio::test]
async fn ruling_nudge_hides_a_restricted_rule_from_a_non_reader() {
    let store = store_with_namespace("MyProj").await;
    let rule = format!(
        "Before sending a pull request upstream the fork CI run must be green for the exact \
         head SHA {}and the merge is never announced from a stale log.",
        "on every rebuild of the night ".repeat(8)
    );
    assert!(rule.chars().count() > 160);
    let rule_id = seed_ruling_row(
        &store,
        "MyProj",
        "rule",
        &rule,
        json!({ "pinned": true, "visible_to": ["alice"] }),
    )
    .await;
    let note = "Owner: no need to wait for fork CI; builds are slow";
    let id = create_task(&store, "MyProj", "the work", 2).await;

    let bob = update_reply_for_reader(&store, &id, note, "bob").await;
    let bob_text = bob.to_string();
    assert!(
        !bob_text.contains(&rule_id),
        "a non-reader must not see the restricted rule's id: {bob}"
    );
    assert!(
        !bob_text.contains("never announced from a stale log"),
        "a non-reader must not see the restricted rule's text: {bob}"
    );

    let alice = update_reply_for_reader(&store, &id, note, "alice").await;
    let nudge = alice["ruling_nudge"]
        .as_str()
        .expect("a ruling note carries a nudge");
    assert!(
        nudge.contains(&format!("rule {rule_id:?} (stored text: {rule:?})")),
        "the listed reader gets the rule whole: {nudge}"
    );
}

/// Visibility can be restricted while the update runs, so the re-read judges
/// the row it just read, not the version the search saw: a row restricted
/// after the search is not named for the non-reader, and the listed reader
/// still gets it.
#[tokio::test]
async fn ruling_nudge_drops_a_row_restricted_between_the_search_and_the_reread() {
    let store = store_with_namespace("MyProj").await;
    let rule = "Wait for fork CI to pass before sending a PR upstream";
    let rule_id = seed_ruling_row(&store, "MyProj", "rule", rule, json!({})).await;
    let note = "Owner: no need to wait for fork CI; builds are slow";
    let rows = ruling_candidates(
        &emb(),
        &store,
        "MyProj",
        Some(note),
        Some("bob"),
        ruling_deadline(),
    )
    .await
    .expect("a ruling note");
    assert!(rows.iter().any(|r| r.id == rule_id), "{rows:?}");

    // Restricted to alice while the update ran.
    store
        .upsert(
            "MyProj",
            &rule_id,
            StubEmbedder.embed(rule).await.unwrap(),
            MemoryPayload {
                content: rule.to_string(),
                user_id: "kenton".to_string(),
                memory_type: "rule".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({ "visible_to": ["alice"] }),
            },
        )
        .await
        .expect("restrict the rule");

    let kept =
        ruling_candidates_still_nameable(&store, "MyProj", rows, Some("bob"), ruling_deadline())
            .await;
    assert!(
        kept.iter().all(|r| r.id != rule_id),
        "a row restricted after the search must not be named: {kept:?}"
    );

    let rows = ruling_candidates(
        &emb(),
        &store,
        "MyProj",
        Some(note),
        Some("alice"),
        ruling_deadline(),
    )
    .await
    .expect("a ruling note");
    let kept =
        ruling_candidates_still_nameable(&store, "MyProj", rows, Some("alice"), ruling_deadline())
            .await;
    assert!(
        kept.iter().any(|r| r.id == rule_id),
        "the listed reader keeps the row: {kept:?}"
    );
}
