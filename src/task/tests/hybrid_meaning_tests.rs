use super::*;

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
