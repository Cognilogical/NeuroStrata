use super::bare_id_of;
use super::MAX_NORMATIVE_DISTANCE;
use crate::traits::SearchResult;

/// Normative memory types that the recall path reserves result slots for.
/// Stated once here so the search ranker and the task gate can agree on the
/// same predicate (see the FEATURE-4 provenance contract in `src/traits.rs`).
pub(super) const NORMATIVE_MEMORY_TYPES: [&str; 6] =
    ["rule", "fact", "decision", "procedure", "thesis", "concept"];

/// Maximum normative slots reserved in a search result, capped at half the
/// limit rounded up so structural evidence always keeps at least half the slots.
pub(super) fn normative_slot_limit(limit: usize) -> usize {
    usize::min(3, limit.div_ceil(2))
}

/// Reserve up to `normative_slot_limit(limit)` slots for normative memories
/// (`rule`/`fact`/`decision`/`procedure`) that pass `MAX_NORMATIVE_DISTANCE`,
/// filling remaining slots up to `limit` from `non_normative` (and any leftover
/// normative candidates when `non_normative` has fewer than `remaining` items).
pub(super) fn reserve_normative_slots(
    candidates: Vec<SearchResult>,
    limit: usize,
) -> Vec<SearchResult> {
    if limit < 3 {
        return candidates.into_iter().take(limit).collect();
    }
    let normative_limit = normative_slot_limit(limit);
    let mut normative: Vec<SearchResult> = Vec::new();
    let mut non_normative: Vec<SearchResult> = Vec::new();
    for r in candidates {
        let is_normative = NORMATIVE_MEMORY_TYPES.contains(&r.payload.memory_type.as_str())
            && r.score <= MAX_NORMATIVE_DISTANCE;
        if is_normative {
            normative.push(r);
        } else {
            non_normative.push(r);
        }
    }
    let mut reserved: Vec<SearchResult> = Vec::new();
    let mut normative_iter = normative.into_iter();
    for r in normative_iter.by_ref().take(normative_limit) {
        reserved.push(r);
    }
    let remaining = limit.saturating_sub(reserved.len());
    reserved.extend(non_normative.into_iter().take(remaining));
    if reserved.len() < limit {
        let extra = limit - reserved.len();
        reserved.extend(normative_iter.take(extra));
    }
    reserved
}
