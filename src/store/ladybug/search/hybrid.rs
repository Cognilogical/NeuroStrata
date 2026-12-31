use crate::store::ladybug::LadybugStore;
use crate::store::ladybug::SearchResult;

/// How many links reach a row for hybrid fusion: the expansion's
/// co-occurrence count when the row came from expansion, else the stored
/// count, else its declared edges plus its access count.
fn graph_co_count(sr: &SearchResult, exp_co: Option<usize>) -> u64 {
    let co_from_meta = sr
        .payload
        .metadata
        .get("co_occurrence_count")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if let Some(exp_co) = exp_co {
        exp_co as u64
    } else if co_from_meta > 0 {
        co_from_meta as u64
    } else {
        let declared_edges: usize = ["governs", "relates_to", "contained_by"]
            .iter()
            .filter_map(|k| {
                sr.payload
                    .metadata
                    .get(*k)
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
            })
            .sum();
        let access = sr
            .payload
            .metadata
            .get("access_count")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        (declared_edges as i64 + access).max(0) as u64
    }
}

/// The names a row answers to for the hybrid symbol match.
fn candidate_symbols(sr: &SearchResult) -> Vec<String> {
    let mut candidate_symbols: Vec<String> = Vec::new();
    if let Some(sym) = sr.payload.metadata.get("symbol").and_then(|v| v.as_str()) {
        candidate_symbols.push(sym.to_string());
    }
    if let Some(syms) = sr
        .payload
        .metadata
        .get("symbols")
        .and_then(|v| v.as_array())
    {
        for s in syms {
            if let Some(st) = s.as_str() {
                candidate_symbols.push(st.to_string());
            }
        }
    }
    if let Some(governs) = sr
        .payload
        .metadata
        .get("governs")
        .and_then(|v| v.as_array())
    {
        for g in governs {
            if let Some(gt) = g.as_str() {
                candidate_symbols.push(gt.to_string());
            }
        }
    }
    if !sr.payload.location.is_empty() {
        candidate_symbols.push(sr.payload.location.clone());
    }
    candidate_symbols.push(sr.id.clone());
    candidate_symbols
}

/// The fused hybrid distance of one row from its vector, lexical, graph and
/// symbol evidence.
pub(super) fn hybrid_distance(
    sr: &SearchResult,
    vec_info: Option<(usize, f32)>,
    lex_info: Option<(usize, f32)>,
    exp_info: Option<(usize, Option<usize>, f32, f32)>,
    query_text: &str,
    hybrid_weights: (f32, f32, f32),
) -> f32 {
    let fb_gain = sr
        .payload
        .metadata
        .get("feedback_score")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0) as f32;
    let co_count = graph_co_count(sr, exp_info.map(|(exp_co, _, _, _)| exp_co));
    let candidate_symbols = candidate_symbols(sr);
    let sym_grade = crate::graph_read::hybrid::compute_symbol_match(query_text, &candidate_symbols);
    let decision_boost = crate::search::decision_shape_boost(&sr.payload.metadata);
    let (parent_best_rank, edge_priority_weight, hop_decay) =
        if let Some((_, p_rank, edge_w, decay)) = exp_info {
            (p_rank, edge_w, decay)
        } else {
            (None, 0.0, 1.0)
        };
    let ranked_cand = crate::graph_read::hybrid::RankedCandidate {
        id: sr.id.clone(),
        vec_rank: vec_info.map(|(r, _)| r),
        vec_distance: vec_info.map(|(_, d)| d),
        lex_rank: lex_info.map(|(r, _)| r),
        lex_score: lex_info.map(|(_, s)| s),
        sym_grade,
        graph_co_occurrence: co_count,
        parent_best_rank,
        edge_priority_weight,
        feedback_gain: fb_gain,
    };
    crate::graph_read::hybrid::compute_rrf_distance(
        &ranked_cand,
        hybrid_weights,
        decision_boost,
        hop_decay,
    )
}

/// Records the search's best distance and wall-clock latency.
pub(super) fn record_search_metrics(
    store: &LadybugStore,
    metric_ns: &str,
    results: &[SearchResult],
    started: std::time::Instant,
) {
    // Time-series metrics for this search: REAL measurements rather than the
    // old hardcoded placeholders (0.0 distance / 1.0 latency). The best
    // (lowest) retrieval distance across the final result set and the
    // search's measured wall-clock latency in ms. Flushed periodically into
    // the MemoryMetric table; anomalies pass through the detector + callback.
    let top_distance = results
        .iter()
        .map(|r| r.score as f64)
        .fold(f64::INFINITY, f64::min);
    let top_distance = if top_distance.is_finite() {
        top_distance
    } else {
        0.0
    };
    let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
    store.metrics.record(
        metric_ns,
        crate::telemetry::anomaly::MetricKind::RetrievalDistance,
        "search",
        chrono::Utc::now().timestamp(),
        top_distance,
        std::collections::BTreeMap::new(),
    );
    store.metrics.record(
        metric_ns,
        crate::telemetry::anomaly::Latency,
        "search",
        chrono::Utc::now().timestamp(),
        latency_ms,
        std::collections::BTreeMap::new(),
    );
}
