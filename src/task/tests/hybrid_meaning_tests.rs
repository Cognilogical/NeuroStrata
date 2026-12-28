use super::*;

/// The rule closest by meaning among the nameable rows, with no keyword
/// in common with the note, is found only in a wider round after keyword
/// rules filled the first; the nudge still names it.
#[tokio::test]
async fn ruling_nudge_names_the_closest_rule_found_in_a_later_round() {
    let store = temp_store().await;
    store.init("MyProj").await.expect("create the schema");
    let note = "Owner: no need to wait for fork CI; builds are slow";
    let q = StubEmbedder.embed(note).await.unwrap();
    for (i, theta) in [0.02f32, 0.04].into_iter().enumerate() {
        seed_vector_row(
            &store,
            "MyProj",
            &format!("near-decision-{i}"),
            "decision",
            &format!("Quarterly roadmap themes {i}"),
            tilted_from(&q, theta),
        )
        .await;
    }
    seed_vector_row(
        &store,
        "MyProj",
        "closest-rule",
        "rule",
        "Ship releases only after a second review.",
        tilted_from(&q, 0.08),
    )
    .await;
    for i in 0..24 {
        let memory_type = if i < 4 { "rule" } else { "decision" };
        seed_vector_row(
            &store,
            "MyProj",
            &format!("both-{i}"),
            memory_type,
            &format!("wait for fork CI because builds are slow, case {i}"),
            tilted_from(&q, 0.3 + 0.01 * i as f32),
        )
        .await;
    }
    let rows = ruling_candidates(
        &emb(),
        &store,
        "MyProj",
        Some(note),
        None,
        ruling_deadline(),
    )
    .await
    .expect("a ruling note");
    let rows =
        ruling_candidates_still_nameable(&store, "MyProj", rows, None, ruling_deadline()).await;
    let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    assert!(ids.contains(&"closest-rule"), "{ids:?}");
    let nudge = ruling_nudge("t-1", Some(note), Some(&rows));
    let nudge = nudge.as_str().expect("a nudge");
    assert!(nudge.contains("closest-rule"), "{nudge}");
}

/// When a wider round brings the two closest rules and the first of them
/// fills the candidate list, the second is still taken before the cap.
#[tokio::test]
async fn ruling_nudge_keeps_both_closest_rules_when_the_list_fills() {
    let store = temp_store().await;
    store.init("MyProj").await.expect("create the schema");
    let note = "Owner: no need to wait for fork CI; builds are slow";
    let q = StubEmbedder.embed(note).await.unwrap();
    for (i, theta) in [0.02f32, 0.04].into_iter().enumerate() {
        seed_vector_row(
            &store,
            "MyProj",
            &format!("near-decision-{i}"),
            "decision",
            &format!("Quarterly roadmap themes {i}"),
            tilted_from(&q, theta),
        )
        .await;
    }
    for (id, theta) in [("closest-rule-a", 0.08f32), ("closest-rule-b", 0.10)] {
        seed_vector_row(
            &store,
            "MyProj",
            id,
            "rule",
            &format!("Ship releases only after a second review ({id})."),
            tilted_from(&q, theta),
        )
        .await;
    }
    // Eleven keyword rules fill the first round's list to one short of
    // the cap, so the second round's first closest rule fills it.
    for i in 0..24 {
        let memory_type = if i < 11 { "rule" } else { "decision" };
        seed_vector_row(
            &store,
            "MyProj",
            &format!("both-{i}"),
            memory_type,
            &format!("wait for fork CI because builds are slow, case {i}"),
            tilted_from(&q, 0.3 + 0.01 * i as f32),
        )
        .await;
    }
    let rows = ruling_candidates(
        &emb(),
        &store,
        "MyProj",
        Some(note),
        None,
        ruling_deadline(),
    )
    .await
    .expect("a ruling note");
    let rows =
        ruling_candidates_still_nameable(&store, "MyProj", rows, None, ruling_deadline()).await;
    let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    assert!(ids.contains(&"closest-rule-a"), "{ids:?}");
    assert!(ids.contains(&"closest-rule-b"), "{ids:?}");
}
/// A unit vector `theta` radians away from `q`, in the plane of `q` and
/// the last axis: cosine distance to `q` grows with `theta`.
fn tilted_from(q: &[f32], theta: f32) -> Vec<f32> {
    let norm = |v: Vec<f32>| {
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.into_iter().map(|x| x / n).collect::<Vec<f32>>()
    };
    let qn = norm(q.to_vec());
    let mut e = vec![0.0f32; qn.len()];
    *e.last_mut().unwrap() = 1.0;
    let dot: f32 = qn.iter().zip(&e).map(|(a, b)| a * b).sum();
    let o = norm(e.iter().zip(&qn).map(|(b, a)| b - dot * a).collect());
    qn.iter()
        .zip(&o)
        .map(|(a, b)| theta.cos() * a + theta.sin() * b)
        .collect()
}

async fn seed_vector_row(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    id: &str,
    memory_type: &str,
    content: &str,
    vector: Vec<f32>,
) {
    store
        .upsert(
            namespace,
            id,
            vector,
            MemoryPayload {
                content: content.to_string(),
                user_id: "owner".to_string(),
                memory_type: memory_type.to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({}),
            },
        )
        .await
        .expect("seed row");
}

/// Twelve facts that match the task text by keyword and sit near it by
/// meaning, and one rule closest by meaning with no keyword in common.
async fn meaning_context(store: &Arc<dyn VectorStore>) -> (Value, Vec<f32>) {
    store.init("probe").await.expect("init probe");
    let q = vec![0.9f32, 0.3, 0.2, 0.1];
    for i in 0..12 {
        seed_vector_row(
            store,
            "probe",
            &format!("both-{i}"),
            "fact",
            &format!("implement feature checklist step {i}"),
            tilted_from(&q, 0.3 + 0.02 * i as f32),
        )
        .await;
    }
    seed_vector_row(
        store,
        "probe",
        "closest-rule",
        "rule",
        "Ship releases only after the owner signs off.",
        tilted_from(&q, 0.01),
    )
    .await;
    let payload = MemoryPayload {
        content: "implement feature checklist".to_string(),
        user_id: "owner".to_string(),
        memory_type: "task".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    let (ctx, _) = build_task_graph_context(store, "probe", "task-1", &q, &payload).await;
    (ctx, q)
}

/// The task context cuts its hits to five; the rule closest by meaning
/// survives that cut against rows found by both lists.
#[tokio::test]
async fn task_context_keeps_the_closest_rule_by_meaning() {
    let store = temp_store().await;
    let (ctx, _) = meaning_context(&store).await;
    let ids: Vec<&str> = ctx["normative_memories"]
        .as_array()
        .expect("normative_memories array")
        .iter()
        .filter_map(|h| h["id"].as_str())
        .collect();
    assert!(ids.contains(&"closest-rule"), "{ids:?}");
}

/// Evidence serialized in a full task reply carries no ranking tag, while
/// the ordinary derivations stay.
#[tokio::test]
async fn task_context_evidence_has_no_ranking_derivations() {
    let store = temp_store().await;
    let (ctx, _) = meaning_context(&store).await;
    let text = ctx.to_string();
    assert!(!text.contains(crate::traits::MEANING_RANK_PREFIX), "{text}");
    assert!(
        !text.contains(crate::traits::MEANING_TOP_DERIVATION),
        "{text}"
    );
    assert!(text.contains("\"vector\""), "{text}");
}

/// Rules that share the note's words but lie beyond the distance floor are
/// not named: the nudge names nothing rather than three unrelated rows
/// (neurostrata-9s2a).
#[tokio::test]
async fn ruling_nudge_names_no_rule_beyond_the_distance_floor() {
    let store = temp_store().await;
    store.init("MyProj").await.expect("create the schema");
    let note = "Owner: no need to wait for fork CI; builds are slow";
    let q = StubEmbedder.embed(&ruling_query(note)).await.unwrap();
    for i in 0..6 {
        seed_vector_row(
            &store,
            "MyProj",
            &format!("far-rule-{i}"),
            "rule",
            &format!("wait for fork CI because builds are slow, case {i}"),
            tilted_from(&q, 1.4 + 0.01 * i as f32),
        )
        .await;
    }
    let rows = ruling_candidates(
        &emb(),
        &store,
        "MyProj",
        Some(note),
        None,
        ruling_deadline(),
    )
    .await
    .expect("a ruling note");
    assert!(
        rows.is_empty(),
        "{:?}",
        rows.iter().map(|r| &r.id).collect::<Vec<_>>()
    );
    let nudge = ruling_nudge("t-1", Some(note), Some(&rows));
    let nudge = nudge.as_str().expect("a nudge");
    assert!(!nudge.contains("This may change"), "{nudge}");
}

/// A rule within the floor is named and one beyond it is not, even when the
/// far one also matches the note's words.
#[tokio::test]
async fn ruling_nudge_names_the_close_rule_and_drops_the_far_one() {
    let store = temp_store().await;
    store.init("MyProj").await.expect("create the schema");
    let note = "Owner: no need to wait for fork CI; builds are slow";
    let q = StubEmbedder.embed(&ruling_query(note)).await.unwrap();
    seed_vector_row(
        &store,
        "MyProj",
        "close-rule",
        "rule",
        "Ship releases only after a second review.",
        tilted_from(&q, 0.3),
    )
    .await;
    seed_vector_row(
        &store,
        "MyProj",
        "far-rule",
        "rule",
        "wait for fork CI because builds are slow",
        tilted_from(&q, 1.4),
    )
    .await;
    let rows = ruling_candidates(
        &emb(),
        &store,
        "MyProj",
        Some(note),
        None,
        ruling_deadline(),
    )
    .await
    .expect("a ruling note");
    let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["close-rule"], "{ids:?}");
}

/// The search runs on the ruling sentence, not on the rest of a status note.
#[test]
fn ruling_query_is_the_ruling_clause_alone() {
    let note = "HANDOFF 15:52Z. Pool ok, gate 32, main e642c2e0a unchanged. Fork CI green. \
                The owner said keep the board in one file.";
    assert_eq!(
        ruling_query(note),
        "The owner said keep the board in one file."
    );
}

/// The whole sentence is searched, so a subject before the marker stays.
#[test]
fn ruling_query_keeps_the_subject_before_the_marker() {
    let note = "Pool ok. Release notes stay in one file, the owner said.";
    assert_eq!(
        ruling_query(note),
        "Release notes stay in one file, the owner said."
    );
}

/// Status sentences after the ruling on the same line are left out.
#[test]
fn ruling_query_leaves_out_status_after_the_ruling() {
    let note = "The owner said keep the board in one file. HANDOFF 15:52Z. Pool ok, gate 32.";
    assert_eq!(
        ruling_query(note),
        "The owner said keep the board in one file."
    );
}

/// Every sentence that reads as a ruling is searched, also a second one
/// with the same marker.
#[test]
fn ruling_query_keeps_a_second_ruling_with_the_same_marker() {
    let note = "Owner said thanks.\nOwner said retain the audit index.";
    let query = ruling_query(note);
    assert!(
        query.contains("Owner said retain the audit index."),
        "{query}"
    );
}

/// Many ruling sentences together stay within the embed input cap.
#[test]
fn ruling_query_is_capped() {
    let note = (0..20)
        .map(|i| format!("Owner said rule {i} {}", "x".repeat(150)))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(ruling_query(&note).chars().count() <= RULING_NOTE_MAX_CHARS);
}

/// A ruling followed by a list keeps the list.
#[test]
fn ruling_query_keeps_the_list_after_a_colon() {
    let note = "Pool ok.\nOwner ruled:\n- keep release notes in one file\n- no changelog bullet\n\nGate 32.";
    let query = ruling_query(note);
    assert!(query.contains("keep release notes in one file"), "{query}");
    assert!(query.contains("no changelog bullet"), "{query}");
    assert!(!query.contains("Gate 32"), "{query}");
}

/// An abbreviation or a wrapped line does not cut the ruling short.
#[test]
fn ruling_query_reads_through_abbreviations_and_wrapped_lines() {
    assert_eq!(
        ruling_query("Owner said use e.g. one board file. Pool ok."),
        "Owner said use e.g. one board file."
    );
    let query = ruling_query("Database migration completed. No need to\nrerun CI.");
    assert!(query.contains("rerun CI"), "{query}");
    assert!(!query.contains("Database migration"), "{query}");
}

/// A sentence longer than the cap is searched from its ruling marker.
#[test]
fn ruling_query_starts_an_overlong_sentence_at_its_marker() {
    let note = format!("{} owner said keep the index", "x ".repeat(1100));
    let query = ruling_query(&note);
    assert!(query.starts_with("owner said keep the index"), "{query}");
}

/// A ruling list keeps every item, also items with their own full stops.
#[test]
fn ruling_query_keeps_punctuated_list_items() {
    let query =
        ruling_query("Owner ruled:\n- Keep release notes together.\n- Require signed releases.");
    assert!(query.contains("Require signed releases."), "{query}");
}

/// Under a header that is not a ruling, only the ruling item is searched.
#[test]
fn ruling_query_takes_only_the_ruling_item_under_a_plain_header() {
    let note =
        "Done:\n- fixed auth timeout\n- bumped LadybugDB schema\n- owner wants one board file";
    assert_eq!(ruling_query(note), "- owner wants one board file");
}

/// A ruling cut short by a line break keeps a continuation that starts in
/// upper case.
#[test]
fn ruling_query_joins_an_upper_case_continuation() {
    let query = ruling_query("Owner wants\nCI checks required before release.");
    assert!(
        query.contains("CI checks required before release."),
        "{query}"
    );
}

/// A blank line ends the ruling, even before a lower-case paragraph.
#[test]
fn ruling_query_stops_at_a_blank_line() {
    let query = ruling_query("Owner said wait\n\nmigration completed successfully");
    assert!(!query.contains("migration"), "{query}");
}

/// "etc." before a capital ends the sentence.
#[test]
fn ruling_query_ends_at_etc_before_a_capital() {
    assert_eq!(
        ruling_query("Owner said drop A, B, etc. Gate 32 green."),
        "Owner said drop A, B, etc."
    );
}

/// A ruling header followed by plain lines or wrapped items keeps them all,
/// and a status sentence before the header is left out.
#[test]
fn ruling_query_keeps_lines_and_wrapped_items_under_a_ruling_header() {
    assert_eq!(
        ruling_query("Owner ruled:\nRequire signed releases."),
        "Owner ruled:\nRequire signed releases."
    );
    let query =
        ruling_query("Owner ruled:\n- Keep release notes\n  together.\n- Require signed releases.");
    assert!(query.contains("together."), "{query}");
    assert!(query.contains("Require signed releases."), "{query}");
    assert_eq!(
        ruling_query("Database migration completed. Owner ruled:\n- Require signed releases."),
        "Owner ruled:\n- Require signed releases."
    );
}

/// A short complete ruling does not take in the next status line.
#[test]
fn ruling_query_leaves_out_the_line_after_a_complete_short_ruling() {
    assert_eq!(
        ruling_query("Owner OK\nRebased on main, CI 4412 failed"),
        "Owner OK"
    );
    assert_eq!(
        ruling_query("Owner OK\nrebased database migration, CI failed"),
        "Owner OK"
    );
    assert!(!ends_at_open_marker("Still undecided on"));
}

/// A lower-case ruling line does not take in the status line before it.
#[test]
fn ruling_query_keeps_a_lower_case_ruling_line_on_its_own() {
    assert_eq!(
        ruling_query("Database migration completed\nowner wants signed releases"),
        "owner wants signed releases"
    );
}

/// A ruling joined across an open marker stays a ruling, so the status lines
/// after it stay out.
#[test]
fn ruling_query_keeps_status_out_after_a_wrapped_ruling() {
    assert_eq!(
        ruling_query("No need to\nrerun CI\nrebased on main, database migration finished"),
        "No need to\nrerun CI"
    );
    assert_eq!(
        ruling_query("Owner wants\nsigned releases\nmigration completed"),
        "Owner wants\nsigned releases"
    );
}

/// A ruling line keeps a status line ending in a comma out.
#[test]
fn ruling_query_keeps_a_comma_status_line_out() {
    assert_eq!(
        ruling_query("Rebased on main,\nowner wants signed releases"),
        "owner wants signed releases"
    );
}

/// A list under a marker that ends its line keeps every item, numbered or
/// not, and a status sentence before the marker stays out.
#[test]
fn ruling_query_keeps_every_item_under_an_open_marker() {
    let query = ruling_query("Owner wants\n- signed releases\n- no changelog");
    assert_eq!(query, "Owner wants\n- signed releases\n- no changelog");
    let query = ruling_query("Pool ok. Owner wants\n1. Signed releases\n2. No changelog");
    assert_eq!(query, "Owner wants\n1. Signed releases\n2. No changelog");
}

/// A list under a ruling ends at the first line that is neither an item nor
/// indented: wrapped and multi-sentence items stay, a status line right
/// under the list stays out, and a ruling after the list is still read.
#[test]
fn ruling_query_ends_a_ruling_list_at_its_last_item() {
    assert_eq!(
        ruling_query(
            "Owner wants\n- signed releases\n- no changelog\nDatabase migration completed."
        ),
        "Owner wants\n- signed releases\n- no changelog"
    );
    assert_eq!(
        ruling_query("Owner ruled:\n- one file\nGate 32 green, pool ok"),
        "Owner ruled:\n- one file"
    );
    assert_eq!(
        ruling_query("Owner ruled:\n- signed releases\nmigration completed"),
        "Owner ruled:\n- signed releases"
    );
    assert_eq!(
        ruling_query("Owner wants\n- signed\n  releases\n- mandatory CI"),
        "Owner wants\n- signed\n  releases\n- mandatory CI"
    );
    assert_eq!(
        ruling_query("Owner wants\n- Sign releases. Check signatures.\n- Require CI"),
        "Owner wants\n- Sign releases. Check signatures.\n- Require CI"
    );
    assert_eq!(
        ruling_query("Owner ruled:\n- one file\nOwner said keep CI."),
        "Owner ruled:\n- one file\nOwner said keep CI."
    );
}

/// A negated marker over a list does not take the list; a ruling item in
/// it is still read on its own.
#[test]
fn ruling_query_leaves_a_list_under_a_negated_marker_out() {
    assert_eq!(
        ruling_query("Not sure what owner wants\n- Database migrated\n- Owner said require CI"),
        "- Owner said require CI"
    );
    let query =
        ruling_query("Not sure what owner wants\n- Owner said require CI\n- Database migrated");
    assert!(!query.contains("Database migrated"), "{query}");
    assert!(query.contains("Owner said require CI"), "{query}");
    let query = ruling_query(
        "Decided to ship, not sure what owner wants\n- Database migrated\n- Backups completed",
    );
    assert!(!query.contains("Backups completed"), "{query}");
}

/// Text joined onto the marker's line after its list ends is still read.
#[test]
fn ruling_query_reads_a_ruling_joined_after_a_list() {
    let query = ruling_query("Owner wants\n- Verify what owner said\nOwner ruled: require CI.");
    assert!(query.contains("Owner ruled: require CI."), "{query}");
}

/// A note of many ruling lists in one paragraph is read in linear time.
#[test]
fn ruling_query_reads_many_ruling_lists_quickly() {
    let note = "Owner ruled:\n- require CI\n".repeat(20_000);
    let started = std::time::Instant::now();
    let query = ruling_query(&note);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(query.starts_with("Owner ruled:\n- require CI"), "{query}");
}

/// An overlong ruling is cut from its earliest marker.
#[test]
fn ruling_query_cuts_an_overlong_ruling_at_its_earliest_marker() {
    let note = format!(
        "Owner wants signed releases {} decided today",
        "x ".repeat(1_100)
    );
    assert!(
        ruling_query(&note).starts_with("Owner wants signed releases"),
        "{}",
        &ruling_query(&note)[..80]
    );
}

/// "vs." never ends the sentence.
#[test]
fn ruling_query_reads_through_vs() {
    assert_eq!(
        ruling_query("Owner said prefer A vs. B. Gate 32 green."),
        "Owner said prefer A vs. B."
    );
}

/// A long note of joined lower-case lines is read in linear time.
#[test]
fn note_sentences_reads_a_long_joined_note_quickly() {
    let note = format!("{}Owner OK", "progress\n".repeat(20_000));
    let started = std::time::Instant::now();
    let query = ruling_query(&note);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(query.contains("Owner OK"), "{query}");
}

/// A version or an id inside a sentence does not end it.
#[test]
fn note_sentences_do_not_split_inside_versions() {
    assert_eq!(
        note_sentences("Owner said use 0.24.1 now. Pool ok"),
        vec!["Owner said use 0.24.1 now.", "Pool ok"]
    );
}

/// A store that cannot measure embedding distance names nothing, even for a
/// rule its search returns: an unmeasured row is never named as related.
#[tokio::test]
async fn ruling_nudge_names_nothing_without_a_distance_measure() {
    let store: Arc<dyn VectorStore> = Arc::new(crate::guard::testkit::MockStore::new());
    let note = "Owner: no need to wait for fork CI; builds are slow";
    let q = StubEmbedder.embed(&ruling_query(note)).await.unwrap();
    seed_vector_row(
        &store,
        "MyProj",
        "same-rule",
        "rule",
        "wait for fork CI because builds are slow",
        q.clone(),
    )
    .await;
    let hits = store.search("MyProj", q, 20, false, false).await.unwrap();
    assert!(
        hits.iter().any(|r| r.id == "same-rule"),
        "the mock search returns the rule"
    );
    let rows = ruling_candidates(
        &emb(),
        &store,
        "MyProj",
        Some(note),
        None,
        ruling_deadline(),
    )
    .await
    .expect("a ruling note");
    assert!(
        rows.is_empty(),
        "{:?}",
        rows.iter().map(|r| &r.id).collect::<Vec<_>>()
    );
}
