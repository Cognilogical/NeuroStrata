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

/// A `task_setup` reply for `root`, as `principal` sees it.
async fn setup_reply_for_reader(
    store: &Arc<dyn VectorStore>,
    root: &std::path::Path,
    principal: &str,
) -> Value {
    // Setup writes skills and patches agents under HOME: never the real one.
    let _home = crate::rebac::tests::HomeGuard::empty();
    let reply = with_authenticated_principal_for_test(
        principal,
        handle_task_setup(
            json!({ "namespace": "webproj", "project_root": root.to_string_lossy() }),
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

/// `task_setup`'s `similar_existing` and `conflicts` quote stored rules, so a
/// row the caller may not read is left out of both, id and text; the listed
/// reader still gets it whole.
#[tokio::test]
// The process-global test lock must stay held across the whole async test;
// dropping it at an await would let parallel tests race the environment.
#[allow(clippy::await_holding_lock)]
async fn task_setup_hides_a_restricted_rule_from_a_non_reader() {
    // Setup checks project_root against NEUROSTRATA_PROJECT_ROOT when it is
    // set; sibling tests set it under this lock.
    let _env_guard = crate::daemon::project_root_env_test_lock();
    let root = std::env::temp_dir().join(format!("ns-setup-visible-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
    std::fs::write(root.join("package.json"), "{}").unwrap();

    let store = store_with_namespace("webproj").await;
    let rule = format!(
        "Install from the lockfile {} and never skip the package scripts before pushing.",
        "and keep the scripts green ".repeat(10)
    );
    assert!(rule.chars().count() > 160);
    let rule_id = seed_ruling_row(
        &store,
        "webproj",
        "rule",
        &rule,
        json!({ "pinned": true, "visible_to": ["alice"] }),
    )
    .await;

    let bob = setup_reply_for_reader(&store, &root, "bob").await;
    let bob_text = bob.to_string();
    assert!(
        !bob_text.contains(&rule_id),
        "a non-reader must not see the restricted rule's id: {bob}"
    );
    assert!(
        !bob_text.contains(&rule),
        "a non-reader must not see the restricted rule's text: {bob}"
    );

    let alice = setup_reply_for_reader(&store, &root, "alice").await;
    let similar: Vec<&Value> = alice["suggested_rules"]
        .as_array()
        .expect("suggested rules")
        .iter()
        .flat_map(|r| r["similar_existing"].as_array().into_iter().flatten())
        .collect();
    let hit = similar
        .iter()
        .find(|h| h["id"].as_str() == Some(rule_id.as_str()))
        .unwrap_or_else(|| panic!("the listed reader gets the rule in similar_existing: {alice}"));
    assert_eq!(hit["content"].as_str(), Some(rule.as_str()), "{hit}");
    let conflicts = alice["conflicts"].as_array().expect("conflicts list");
    let overlap = conflicts
        .iter()
        .find(|c| c["existing_id"].as_str() == Some(rule_id.as_str()))
        .unwrap_or_else(|| panic!("the listed reader gets the overlap in conflicts: {alice}"));
    assert_eq!(overlap["kind"].as_str(), Some("suggested_rule_overlap"));
    assert_eq!(
        overlap["existing"].as_str(),
        Some(rule.as_str()),
        "{overlap}"
    );

    std::fs::remove_dir_all(&root).ok();
}

/// The one rule a bare `package.json` tree suggests, and therefore the text
/// every seeded row is ranked against.
const JS_SUGGESTED_RULE: &str = "JavaScript/TypeScript project: install from the lockfile and keep the package scripts (test, lint) green before pushing.";

/// A project root earning exactly that one suggestion.
fn suggested_rule_root() -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("ns-setup-widen-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
    std::fs::write(root.join("package.json"), "{}").unwrap();
    root
}

fn setup_rule_payload(content: &str, metadata: Value) -> MemoryPayload {
    MemoryPayload {
        content: content.to_string(),
        user_id: "kenton".to_string(),
        memory_type: "rule".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    }
}

/// The suggested rule's `similar_existing`, and the overlaps it pushed into
/// the reply's `conflicts`.
fn suggested_rule_page(reply: &Value) -> (Vec<Value>, Vec<Value>) {
    let suggestion = reply["suggested_rules"]
        .as_array()
        .expect("suggested rules")
        .iter()
        .find(|r| r["content"].as_str() == Some(JS_SUGGESTED_RULE))
        .unwrap_or_else(|| panic!("the package.json rule is suggested: {reply}"));
    let similar = suggestion["similar_existing"]
        .as_array()
        .expect("similar_existing")
        .clone();
    let conflicts = reply["conflicts"]
        .as_array()
        .expect("conflicts list")
        .iter()
        .filter(|c| c["suggestion"].as_str() == Some(JS_SUGGESTED_RULE))
        .cloned()
        .collect();
    (similar, conflicts)
}

/// Fleet: a page of twelve rows the caller may not read is not the answer to
/// a request for three readable ones. The fetch widens until three readable
/// rows are found, and no unreadable row, id or text appears anywhere.
#[tokio::test]
// The process-global test lock must stay held across the whole async test;
// dropping it at an await would let parallel tests race the environment.
#[allow(clippy::await_holding_lock)]
async fn task_setup_widens_past_twelve_unreadable_hits() {
    let _env_guard = crate::daemon::project_root_env_test_lock();
    let root = suggested_rule_root();

    let store = store_with_namespace("webproj").await;
    let q = StubEmbedder.embed(JS_SUGGESTED_RULE).await.unwrap();
    // Fifteen rows the caller may not read, each an exact vector match for
    // the suggestion, so one round of twelve is entirely unreadable.
    for i in 0..15 {
        store
            .upsert(
                "webproj",
                &format!("restricted-{i:02}"),
                q.clone(),
                setup_rule_payload(
                    JS_SUGGESTED_RULE,
                    json!({ "pinned": true, "visible_to": ["alice"] }),
                ),
            )
            .await
            .expect("seed restricted rule");
    }
    // Four readable Golden Rules far outside a page of exact matches, so only
    // a widened round reaches them.
    let mut readable: Vec<(String, String)> = Vec::new();
    for i in 0..4u32 {
        let content = format!(
            "Readable project rule {i}: install dependencies cleanly {} and keep scripts green.",
            "with full lockfile verification ".repeat(8)
        );
        assert!(content.chars().count() > 160, "{content}");
        let id = format!("readable-{i}");
        store
            .upsert(
                "webproj",
                &id,
                vec![q[0] + 500.0 + (i as f32 * 100.0), q[1], q[2], q[3]],
                setup_rule_payload(&content, json!({ "pinned": true })),
            )
            .await
            .expect("seed readable rule");
        readable.push((id, content));
    }

    let bob = setup_reply_for_reader(&store, &root, "bob").await;
    let bob_text = bob.to_string();
    assert!(
        !bob_text.contains("restricted-"),
        "a non-reader must not see a restricted rule anywhere: {bob}"
    );

    let (similar, conflicts) = suggested_rule_page(&bob);
    assert_eq!(
        similar.len(),
        3,
        "the widened rounds fill the page with readable rules: {bob}"
    );
    let ids: std::collections::HashSet<&str> = similar
        .iter()
        .filter_map(|hit| hit["id"].as_str())
        .collect();
    assert_eq!(ids.len(), 3, "three distinct readable rules: {bob}");
    for hit in &similar {
        let id = hit["id"].as_str().expect("a hit id");
        assert!(
            id.starts_with("readable-"),
            "only readable hits fill the page: {bob}"
        );
        let expected = readable
            .iter()
            .find(|(row, _)| row == id)
            .map(|(_, content)| content.as_str())
            .unwrap_or_else(|| panic!("a seeded readable rule: {id}"));
        assert_eq!(hit["content"].as_str(), Some(expected), "sent whole: {hit}");
    }
    assert_eq!(
        conflicts.len(),
        similar.len(),
        "every page rule reaches conflicts once: {bob}"
    );
    for hit in &similar {
        let id = hit["id"].as_str().expect("a hit id");
        let overlap = conflicts
            .iter()
            .find(|c| c["existing_id"].as_str() == Some(id))
            .unwrap_or_else(|| panic!("every page rule reaches conflicts: {bob}"));
        assert_eq!(overlap["kind"].as_str(), Some("suggested_rule_overlap"));
        assert_eq!(
            overlap["existing"].as_str(),
            hit["content"].as_str(),
            "{overlap}"
        );
    }
    assert!(
        conflicts.iter().all(|c| !c["existing_id"]
            .as_str()
            .unwrap_or_default()
            .starts_with("restricted-")),
        "no restricted rule reaches conflicts: {bob}"
    );

    std::fs::remove_dir_all(&root).ok();
}

/// A widened round re-reads the rows the earlier rounds already returned, so
/// the page must carry each row once: the readable row found in the first
/// round is not repeated in `similar_existing` or in `conflicts` when the
/// second round finds it again.
#[tokio::test]
// The process-global test lock must stay held across the whole async test;
// dropping it at an await would let parallel tests race the environment.
#[allow(clippy::await_holding_lock)]
async fn task_setup_deduplicates_readable_hits_across_widening_rounds() {
    let _env_guard = crate::daemon::project_root_env_test_lock();
    let root = suggested_rule_root();

    let base = store_with_namespace("webproj").await;
    let q = StubEmbedder.embed(JS_SUGGESTED_RULE).await.unwrap();
    // The store leaves out unreadable rows, so one readable rule and the
    // fixture's own rule make a short page; a scan window that came back
    // full widens the search, and every wider round returns them again.
    for i in 0..11 {
        base.upsert(
            "webproj",
            &format!("restricted-{i:02}"),
            q.clone(),
            setup_rule_payload(
                JS_SUGGESTED_RULE,
                json!({ "pinned": true, "visible_to": ["alice"] }),
            ),
        )
        .await
        .expect("seed restricted rule");
    }
    let mut readable: Vec<(String, String)> = Vec::new();
    for i in 0..1u32 {
        let content = format!(
            "Readable project rule {i}: install dependencies cleanly {} and keep scripts green.",
            "with full lockfile verification ".repeat(8)
        );
        assert!(content.chars().count() > 160, "{content}");
        let id = format!("readable-{i}");
        base.upsert(
            "webproj",
            &id,
            vec![q[0] + 500.0 + (i as f32 * 100.0), q[1], q[2], q[3]],
            setup_rule_payload(&content, json!({ "pinned": true })),
        )
        .await
        .expect("seed readable rule");
        readable.push((id, content));
    }

    let store: Arc<dyn VectorStore> = Arc::new(FaultStore {
        report_window_filled: true,
        ..FaultStore::new(base)
    });
    let bob = setup_reply_for_reader(&store, &root, "bob").await;
    let bob_text = bob.to_string();
    assert!(
        !bob_text.contains("restricted-"),
        "a non-reader must not see a restricted rule anywhere: {bob}"
    );

    let (similar, conflicts) = suggested_rule_page(&bob);
    assert_eq!(
        similar.len(),
        2,
        "the page holds the two readable rows: {bob}"
    );
    let ids: std::collections::HashSet<&str> = similar
        .iter()
        .filter_map(|hit| hit["id"].as_str())
        .collect();
    assert_eq!(
        ids.len(),
        2,
        "a row found in several rounds fills one slot, not several: {bob}"
    );
    assert!(ids.contains("readable-0"), "{bob}");
    let (_, expected) = &readable[0];
    let hit = similar
        .iter()
        .find(|hit| hit["id"].as_str() == Some("readable-0"))
        .expect("the readable hit");
    assert_eq!(
        hit["content"].as_str(),
        Some(expected.as_str()),
        "sent whole: {hit}"
    );
    assert_eq!(
        conflicts.len(),
        2,
        "an overlap recorded twice would show here: {bob}"
    );
    let overlap_ids: std::collections::HashSet<&str> = conflicts
        .iter()
        .filter_map(|c| c["existing_id"].as_str())
        .collect();
    assert_eq!(overlap_ids.len(), 2, "two distinct overlaps: {bob}");
    assert_eq!(overlap_ids, ids, "the same rows, once each: {bob}");

    std::fs::remove_dir_all(&root).ok();
}

/// A wider round that fails does not discard what the first round found: the
/// readable row of the first page stays in `similar_existing` and
/// `conflicts`, and `similarity_checked: false` marks the comparison as
/// incomplete.
#[test]
fn task_setup_keeps_first_round_rows_when_a_wider_round_fails() {
    let _env_guard = crate::daemon::project_root_env_test_lock_blocking();
    let root = suggested_rule_root();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let bob = runtime.block_on(async {
        let base = store_with_namespace("webproj").await;
        let q = StubEmbedder.embed(JS_SUGGESTED_RULE).await.unwrap();
        // The store leaves out the eleven unreadable rows, so the first
        // page holds `readable-0` (the other is too far to count as
        // similar); its scan window came back full, so the search widens,
        // and the wider round fails.
        for i in 0..11 {
            base.upsert(
                "webproj",
                &format!("restricted-{i:02}"),
                q.clone(),
                setup_rule_payload(
                    JS_SUGGESTED_RULE,
                    json!({ "pinned": true, "visible_to": ["alice"] }),
                ),
            )
            .await
            .expect("seed restricted rule");
        }
        for i in 0..2u32 {
            base.upsert(
                "webproj",
                &format!("readable-{i}"),
                vec![q[0] + 500.0 + (i as f32 * 100.0), q[1], q[2], q[3]],
                setup_rule_payload(&format!("Readable project rule {i}."), json!({})),
            )
            .await
            .expect("seed readable rule");
        }
        let store: Arc<dyn VectorStore> = Arc::new(FaultStore {
            fail_search_over_limit: Some(12),
            report_window_filled: true,
            ..FaultStore::new(base)
        });
        setup_reply_for_reader(&store, &root, "bob").await
    });
    std::fs::remove_dir_all(&root).ok();

    let (similar, conflicts) = suggested_rule_page(&bob);
    let ids: Vec<&str> = similar.iter().filter_map(|h| h["id"].as_str()).collect();
    assert_eq!(ids, ["readable-0"], "{bob}");
    let overlaps: Vec<&str> = conflicts
        .iter()
        .filter_map(|c| c["existing_id"].as_str())
        .collect();
    assert_eq!(overlaps, ["readable-0"], "{bob}");
    let suggestion = bob["suggested_rules"]
        .as_array()
        .expect("suggested rules")
        .iter()
        .find(|r| r["content"].as_str() == Some(JS_SUGGESTED_RULE))
        .expect("the suggestion");
    assert_eq!(suggestion["similarity_checked"], json!(false), "{bob}");
    let error = suggestion["similarity_error"].as_str().unwrap_or_default();
    assert!(error.contains("injected search failure"), "{bob}");
}

/// Rows the caller may not read take no place in the search, so a readable
/// rule behind a bound's worth of unreadable ones is still found and the
/// comparison is complete.
#[test]
fn task_setup_finds_a_readable_rule_behind_unreadable_ones() {
    let _env_guard = crate::daemon::project_root_env_test_lock_blocking();
    let root = suggested_rule_root();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let bob = runtime.block_on(async {
        let store = store_with_namespace("webproj").await;
        let q = StubEmbedder.embed(JS_SUGGESTED_RULE).await.unwrap();
        // Exactly the bound's worth of exact matches bob may not read.
        for i in 0..768 {
            store
                .upsert(
                    "webproj",
                    &format!("restricted-{i:03}"),
                    q.clone(),
                    setup_rule_payload(
                        JS_SUGGESTED_RULE,
                        json!({ "pinned": true, "visible_to": ["alice"] }),
                    ),
                )
                .await
                .expect("seed restricted rule");
        }
        store
            .upsert(
                "webproj",
                "readable-past-bound",
                vec![q[0] + 500.0, q[1], q[2], q[3]],
                setup_rule_payload("Readable project rule past the bound.", json!({})),
            )
            .await
            .expect("seed readable rule");
        setup_reply_for_reader(&store, &root, "bob").await
    });
    std::fs::remove_dir_all(&root).ok();

    let (similar, _) = suggested_rule_page(&bob);
    let ids: Vec<&str> = similar.iter().filter_map(|r| r["id"].as_str()).collect();
    assert!(ids.contains(&"readable-past-bound"), "{bob}");
    assert!(!ids.iter().any(|id| id.starts_with("restricted-")), "{bob}");
    let suggestion = bob["suggested_rules"]
        .as_array()
        .expect("suggested rules")
        .iter()
        .find(|r| r["content"].as_str() == Some(JS_SUGGESTED_RULE))
        .expect("the suggestion");
    assert!(suggestion["similarity_error"].is_null(), "{bob}");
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

/// Fleet P3 (`4ee42395`): three unreadable rules used to fill the whole
/// `similar_existing` page before the visibility filter ran, so a fourth
/// readable overlapping rule never reached `similar_existing` or `conflicts`
/// for a scoped caller.
#[tokio::test]
// The process-global test lock must stay held across the whole async test;
// dropping it at an await would let parallel tests race the environment.
#[allow(clippy::await_holding_lock)]
async fn task_setup_backfills_similar_and_conflicts_past_unreadable_hits() {
    let _env_guard = crate::daemon::project_root_env_test_lock();
    let root = std::env::temp_dir().join(format!("ns-setup-backfill-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
    std::fs::write(root.join("package.json"), "{}").unwrap();

    let store = store_with_namespace("webproj").await;
    let suggested = "JavaScript/TypeScript project: install from the lockfile and keep the \
                     package scripts (test, lint) green before pushing.";
    let q = StubEmbedder.embed(suggested).await.unwrap();
    let rule_payload = |content: &str, metadata: Value| MemoryPayload {
        content: content.to_string(),
        user_id: "kenton".to_string(),
        memory_type: "rule".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    // Three rows the caller may not read, each an exact vector match for the
    // suggestion, so they always take the first three slots by distance.
    for i in 0..3 {
        store
            .upsert(
                "webproj",
                &format!("restricted-{i}"),
                q.clone(),
                rule_payload(
                    suggested,
                    json!({ "pinned": true, "visible_to": ["alice"] }),
                ),
            )
            .await
            .expect("seed restricted rule");
    }
    // Four readable Golden Rules that rank below all three restricted rows
    // and above the stray seeded row, so only a backfill reaches them.
    let mut readable: Vec<(String, String)> = Vec::new();
    for i in 0..4u32 {
        let content = format!(
            "Readable project rule {i}: install dependencies cleanly {} and keep scripts green.",
            "with full lockfile verification ".repeat(8)
        );
        assert!(content.chars().count() > 160, "{content}");
        let id = format!("readable-{i}");
        store
            .upsert(
                "webproj",
                &id,
                vec![q[0] + 500.0 + (i as f32 * 100.0), q[1], q[2], q[3]],
                rule_payload(&content, json!({ "pinned": true })),
            )
            .await
            .expect("seed readable rule");
        readable.push((id, content));
    }

    let bob = setup_reply_for_reader(&store, &root, "bob").await;
    let bob_text = bob.to_string();
    for i in 0..3 {
        assert!(
            !bob_text.contains(&format!("restricted-{i}")),
            "a non-reader must not see a restricted rule: {bob}"
        );
    }

    let suggestion = bob["suggested_rules"]
        .as_array()
        .expect("suggested rules")
        .iter()
        .find(|r| r["content"].as_str() == Some(suggested))
        .unwrap_or_else(|| panic!("the package.json rule is suggested: {bob}"));
    let similar = suggestion["similar_existing"]
        .as_array()
        .expect("similar_existing");
    assert_eq!(similar.len(), 3, "backfill caps at 3 readable hits: {bob}");
    for hit in similar {
        let id = hit["id"].as_str().expect("a hit id");
        assert!(
            id.starts_with("readable-"),
            "only readable hits fill the page: {bob}"
        );
        let expected = readable
            .iter()
            .find(|(row, _)| row == id)
            .map(|(_, content)| content.as_str())
            .unwrap_or_else(|| panic!("a seeded readable rule: {id}"));
        assert_eq!(hit["content"].as_str(), Some(expected), "sent whole: {hit}");
    }

    let conflicts = bob["conflicts"].as_array().expect("conflicts list");
    for hit in similar {
        let id = hit["id"].as_str().expect("a hit id");
        let overlap = conflicts
            .iter()
            .find(|c| c["existing_id"].as_str() == Some(id))
            .unwrap_or_else(|| panic!("every page rule reaches conflicts: {bob}"));
        assert_eq!(overlap["kind"].as_str(), Some("suggested_rule_overlap"));
        assert_eq!(
            overlap["existing"].as_str(),
            hit["content"].as_str(),
            "{overlap}"
        );
    }
    assert!(
        conflicts.iter().all(|c| !c["existing_id"]
            .as_str()
            .unwrap_or_default()
            .starts_with("restricted-")),
        "no restricted rule reaches conflicts: {bob}"
    );

    std::fs::remove_dir_all(&root).ok();
}

/// task_setup quotes every matching `rule` row whole, as the ruling nudge
/// does, and any row that counts as a Golden Rule: an unpinned project rule
/// and a pinned fact are not cut to 160 characters (rule daae1465).
#[test]
fn task_setup_quotes_an_unpinned_rule_whole() {
    // The environment lock is held across the whole run without holding
    // a guard across an await: the runtime runs inside the lock.
    let _env_guard = crate::daemon::project_root_env_test_lock();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let root =
                std::env::temp_dir().join(format!("ns-setup-whole-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
            std::fs::write(root.join("package.json"), "{}").unwrap();

            let store = store_with_namespace("webproj").await;
            let rule = format!(
                "Install from the lockfile {} and never skip the package scripts before pushing.",
                "and keep the scripts green ".repeat(10)
            );
            assert!(rule.chars().count() > 160);
            let rule_id = seed_ruling_row(&store, "webproj", "rule", &rule, json!({})).await;
            // A pinned fact counts as a Golden Rule: whole too, but it is not
            // a rule, so `conflicts` leaves it out.
            let fact = format!(
                "Package notes: install from the lockfile {}end.",
                "x".repeat(200)
            );
            let pinned = json!({ "pinned": true });
            let fact_id = seed_ruling_row(&store, "webproj", "fact", &fact, pinned).await;

            let reply = setup_reply_for_reader(&store, &root, "kenton").await;
            std::fs::remove_dir_all(&root).ok();
            let similar: Vec<&Value> = reply["suggested_rules"]
                .as_array()
                .expect("suggested rules")
                .iter()
                .flat_map(|r| r["similar_existing"].as_array().into_iter().flatten())
                .collect();
            let hit = similar
                .iter()
                .find(|h| h["id"].as_str() == Some(rule_id.as_str()))
                .unwrap_or_else(|| panic!("the rule matched: {reply}"));
            assert_eq!(hit["content"].as_str(), Some(rule.as_str()), "{hit}");
            let fact_hit = similar
                .iter()
                .find(|h| h["id"].as_str() == Some(fact_id.as_str()))
                .unwrap_or_else(|| panic!("the pinned fact matched: {reply}"));
            assert_eq!(
                fact_hit["content"].as_str(),
                Some(fact.as_str()),
                "{fact_hit}"
            );
            let conflicts = reply["conflicts"].as_array().expect("conflicts list");
            let overlap = conflicts
                .iter()
                .find(|c| c["existing_id"].as_str() == Some(rule_id.as_str()))
                .unwrap_or_else(|| panic!("the overlap is listed: {reply}"));
            assert_eq!(
                overlap["existing"].as_str(),
                Some(rule.as_str()),
                "{overlap}"
            );
            let fact_id = Some(fact_id.as_str());
            assert!(
                !conflicts
                    .iter()
                    .any(|c| c["existing_id"].as_str() == fact_id),
                "{reply}"
            );
        });
}
