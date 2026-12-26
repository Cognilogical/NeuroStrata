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
