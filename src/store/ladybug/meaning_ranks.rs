//! Meaning-rank helpers: a temporary sibling of `search.rs` until `#886` folds them into `search/rank.rs`.
use super::{bare_id_of, SearchResult, MAX_NORMATIVE_DISTANCE, NORMATIVE_MEMORY_TYPES};

/// Records each direct match's vector rank on its DirectMatch evidence
/// (`MEANING_RANK_PREFIX`), replacing an earlier one, so that
/// `reserve_normative_and_expansion_slots` can keep the closest rows by
/// meaning among whatever candidates reach it, including after the search
/// handler's filters.
pub(crate) fn annotate_meaning_ranks(
    results: &mut [SearchResult],
    vec_rank_by_id: &std::collections::HashMap<String, (usize, f32)>,
) {
    for r in results.iter_mut() {
        if let Some(&(rank, _)) = vec_rank_by_id.get(&r.id) {
            set_meaning_rank(r, rank);
        }
    }
}

fn direct_evidence_mut(r: &mut SearchResult) -> Option<&mut crate::traits::SearchEvidence> {
    r.evidence
        .as_mut()?
        .iter_mut()
        .find(|e| e.kind == crate::traits::EvidenceKind::DirectMatch)
}

fn set_meaning_rank(r: &mut SearchResult, rank: usize) {
    if let Some(ev) = direct_evidence_mut(r) {
        ev.derivation
            .retain(|d| !d.starts_with(crate::traits::MEANING_RANK_PREFIX));
        ev.derivation
            .push(format!("{}{rank}", crate::traits::MEANING_RANK_PREFIX));
    }
}

fn set_meaning_top(r: &mut SearchResult, on: bool) {
    if let Some(ev) = direct_evidence_mut(r) {
        ev.derivation
            .retain(|d| d != crate::traits::MEANING_TOP_DERIVATION);
        if on {
            ev.derivation
                .push(crate::traits::MEANING_TOP_DERIVATION.to_string());
        }
    }
}

pub(crate) fn is_meaning_top(r: &SearchResult) -> bool {
    crate::traits::is_meaning_top(&r.evidence)
}

/// Two-pool slot reservation (`neurostrata-5xjo` §4.3), backed by the formally
/// verified `crate::formal_kernel::allocate_hybrid_slots` allocator:
/// 0. The `MEANING_KEPT` candidates with the best recorded meaning rank
///    (`annotate_meaning_ranks`) take their places first and are tagged
///    `MEANING_TOP_DERIVATION`; a kept normative row counts against quota 1,
///    and the quotas below fill what is left of `limit`.
/// 1. Primary Normative Quota (`normative_slot_limit(limit)`) for `DirectMatch`
///    normative rows (`rule`, `fact`, `decision`, `procedure`) passing `MAX_NORMATIVE_DISTANCE`.
/// 2. Graph-Expansion Quota for graph-expanded rows
///    (`OneHop`, `EpisodeSibling`, `Governs2hop`), prioritizing `GOVERNS` edges.
/// 3. Remaining Slots filled in ascending hybrid distance order across all leftover
///    candidates, deduplicated by logical ID (`bare_id_of`).
///
/// The returned page is sorted by blended score, so a kept row is sure of a
/// place but not of the first one.
pub(super) fn reserve(candidates: Vec<SearchResult>, limit: usize) -> Vec<SearchResult> {
    if limit == 0 {
        return Vec::new();
    }
    // The meaning rank a row needs to be kept: the `MEANING_KEPT`-th best
    // rank among logical ids (none when fewer are ranked, so every rank is kept). A
    // graph-only twin gives way only to a direct twin that will be kept.
    let kept_rank_limit = {
        let mut best: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for r in &candidates {
            if let Some(rank) = crate::traits::meaning_rank(&r.evidence) {
                let logical = bare_id_of(&r.id).unwrap_or_else(|| r.id.clone());
                best.entry(logical)
                    .and_modify(|b| *b = (*b).min(rank))
                    .or_insert(rank);
            }
        }
        let mut ranks: Vec<usize> = best.into_values().collect();
        ranks.sort_unstable();
        ranks
            .get(crate::traits::MEANING_KEPT.saturating_sub(1))
            .copied()
    };
    let mut deduped: Vec<SearchResult> = Vec::with_capacity(candidates.len());
    let mut seen_logical: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for r in candidates {
        let logical = bare_id_of(&r.id).unwrap_or_else(|| r.id.clone());
        match seen_logical.get(&logical) {
            None => {
                seen_logical.insert(logical, deduped.len());
                deduped.push(r);
            }
            // Dedupe keeps the better-scored twin; it inherits the better
            // meaning rank, and a twin found only through the graph gives way
            // to a direct twin that will be kept, so dedupe never drops the
            // guarantee.
            Some(&kept) => {
                if let Some(rank) = crate::traits::meaning_rank(&r.evidence) {
                    if !crate::traits::is_direct_match(&deduped[kept].evidence) {
                        if kept_rank_limit.is_none_or(|l| rank <= l) {
                            deduped[kept] = r;
                        }
                    } else if crate::traits::meaning_rank(&deduped[kept].evidence)
                        .is_none_or(|k| rank < k)
                    {
                        set_meaning_rank(&mut deduped[kept], rank);
                    }
                }
            }
        }
    }

    // Keep the `MEANING_KEPT` best meaning ranks among the candidates that
    // reached this call; a tag from an earlier reservation is recomputed.
    let mut by_rank: Vec<(usize, usize)> = deduped
        .iter()
        .enumerate()
        .filter_map(|(i, r)| crate::traits::meaning_rank(&r.evidence).map(|rank| (rank, i)))
        .collect();
    by_rank.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| deduped[a.1].id.cmp(&deduped[b.1].id))
    });
    let keep: std::collections::HashSet<usize> = by_rank
        .into_iter()
        .take(crate::traits::MEANING_KEPT)
        .map(|(_, i)| i)
        .collect();
    for (i, r) in deduped.iter_mut().enumerate() {
        set_meaning_top(r, keep.contains(&i));
    }
    let (mut pinned, deduped): (Vec<SearchResult>, Vec<SearchResult>) =
        deduped.into_iter().partition(is_meaning_top);
    // Best rank first, so a page shorter than `MEANING_KEPT` keeps rank 1.
    pinned.sort_by(|a, b| {
        crate::traits::meaning_rank(&a.evidence)
            .cmp(&crate::traits::meaning_rank(&b.evidence))
            .then_with(|| a.id.cmp(&b.id))
    });
    let pinned: Vec<SearchResult> = pinned.into_iter().take(limit).collect();
    let cap = limit - pinned.len();
    // A kept rule or fact uses one of the normative places, even one past
    // `MAX_NORMATIVE_DISTANCE`, so the page keeps the same room for code and
    // documents as before, e.g. an exact symbol found only by the keyword list.
    let pinned_normative = pinned
        .iter()
        .filter(|r| NORMATIVE_MEMORY_TYPES.contains(&r.payload.memory_type.as_str()))
        .count();

    let mut normative_primaries: Vec<SearchResult> = Vec::new();
    let mut expansions: Vec<SearchResult> = Vec::new();
    let mut other_primaries: Vec<SearchResult> = Vec::new();

    for r in deduped {
        let is_direct = crate::traits::is_direct_match(&r.evidence);
        let is_expansion = !is_direct
            && r.evidence.as_ref().is_some_and(|evs| {
                evs.iter().any(|e| {
                    matches!(
                        e.kind,
                        crate::traits::EvidenceKind::OneHop
                            | crate::traits::EvidenceKind::EpisodeSibling
                            | crate::traits::EvidenceKind::Governs2hop
                    )
                })
            });
        if is_expansion {
            expansions.push(r);
        } else if is_direct
            && NORMATIVE_MEMORY_TYPES.contains(&r.payload.memory_type.as_str())
            && r.score <= MAX_NORMATIVE_DISTANCE
        {
            normative_primaries.push(r);
        } else {
            other_primaries.push(r);
        }
    }

    // Prioritize GOVERNS rules and lower hybrid distance within the expansion pool.
    expansions.sort_by(|a, b| {
        let a_gov = a.evidence.as_ref().is_some_and(|evs| {
            evs.iter().any(|e| {
                e.kind == crate::traits::EvidenceKind::Governs2hop
                    || e.path.iter().any(|edge| edge.relation == "GOVERNS")
            })
        });
        let b_gov = b.evidence.as_ref().is_some_and(|evs| {
            evs.iter().any(|e| {
                e.kind == crate::traits::EvidenceKind::Governs2hop
                    || e.path.iter().any(|edge| edge.relation == "GOVERNS")
            })
        });
        b_gov
            .cmp(&a_gov)
            .then_with(|| a.score.total_cmp(&b.score))
            .then_with(|| a.id.cmp(&b.id))
    });

    let alloc = crate::formal_kernel::allocate_hybrid_slots(
        limit as u32,
        (normative_primaries.len() + pinned_normative) as u32,
        expansions.len() as u32,
        other_primaries.len() as u32,
    );

    // Kept rows take their places first: the linked-row quota is honored next,
    // then what the kept rows left of the normative quota, each within what is
    // left of `limit`.
    let exp_take = (alloc.expansion_taken as usize).min(cap);
    let norm_take = (alloc.normative_taken as usize)
        .saturating_sub(pinned_normative)
        .min(normative_primaries.len())
        .min(cap - exp_take);

    let mut norm_iter = normative_primaries.into_iter();
    let mut exp_iter = expansions.into_iter();
    let mut reserved: Vec<SearchResult> = Vec::with_capacity(limit);
    reserved.extend(pinned);

    for r in norm_iter.by_ref().take(norm_take) {
        reserved.push(r);
    }
    for r in exp_iter.by_ref().take(exp_take) {
        reserved.push(r);
    }

    let mut leftover: Vec<SearchResult> = Vec::new();
    leftover.extend(norm_iter);
    leftover.extend(other_primaries);
    leftover.extend(exp_iter);
    leftover.sort_by(|a, b| a.score.total_cmp(&b.score).then_with(|| a.id.cmp(&b.id)));

    let fill = limit.saturating_sub(reserved.len());
    reserved.extend(leftover.into_iter().take(fill));
    reserved.sort_by(|a, b| a.score.total_cmp(&b.score).then_with(|| a.id.cmp(&b.id)));
    reserved
}
