//! The similar-tasks list `task_create` adds to its reply: the unfinished
//! tasks the caller may read whose titles are nearest the new one. It never
//! stops a create; the agent reads the list and closes the new task itself
//! when it is a duplicate.

use crate::traits::{DedupCandidateScope, RawDistanceCandidate, RawDistanceQuery, VectorStore};
use serde_json::{Value, json};

/// The cosine at or above which an unfinished task is listed. Measured on the
/// built-in embedding model.
pub(crate) const SIMILAR_TASK_CUTOFF: f64 = 0.75;

/// How many of the nearest other unfinished tasks the lookup considers before
/// the read check, and how many it lists at most.
pub(crate) const SIMILAR_TASK_POOL: usize = 10;
pub(crate) const SIMILAR_TASKS_SHOWN: usize = 3;

/// The longest title the list carries, in bytes.
const SIMILAR_TITLE_BYTES: usize = 240;

pub(crate) const SIMILAR_TASKS_NOTE: &str = "These unfinished tasks look like the work you just filed. The new task was created. If one of them is the same work, close the new one with neurostrata_task_complete, resolution \"wont_do\" and a reason that names the other task, then work on that one. If you are not sure, ask your user. If none is the same work, carry on.";

pub(crate) const LOOKUP_FAILED: &str = "the similar-tasks lookup failed";
pub(crate) const LOOKUP_UNSUPPORTED: &str = "this store does not support the similar-tasks lookup";
pub(crate) const MODEL_UNSUPPORTED: &str =
    "the similar-tasks lookup runs only with the built-in embedding model";

/// What the lookup found for one create.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SimilarTasks {
    /// No unfinished task is close enough.
    None,
    /// These are, best first.
    Found(Vec<Value>),
    /// The lookup could not run; the text is one of the fixed messages above.
    Failed(&'static str),
}

impl SimilarTasks {
    /// Adds `similar_tasks` and `similar_tasks_note`, or `similar_tasks_error`,
    /// to a create reply. Nothing is added when no task is close enough.
    pub(crate) fn add_to(&self, reply: &mut Value) {
        let Some(obj) = reply.as_object_mut() else {
            return;
        };
        match self {
            SimilarTasks::None => {}
            SimilarTasks::Found(rows) => {
                obj.insert("similar_tasks".to_string(), json!(rows));
                obj.insert("similar_tasks_note".to_string(), json!(SIMILAR_TASKS_NOTE));
            }
            SimilarTasks::Failed(message) => {
                obj.insert("similar_tasks_error".to_string(), json!(message));
            }
        }
    }
}

/// True when the embedder is the model the cutoff was measured on: the local
/// fastembed model that resolves to `NomicEmbedTextV15`.
pub(crate) fn cutoff_applies_to(descriptor: &crate::traits::EmbeddingDescriptor) -> bool {
    descriptor.provider == "fastembed"
        && crate::embed::resolved_local_model_name(&descriptor.model)
            .eq_ignore_ascii_case(crate::embed::FALLBACK_LOCAL_MODEL_NAME)
}

/// The unfinished tasks nearest the title `vector` of the task just written
/// as `new_id`, that `principal` may read, scored by cosine. A store error
/// goes to the log; the reply gets a fixed message.
pub(crate) async fn find(
    store: &dyn VectorStore,
    embedder: &dyn crate::traits::Embedder,
    namespace: &str,
    new_id: &str,
    vector: &[f32],
    principal: &str,
) -> SimilarTasks {
    if !cutoff_applies_to(&embedder.embedding_descriptor()) {
        return SimilarTasks::Failed(MODEL_UNSUPPORTED);
    }
    let query_norm = vector_norm(vector);
    if !query_norm.is_finite() || query_norm <= 0.0 {
        tracing::warn!("task_create: the title vector is empty, zero or not finite");
        return SimilarTasks::Failed(LOOKUP_FAILED);
    }
    // One more row than the pool: the task just written is nearest to itself.
    let query = RawDistanceQuery {
        limit: SIMILAR_TASK_POOL + 1,
        scope: DedupCandidateScope::Task,
    };
    let rows = match store
        .nearest_by_raw_distance(namespace, vector.to_vec(), query)
        .await
    {
        Ok(rows) => rows,
        Err(error) => {
            if error.to_string() == crate::traits::TASK_LOOKUP_UNSUPPORTED {
                return SimilarTasks::Failed(LOOKUP_UNSUPPORTED);
            }
            tracing::warn!(error = %error, "task_create: the similar-tasks lookup failed");
            return SimilarTasks::Failed(LOOKUP_FAILED);
        }
    };
    let readable = pool(rows, new_id).into_iter().filter(|row| {
        crate::rebac::can_read_memory(principal, &row.payload.user_id, &row.payload.metadata)
    });
    let picked = pick_similar(query_norm, readable.collect());
    if picked.is_empty() {
        return SimilarTasks::None;
    }
    SimilarTasks::Found(
        picked
            .into_iter()
            .map(|(row, similarity)| {
                let (title, _) =
                    super::truncate_on_grapheme_boundary(&row.payload.content, SIMILAR_TITLE_BYTES);
                json!({
                    "id": row.id,
                    "title": title,
                    "status": super::gate::task_status_of(&row.payload.metadata).as_str(),
                    "similarity": (similarity * 100.0).round() / 100.0,
                })
            })
            .collect(),
    )
}

/// The rows the lookup considers: the nearest [`SIMILAR_TASK_POOL`] other
/// than the task just written, before the read check.
fn pool(rows: Vec<RawDistanceCandidate>, new_id: &str) -> Vec<RawDistanceCandidate> {
    rows.into_iter()
        .filter(|row| row.id != new_id)
        .take(SIMILAR_TASK_POOL)
        .collect()
}

/// Cosine between the query and a candidate, from the Euclidean distance and
/// both lengths, in f64: `(q² + r² − d²) / (2qr)`. A zero query length, or a
/// missing or zero stored length, scores 0.
pub(crate) fn cosine_of(query_norm: f64, candidate: &RawDistanceCandidate) -> f64 {
    let r = match candidate.stored_norm {
        Some(norm) if norm > 0.0 => f64::from(norm),
        _ => return 0.0,
    };
    if query_norm <= 0.0 {
        return 0.0;
    }
    let d = f64::from(candidate.raw_distance);
    (query_norm * query_norm + r * r - d * d) / (2.0 * query_norm * r)
}

/// The rows at or above [`SIMILAR_TASK_CUTOFF`] (compared before rounding),
/// best first and then by id, at most [`SIMILAR_TASKS_SHOWN`].
pub(crate) fn pick_similar(
    query_norm: f64,
    rows: Vec<RawDistanceCandidate>,
) -> Vec<(RawDistanceCandidate, f64)> {
    let mut scored: Vec<(RawDistanceCandidate, f64)> = rows
        .into_iter()
        .map(|row| {
            let score = cosine_of(query_norm, &row);
            (row, score)
        })
        .filter(|(_, score)| *score >= SIMILAR_TASK_CUTOFF)
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.id.cmp(&b.0.id)));
    scored.truncate(SIMILAR_TASKS_SHOWN);
    scored
}

/// The Euclidean length of a vector, in f64.
pub(crate) fn vector_norm(vector: &[f32]) -> f64 {
    vector
        .iter()
        .map(|x| f64::from(*x) * f64::from(*x))
        .sum::<f64>()
        .sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::MemoryPayload;

    fn candidate(id: &str, distance: f32, norm: Option<f32>) -> RawDistanceCandidate {
        RawDistanceCandidate {
            id: id.to_string(),
            raw_distance: distance,
            payload: MemoryPayload {
                content: id.to_string(),
                user_id: "agent".to_string(),
                memory_type: "task".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({}),
            },
            stored_norm: norm,
        }
    }

    #[test]
    fn the_pool_is_ten_rows_without_the_new_task() {
        let rows = (0..12)
            .map(|i| candidate(&format!("t-{i:02}"), 0.0, Some(1.0)))
            .collect();
        let ids: Vec<String> = pool(rows, "t-03").into_iter().map(|r| r.id).collect();
        assert_eq!(ids.len(), SIMILAR_TASK_POOL);
        assert!(!ids.contains(&"t-03".to_string()));
        assert_eq!(ids.last().map(String::as_str), Some("t-10"));
        let rows = (0..12)
            .map(|i| candidate(&format!("t-{i:02}"), 0.0, Some(1.0)))
            .collect();
        let ids: Vec<String> = pool(rows, "t-99").into_iter().map(|r| r.id).collect();
        assert_eq!(
            ids.last().map(String::as_str),
            Some("t-09"),
            "a new task outside the page"
        );
    }

    #[test]
    fn the_cutoff_is_inclusive() {
        // q = 1, r = 1.5, d = 1 gives exactly (1 + 2.25 - 1) / 3 = 0.75.
        let at = candidate("t-at", 1.0, Some(1.5));
        assert_eq!(cosine_of(1.0, &at), SIMILAR_TASK_CUTOFF);
        assert_eq!(pick_similar(1.0, vec![at]).len(), 1);
        let under = candidate("t-under", 1.0001, Some(1.5));
        assert!(pick_similar(1.0, vec![under]).is_empty());
    }

    #[test]
    fn a_missing_or_zero_length_scores_zero() {
        assert_eq!(cosine_of(1.0, &candidate("t", 0.1, None)), 0.0);
        assert_eq!(cosine_of(1.0, &candidate("t", 0.1, Some(0.0))), 0.0);
        assert_eq!(cosine_of(0.0, &candidate("t", 0.1, Some(1.0))), 0.0);
    }

    #[test]
    fn cosine_order_beats_distance_order() {
        // Unit at d = 0.5 scores 0.875; length 1.4 at d = 0.55 scores ~0.949.
        let near_unit = candidate("t-near", 0.50, Some(1.0));
        let far_long = candidate("t-far", 0.55, Some(1.4));
        let picked = pick_similar(1.0, vec![near_unit, far_long]);
        let ids: Vec<&str> = picked.iter().map(|(row, _)| row.id.as_str()).collect();
        assert_eq!(ids, vec!["t-far", "t-near"]);
    }

    #[test]
    fn at_most_three_are_listed_ties_by_id() {
        let rows = ["t-d", "t-b", "t-a", "t-c"]
            .iter()
            .map(|id| candidate(id, 0.0, Some(1.0)))
            .collect();
        let picked = pick_similar(1.0, rows);
        let ids: Vec<&str> = picked.iter().map(|(row, _)| row.id.as_str()).collect();
        assert_eq!(ids, vec!["t-a", "t-b", "t-c"]);
    }

    #[test]
    fn only_the_built_in_model_runs_the_lookup() {
        let descriptor = |provider: &str, model: &str| crate::traits::EmbeddingDescriptor {
            provider: provider.to_string(),
            model: model.to_string(),
            ..Default::default()
        };
        assert!(cutoff_applies_to(&descriptor(
            "fastembed",
            crate::embed::FALLBACK_LOCAL_MODEL_NAME
        )));
        assert!(!cutoff_applies_to(&descriptor(
            "openai",
            "text-embedding-3-small"
        )));
    }

    #[test]
    fn the_reply_gets_a_list_and_note_or_an_error() {
        let mut reply = json!({"id": "t-1"});
        SimilarTasks::None.add_to(&mut reply);
        assert_eq!(reply, json!({"id": "t-1"}));
        SimilarTasks::Found(vec![json!({"id": "t-0"})]).add_to(&mut reply);
        assert_eq!(reply["similar_tasks"], json!([{"id": "t-0"}]));
        assert_eq!(reply["similar_tasks_note"], json!(SIMILAR_TASKS_NOTE));
        let mut reply = json!({"id": "t-1"});
        SimilarTasks::Failed(LOOKUP_FAILED).add_to(&mut reply);
        assert_eq!(reply["similar_tasks_error"], json!(LOOKUP_FAILED));
        assert!(reply.get("similar_tasks").is_none());
    }
}
