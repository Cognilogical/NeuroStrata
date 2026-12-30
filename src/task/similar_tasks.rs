//! The duplicate check `task_create` runs before it writes a task: the
//! readable unfinished tasks nearest the new title, scored by cosine.

use crate::traits::{RawDistanceCandidate, RawDistanceQuery, VectorStore};

/// The cosine at or above which an unfinished task counts as the same work.
/// Measured on the built-in embedding model; see the design document.
pub(crate) const SIMILAR_TASK_CUTOFF: f64 = 0.75;

/// How many rows the check reads, and how many it names at most.
pub(crate) const SIMILAR_TASK_POOL: usize = 10;
pub(crate) const SIMILAR_TASKS_SHOWN: usize = 3;

/// The rows nearest `vector` that `principal` may read, nearest first: one
/// store call for `query.limit` rows, then the ReBAC check. It applies no id
/// rule, so it serves memory ids as well as task ids.
pub(crate) async fn nearest_readable(
    store: &dyn VectorStore,
    namespace: &str,
    vector: &[f32],
    query: RawDistanceQuery,
    principal: &str,
) -> anyhow::Result<Vec<RawDistanceCandidate>> {
    let rows = store
        .nearest_by_raw_distance(namespace, vector.to_vec(), query)
        .await?;
    Ok(rows
        .into_iter()
        .filter(|row| {
            crate::rebac::can_read_memory(principal, &row.payload.user_id, &row.payload.metadata)
        })
        .collect())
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

/// The rows that count as the same work: plain task ids only, cosine at or
/// above [`SIMILAR_TASK_CUTOFF`] (compared before any rounding), best first
/// and then by id, at most [`SIMILAR_TASKS_SHOWN`].
pub(crate) fn pick_similar(
    query_norm: f64,
    rows: Vec<RawDistanceCandidate>,
) -> Vec<(RawDistanceCandidate, f64)> {
    let mut scored: Vec<(RawDistanceCandidate, f64)> = rows
        .into_iter()
        .filter(|row| crate::domain::is_plain_task_id(&row.id))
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

/// What the duplicate check decided.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CheckOutcome {
    /// Nothing looks like the same work.
    Clear,
    /// These unfinished tasks look like the same work, best first.
    Held(Vec<SimilarTask>),
    /// The check could not run; the write goes ahead. The text is one of the
    /// fixed messages below, never a store error.
    Failed(&'static str),
}

/// One unfinished task named in a held reply.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct SimilarTask {
    pub id: String,
    pub title: String,
    pub status: String,
    pub similarity: f64,
}

pub(crate) const LOOKUP_FAILED: &str = "lookup failed";
pub(crate) const LOOKUP_UNSUPPORTED: &str = "store does not support the lookup";
pub(crate) const MODEL_UNSUPPORTED: &str = "embedding model not supported";
pub(crate) const PARENT_CHAIN_UNREADABLE: &str = "parent chain could not be read";

/// The longest title a held reply carries, in bytes.
const SIMILAR_TITLE_BYTES: usize = 240;

/// True when the embedder is the model the cutoff was measured on: the local
/// fastembed model that resolves to `NomicEmbedTextV15` (its fallback too).
pub(crate) fn cutoff_applies_to(descriptor: &crate::traits::EmbeddingDescriptor) -> bool {
    descriptor.provider == "fastembed"
        && crate::embed::resolved_local_model_name(&descriptor.model)
            .eq_ignore_ascii_case(crate::embed::FALLBACK_LOCAL_MODEL_NAME)
}

/// The duplicate check `task_create` runs before it writes: the readable
/// unfinished tasks nearest the new title's `vector`, the new task's parent
/// chain left out, scored by cosine. Never fails the create: any problem is
/// `Failed` with a fixed message, and the store's own error goes to the log.
pub(crate) async fn check_similar_tasks(
    store: &std::sync::Arc<dyn VectorStore>,
    embedder: &dyn crate::traits::Embedder,
    namespace: &str,
    vector: &[f32],
    effective_parent: Option<&str>,
    principal: &str,
) -> CheckOutcome {
    if !cutoff_applies_to(&embedder.embedding_descriptor()) {
        return CheckOutcome::Failed(MODEL_UNSUPPORTED);
    }
    // A zero or non-finite title vector scores nothing, so it would pass as
    // Clear; report it as a failed check instead.
    let query_norm = vector_norm(vector);
    if !query_norm.is_finite() || query_norm <= 0.0 {
        tracing::warn!("task_create: the title vector is zero or not finite");
        return CheckOutcome::Failed(LOOKUP_FAILED);
    }
    let exclude_ids = match effective_parent {
        Some(parent) => match super::ancestor_ids_for_check(store, namespace, parent).await {
            Ok(ids) => ids,
            Err(()) => return CheckOutcome::Failed(PARENT_CHAIN_UNREADABLE),
        },
        None => Vec::new(),
    };
    let query = RawDistanceQuery {
        limit: SIMILAR_TASK_POOL,
        scope: crate::traits::DedupCandidateScope::Task,
        exclude_ids,
    };
    let rows = match nearest_readable(store.as_ref(), namespace, vector, query, principal).await {
        Ok(rows) => rows,
        Err(error) => {
            if error
                .downcast_ref::<crate::traits::TaskLookupUnsupported>()
                .is_some()
            {
                return CheckOutcome::Failed(LOOKUP_UNSUPPORTED);
            }
            tracing::warn!(error = %error, "task_create: the duplicate lookup failed");
            return CheckOutcome::Failed(LOOKUP_FAILED);
        }
    };
    let picked = pick_similar(query_norm, rows);
    if picked.is_empty() {
        return CheckOutcome::Clear;
    }
    CheckOutcome::Held(
        picked
            .into_iter()
            .map(|(row, similarity)| {
                let (title, _) =
                    super::truncate_on_grapheme_boundary(&row.payload.content, SIMILAR_TITLE_BYTES);
                let status = super::gate::stored_task_status(&row.payload.metadata)
                    .map(|status| status.as_str().to_string())
                    .unwrap_or_default();
                SimilarTask {
                    id: row.id,
                    title: title.to_string(),
                    status,
                    similarity,
                }
            })
            .collect(),
    )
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
    use serde_json::json;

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
    fn cosine_threshold_fixtures() {
        // q = 1, r = 1.5, d = 1 gives exactly (1 + 2.25 - 1) / 3 = 0.75, all
        // exact in f32 and f64: the inclusive cutoff keeps it.
        let at = candidate("t-at", 1.0, Some(1.5));
        assert_eq!(cosine_of(1.0, &at), SIMILAR_TASK_CUTOFF);
        assert_eq!(pick_similar(1.0, vec![at]).len(), 1, "exactly 0.75 counts");
        let just_under = candidate("t-under", 1.0001, Some(1.5));
        assert!(cosine_of(1.0, &just_under) < SIMILAR_TASK_CUTOFF);
        assert!(
            pick_similar(1.0, vec![just_under]).is_empty(),
            "just under 0.75 does not count"
        );
        assert_eq!(cosine_of(1.0, &candidate("t-same", 0.0, Some(1.0))), 1.0);
    }

    #[test]
    fn missing_or_zero_norm_scores_zero() {
        assert_eq!(cosine_of(1.0, &candidate("t", 0.1, None)), 0.0);
        assert_eq!(cosine_of(1.0, &candidate("t", 0.1, Some(0.0))), 0.0);
        assert_eq!(cosine_of(0.0, &candidate("t", 0.1, Some(1.0))), 0.0);
    }

    #[test]
    fn cosine_order_beats_distance_order() {
        // A longer stored vector can be farther by distance but better aligned:
        // unit at d = 0.5 scores 0.875; length 1.4 at d = 0.55 scores ~0.949.
        let near_unit = candidate("t-near", 0.50, Some(1.0));
        let far_long = candidate("t-far", 0.55, Some(1.4));
        assert!(cosine_of(1.0, &far_long) > cosine_of(1.0, &near_unit));
        let picked = pick_similar(1.0, vec![near_unit, far_long]);
        let ids: Vec<&str> = picked.iter().map(|(row, _)| row.id.as_str()).collect();
        assert_eq!(ids, vec!["t-far", "t-near"]);
    }

    #[test]
    fn pick_similar_drops_non_plain_ids() {
        let picked = pick_similar(
            1.0,
            vec![
                candidate("ns::t-1", 0.0, Some(1.0)),
                candidate("t-2 ", 0.0, Some(1.0)),
                candidate("t-3", 0.0, Some(1.0)),
            ],
        );
        let ids: Vec<&str> = picked.iter().map(|(row, _)| row.id.as_str()).collect();
        assert_eq!(ids, vec!["t-3"]);
    }

    #[test]
    fn pick_similar_keeps_three_ties_by_id() {
        let rows = ["t-d", "t-b", "t-a", "t-c"]
            .iter()
            .map(|id| candidate(id, 0.0, Some(1.0)))
            .collect();
        let picked = pick_similar(1.0, rows);
        let ids: Vec<&str> = picked.iter().map(|(row, _)| row.id.as_str()).collect();
        assert_eq!(ids, vec!["t-a", "t-b", "t-c"]);
    }

    #[test]
    fn vector_norm_is_euclidean() {
        assert!((vector_norm(&[3.0, 4.0]) - 5.0).abs() < 1e-12);
    }
}
