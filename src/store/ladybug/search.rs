use super::annotate_meaning_ranks;
use super::bare_id_of;
use super::cypher_float_array;
use super::escape_ladybug_string;
use super::exact_prefixed_bare_row;
use super::generation_is_closed;
use super::is_retired_at;
use super::legacy_alias_exists;
use super::logical_path_in_namespace;
use super::norm_path;
use super::normative_slot_limit;
use super::parse_metadata_or_warn;
use super::reserve_normative_and_expansion_slots;
use super::reserve_normative_slots;
use super::row_flag_true;
use super::split_scoped_id;
use super::ActiveGenerations;
use super::DomainMatchMode;
use super::DomainSearchOutcome;
use super::HashMap;
use super::HashSet;
use super::LadybugStore;
use super::MemoryPayload;
use super::RowResult;
use super::SearchResult;
use super::VectorStore;
use super::MAX_NORMATIVE_DISTANCE;
use super::NORMATIVE_MEMORY_TYPES;
use super::QUARANTINE_NAMESPACE;
#[cfg(test)]
use super::SEARCH_PAUSE;
use anyhow::Result;
use lbug::Connection;
use serde_json::Value;

/// Whether a vector is unit length within float tolerance. The optional
/// exact dot-product prefilter is only meaningful for unit vectors.
fn is_unit_vector(v: &[f32]) -> bool {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    (norm - 1.0).abs() <= 1e-3
}

/// Dot product of two equal-width vectors; `None` on width mismatch or a
/// non-finite result. The 4-lane unroll keeps the hot loop SIMD-friendly
/// without pulling in a numeric crate.
pub(super) fn dot_product(query: &[f32], emb: &[f32]) -> Option<f32> {
    if emb.len() != query.len() {
        return None;
    }
    let mut acc = [0.0f32; 4];
    let (q_chunks, q_rest) = query.as_chunks::<4>();
    let (e_chunks, e_rest) = emb.as_chunks::<4>();
    for (q, e) in q_chunks.iter().zip(e_chunks.iter()) {
        acc[0] += q[0] * e[0];
        acc[1] += q[1] * e[1];
        acc[2] += q[2] * e[2];
        acc[3] += q[3] * e[3];
    }
    let mut sum = acc[0] + acc[1] + acc[2] + acc[3];
    for (q, e) in q_rest.iter().zip(e_rest) {
        sum += *q * *e;
    }
    sum.is_finite().then_some(sum)
}

/// Exact dot-product scores for unit-length query/row vectors, sorted by
/// descending score then id. Rows whose width does not match the query are
/// skipped (they cannot be scored honestly).
#[cfg(test)]
pub fn exact_dot_scores(query: &[f32], rows: &[(String, Vec<f32>)]) -> Vec<(String, f32)> {
    let mut scored: Vec<(String, f32)> = Vec::with_capacity(rows.len());
    for (id, emb) in rows {
        if let Some(sum) = dot_product(query, emb) {
            scored.push((id.clone(), sum));
        }
    }
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    scored
}

/// Insert one score into a bounded best-first buffer. Pruning to `k` whenever
/// the buffer exceeds `4*k` keeps memory bounded while preserving the exact
/// final top-k: a pruned row has at least `k` better rows ahead of it and can
/// never re-enter.
pub(super) fn push_bounded_score(best: &mut Vec<(String, f32)>, item: (String, f32), k: usize) {
    if k == 0 {
        return;
    }
    best.push(item);
    if best.len() > k.saturating_mul(4) {
        best.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        best.truncate(k);
    }
}

/// Final prefilter selection. `None` means "do not filter": no row was
/// scorable (empty namespace or every row zero-norm), so the caller must run
/// the unfiltered scan instead of an `IN []` query that can only return
/// nothing.
pub(super) fn finalize_prefilter(
    mut scored: Vec<(String, f32)>,
    unit_contract: bool,
    k: usize,
) -> Option<HashMap<String, f32>> {
    if !unit_contract {
        return None;
    }
    if k == 0 {
        // Zero k is an explicit empty selection, never promoted to top-1.
        return Some(HashMap::new());
    }
    if scored.is_empty() {
        return None;
    }
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    scored.truncate(k);
    Some(scored.into_iter().collect())
}

/// Upper bound on how many ranked hits one lexical search may examine while
/// backing up a page whose top hits were dropped during hydration (#404).
/// The window doubles from `limit` until the page is full, the index is
/// exhausted, or this cap is reached. Widening stops here so a query whose
/// hits are all rejected cannot scan the whole index.
// Defined here, not in lexical.rs, because the vector scan below also uses
// it as its widening floor and lexical already depends on this module.
pub(super) const MAX_LEXICAL_SCAN_ROWS: usize = 1024;

/// Maximum number of namespace rows the optional exact prefilter may read.
/// One extra row is fetched to detect an oversized namespace, in which case
/// the prefilter declines and the normal exact scan answers.
pub(super) const PREFILTER_SCAN_CAP: usize = 1024;

/// Bounded prefilter query: `LIMIT cap + 1` detects overflow so the caller can
/// fall back to the exact SQL scan instead of scanning an unbounded namespace.
pub(super) fn prefilter_query(safe_ns: &str, excluded_types_str: &str, scan_cap: usize) -> String {
    format!(
        "MATCH (m:Memory) WHERE m.namespace = '{}' AND NOT m.memory_type IN [{}] RETURN m.id, m.embedding LIMIT {}",
        safe_ns,
        excluded_types_str,
        scan_cap.saturating_add(1)
    )
}

/// What a search leaves out whatever was asked, unless the caller opted in,
/// and the rows the principal the search runs for may not read.
#[derive(Clone)]
struct SearchRowFilter {
    include_tasks: bool,
    include_archived: bool,
    include_code_ast: bool,
    principal: std::sync::Arc<str>,
}

impl SearchRowFilter {
    fn excludes(&self, payload: &MemoryPayload, now: i64) -> bool {
        self.reasons(payload, now).contains(&true)
    }

    fn unreadable(&self, payload: &MemoryPayload) -> bool {
        !crate::rebac::can_read_memory(&self.principal, &payload.user_id, &payload.metadata)
    }

    /// Each reason on its own, for a recheck that must see a new one appear.
    fn reasons(&self, payload: &MemoryPayload, now: i64) -> [bool; 7] {
        let metadata = &payload.metadata;
        [
            self.unreadable(payload),
            is_retired_at(metadata, now),
            !self.include_archived && is_archived(metadata),
            is_mesh_conflicting(metadata),
            crate::registry::is_registry_row(metadata),
            !self.include_tasks && payload.memory_type == "task",
            !self.include_code_ast
                && (payload.memory_type == "code_ast" || payload.memory_type == "doc_section"),
        ]
    }
}

/// The payload of a row returned as `m.id, m.content, m.user_id,
/// m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata`.
fn payload_of_row(row: &[lbug::Value]) -> MemoryPayload {
    MemoryPayload {
        content: format!("{}", row[1]),
        user_id: format!("{}", row[2]),
        memory_type: format!("{}", row[3]),
        agent_name: Some(format!("{}", row[4])),
        location: format!("{}", row[5]),
        location_lines: format!("{}", row[6]),
        metadata: parse_metadata_or_warn(&format!("{}", row[7]), "metadata"),
    }
}

/// Reads rows by primary key, one index lookup per id: `m.id IN [...]` would
/// scan the table. Ids without a row (in `namespace`, when given) are absent.
pub(super) fn rows_by_id<'a>(
    conn: &Connection,
    namespace: Option<&str>,
    ids: impl IntoIterator<Item = &'a str>,
) -> Result<HashMap<String, MemoryPayload>> {
    let mut seen = HashSet::new();
    let id_list = ids
        .into_iter()
        .filter(|id| seen.insert(*id))
        .map(|id| format!("'{}'", escape_ladybug_string(id)))
        .collect::<Vec<_>>()
        .join(", ");
    if id_list.is_empty() {
        return Ok(HashMap::new());
    }
    let in_namespace = namespace.map_or(String::new(), |namespace| {
        format!(" AND m.namespace = '{}'", escape_ladybug_string(namespace))
    });
    let mut rows = HashMap::new();
    for row in conn.query(&format!(
        "UNWIND [{id_list}] AS wanted MATCH (m:Memory) WHERE m.id = wanted{in_namespace} RETURN m.id, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata"
    ))? {
        let row = row.row_result()?;
        rows.insert(format!("{}", row[0]), payload_of_row(&row));
    }
    Ok(rows)
}

/// The stored id a qualified id reads from when no row carries that id itself:
/// `LadybugStore::resolve_legacy_alias` for a caller already inside a turn.
/// `legacy_alias_in_conn` is the writer's form and refuses protected rows,
/// which a read must still find.
fn legacy_alias_for_read(conn: &Connection, namespace: &str, id: &str) -> Result<Option<String>> {
    if let Some((scoped_namespace, generation, _)) = split_scoped_id(id) {
        if scoped_namespace == namespace && generation_is_closed(conn, namespace, generation)? {
            return Ok(None);
        }
    }
    let canonical_id =
        crate::parser::ingest::qualified_id(namespace, logical_path_in_namespace(id, namespace));
    if legacy_alias_exists(conn, &canonical_id)? {
        let query = format!(
            "MATCH (a:LegacyIdAlias {{canonical_id: '{}'}}) RETURN a.id",
            escape_ladybug_string(&canonical_id)
        );
        if let Some(row) = conn.query(&query)?.next() {
            return Ok(Some(format!("{}", row.row_result()?[0])));
        }
    }
    exact_prefixed_bare_row(conn, namespace, id)
}

/// Brings rows picked in an earlier store turn up to date: each gets its
/// current payload, and a row that is gone is dropped. So is a row that
/// `rejections` now turns away for a reason that did not hold when it was
/// picked; a reason that already held then was waived by the stage that
/// picked it. Only eligibility is judged again: score and evidence still say
/// why the row was picked.
pub(super) fn recheck_rows<const N: usize>(
    conn: &Connection,
    namespace: &str,
    picked: Vec<SearchResult>,
    rejections: impl Fn(&SearchResult, bool) -> [bool; N],
) -> Result<Vec<SearchResult>> {
    let mut current = rows_by_id(conn, Some(namespace), picked.iter().map(|r| r.id.as_str()))?;
    let mut kept = Vec::with_capacity(picked.len());
    for mut row in picked {
        let before = rejections(&row, true);
        let payload = match current.remove(&row.id) {
            Some(payload) => payload,
            // A lexical hit can carry the id a legacy row is known by.
            None => {
                let Some(stored_id) = legacy_alias_for_read(conn, namespace, &row.id)? else {
                    continue;
                };
                let Some(payload) =
                    rows_by_id(conn, Some(namespace), [stored_id.as_str()])?.remove(&stored_id)
                else {
                    continue;
                };
                payload
            }
        };
        row.payload = payload;
        let now_rejected = rejections(&row, false);
        if before.iter().zip(now_rejected).all(|(was, is)| *was || !is) {
            kept.push(row);
        }
    }
    Ok(kept)
}

/// Direct matches in scan order, deduplicated by logical id across ingest
/// generations (the highest generation wins), with the rows of the asked
/// domains among them and how many normative rows they hold.
#[derive(Default)]
struct PrimaryPool {
    all: Vec<SearchResult>,
    filtered: Vec<SearchResult>,
    /// bare id -> (generation, index in `all`).
    best_by_bare: HashMap<String, (u64, usize)>,
    normative: usize,
}

impl PrimaryPool {
    fn push(&mut self, sr: SearchResult, domain_match: bool, normative: bool) {
        let Some(bare) = bare_id_of(&sr.id) else {
            // Unscoped rows are never deduplicated.
            self.add(sr, domain_match, normative);
            return;
        };
        let gen = split_scoped_id(&sr.id).map(|(_, g, _)| g).unwrap_or(0);
        match self.best_by_bare.get(&bare) {
            Some(&(existing_gen, idx)) if gen > existing_gen => {
                // Supersede the lower-generation entry in place.
                self.all[idx] = sr.clone();
                if domain_match {
                    let same =
                        |r: &SearchResult| bare_id_of(&r.id).as_deref() == Some(bare.as_str());
                    match self.filtered.iter().position(same) {
                        Some(pos) => self.filtered[pos] = sr,
                        None => self.filtered.push(sr),
                    }
                }
                self.best_by_bare.insert(bare, (gen, idx));
            }
            Some(_) => {}
            None => {
                self.best_by_bare.insert(bare, (gen, self.all.len()));
                self.add(sr, domain_match, normative);
            }
        }
    }

    fn add(&mut self, sr: SearchResult, domain_match: bool, normative: bool) {
        if domain_match {
            self.filtered.push(sr.clone());
        }
        self.all.push(sr);
        self.normative += usize::from(normative);
    }
}

/// Arguments for [`search_inner`], grouped so the shared routine stays within
/// the argument-count lint without changing any caller's knobs.
pub(super) struct SearchInnerRequest<'a> {
    pub(super) namespace: &'a str,
    pub(super) vector: Vec<f32>,
    pub(super) limit: usize,
    pub(super) include_tasks: bool,
    pub(super) include_archived: bool,
    pub(super) include_code_ast: bool,
    /// Owned, already-normalized domain keys.
    pub(super) domain_keys: HashSet<String>,
    pub(super) query_text: Option<String>,
    pub(super) exact: bool,
    pub(super) search_mode: crate::traits::SearchMode,
    /// Rows this principal may not read are dropped before any page is cut.
    pub(super) principal: &'a str,
    /// See [`HybridDomainSearchRequest::shown`].
    pub(super) shown: Option<usize>,
    /// See [`HybridDomainSearchRequest::keeps`].
    pub(super) keeps: Option<std::sync::Arc<crate::domain::ReplyFilters>>,
    /// The asked domains themselves, not expanded to their child domains,
    /// when the reply keeps only rows of those (`domain_expansion: false`).
    /// A row of a child domain only then takes no place in the page.
    pub(super) asked_domain_keys: Option<HashSet<String>>,
}

/// Whether a search may return task rows and archived rows.
pub struct SearchVisibility {
    pub include_tasks: bool,
    pub include_archived: bool,
}

/// The caller-side scope of a lexical search: the domains the answer is
/// restricted to, and the principal it is read on behalf of.
pub struct CallerScope<'a> {
    pub domains: &'a [String],
    pub principal: &'a str,
}

/// A page of a paged search: where to start and how many rows to return.
pub struct SearchPage {
    pub offset: usize,
    pub limit: usize,
}

/// Internal search routine shared by `search`, `search_with_domain`, and `search_hybrid_with_domain`.
///
/// The store is held in two turns, so a waiting writer gets in between: one
/// picks the direct matches, the next rechecks them and expands the graph. A
/// refused second turn fails the search with the same busy error as the first.
pub(super) async fn search_inner(
    store: &LadybugStore,
    request: SearchInnerRequest<'_>,
) -> Result<DomainSearchOutcome> {
    let prefilter_requested = std::env::var("NEUROSTRATA_VECTOR_PREFILTER")
        .map(|v| v.trim().eq_ignore_ascii_case("exact_dot"))
        .unwrap_or(false);
    search_inner_with_prefilter(store, request, prefilter_requested).await
}

pub(super) async fn search_inner_with_prefilter(
    store: &LadybugStore,
    request: SearchInnerRequest<'_>,
    prefilter_requested: bool,
) -> Result<DomainSearchOutcome> {
    let SearchInnerRequest {
        namespace,
        vector,
        limit,
        include_tasks,
        include_archived,
        include_code_ast,
        domain_keys,
        query_text,
        exact,
        search_mode,
        principal,
        shown,
        keeps,
        asked_domain_keys,
    } = request;
    // The reserved `__neurostrata_migration_quarantine_408_b76e9591`
    // namespace is recovery-only: no ordinary vector search path may scan or
    // return rows whose owner could not be recovered.
    if namespace == QUARANTINE_NAMESPACE {
        return Ok(DomainSearchOutcome {
            results: Vec::new(),
            mode: crate::traits::DomainMatchMode::Vector,
            incomplete: false,
            window_filled: false,
        });
    }
    // Every vector search funnels through
    // here, including the paths that never init (the fallback CLI's
    // chat ask): a data-bearing store refuses a query embedded under
    // a different model than the one its vectors were recorded with.
    // Lexical search embeds nothing and does not pass through here.
    store.check_data_bearing_identity()?;
    // The identity gate runs inside the same store turn as the distance
    // query below, not in a separate turn: a concurrent first marker write
    // between an early check and the query would let the query score vectors
    // in the wrong embedding space (#457 re-review).
    let identity_gate = store.identity_gate();
    let search_mode = if std::env::var("NEUROSTRATA_HYBRID_SEARCH")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
        && search_mode == crate::traits::SearchMode::Default
    {
        crate::traits::SearchMode::Hybrid
    } else {
        search_mode
    };
    let namespace = namespace.to_string();
    let mut domain_keys = domain_keys;

    // Time-series metrics for this search are recorded at the END of the
    // routine, once real measurements exist: the top result's retrieval
    // distance and the search's measured latency (previously hardcoded
    // placeholders hid actual retrieval behaviour from the detector).
    let started = std::time::Instant::now();
    // KGE secondary distance adjustment: when a trained model exists for this
    // namespace's scope, structural proximity pulls close entities together
    // (bounded so it can never override the semantic order).
    let kge_model = crate::kge::load_for_scope(&store.local_path, &namespace);

    // Ontology-backed query reasoning (RDFS/SHACL): expand the domain seeds
    // through the compiled index and exercise identifier/relation expansion
    // against the query text before the closure runs.
    let mut inferred_results: Vec<SearchResult> = Vec::new();
    if let Some(ont_idx) = store.ontology.load().get(&namespace).cloned() {
        let adapter = crate::rdf::reasoning::ReasoningAdapter::new_with(
            crate::rdf::reasoning::ReasoningConfig::default(),
        );
        if !domain_keys.is_empty() {
            for d in adapter.expand_domains_for_search(
                &ont_idx,
                &domain_keys.iter().cloned().collect::<Vec<_>>(),
            ) {
                domain_keys.insert(d.clone());
                for expanded in adapter.expand_domain(&ont_idx, &d) {
                    domain_keys.insert(expanded);
                }
            }
        }
        if let Some(ref q) = query_text {
            // Hydrate reasoning payloads from in-namespace rows so the
            // reasoning-backed SearchResult rows carry real MemoryPayloads
            // (content, user_id, memory_type, metadata) instead of empty stubs.
            let hydrate_q = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' RETURN m.id, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata LIMIT 512",
                escape_ladybug_string(&namespace)
            );
            // Fail closed: an incomplete hydration map would make reasoning
            // rows look fully populated when their payloads are missing. Both
            // a busy turn and an engine query failure must reach the caller.
            let hydrated = store
                .with_conn(move |conn| {
                    let mut out: std::collections::HashMap<String, MemoryPayload> =
                        std::collections::HashMap::new();
                    for row in conn.query(&hydrate_q)? {
                        let row = row.row_result()?;
                        let id = format!("{}", row[0]);
                        if id.is_empty() || out.contains_key(&id) {
                            continue;
                        }
                        let metadata_str = format!("{}", row[7]);
                        let metadata: Value = parse_metadata_or_warn(&metadata_str, "metadata");
                        out.insert(
                            id,
                            MemoryPayload {
                                content: format!("{}", row[1]),
                                user_id: format!("{}", row[2]),
                                memory_type: format!("{}", row[3]),
                                agent_name: Some(format!("{}", row[4])),
                                location: format!("{}", row[5]),
                                location_lines: format!("{}", row[6]),
                                metadata,
                            },
                        );
                    }
                    Ok(out)
                })
                .await?;
            let exec_adapter =
                crate::rdf::reasoning::ReasoningAdapter::new().with_payloads(hydrated);
            inferred_results = exec_adapter.execute(&ont_idx, &namespace, q, &[]);
        }
    }

    let mut hybrid_lexical_primaries: Vec<SearchResult> = Vec::new();
    if search_mode == crate::traits::SearchMode::Hybrid {
        if let Some(ref q) = query_text {
            if !q.trim().is_empty() {
                let domain_vec: Vec<String> = domain_keys.iter().cloned().collect();
                let lex_fetch = (limit.max(5) * 4).max(20);
                if let Ok(tantivy_out) = store
                    .search_tantivy_lexical_with_options(TantivyLexicalRequest {
                        namespace: &namespace,
                        query: q,
                        limit: lex_fetch,
                        include_tasks,
                        include_archived,
                        domains: &domain_vec,
                        principal,
                        include_code_ast,
                    })
                    .await
                {
                    hybrid_lexical_primaries = tantivy_out.results;
                }
                if hybrid_lexical_primaries.is_empty() {
                    if let Ok(fts_out) = store
                        .search_lexical(crate::traits::LexicalSearchRequest {
                            namespace: &namespace,
                            query: q,
                            limit: lex_fetch,
                            include_tasks,
                            include_archived,
                            domains: &domain_vec,
                            principal,
                            fuzzy_max_distance: 1,
                        })
                        .await
                    {
                        hybrid_lexical_primaries = fts_out
                            .results
                            .into_iter()
                            .filter(|r| {
                                include_code_ast
                                    || (r.payload.memory_type != "code_ast"
                                        && r.payload.memory_type != "doc_section")
                            })
                            .collect();
                    }
                }
            }
        }
    }

    #[cfg(test)]
    if let Ok((reached, go_on)) = SEARCH_PAUSE.try_with(Clone::clone) {
        reached.notify_one();
        go_on.notified().await;
    }

    let metric_ns = namespace.clone();
    let row_filter = SearchRowFilter {
        include_tasks,
        include_archived,
        include_code_ast,
        principal: principal.into(),
    };
    let primary_keep_cap = if search_mode == crate::traits::SearchMode::Hybrid {
        (limit.max(5) * 4).max(20)
    } else {
        limit
    };
    // LadybugDB (the embedder) has no OFFSET, so we over-fetch with a larger LIMIT and
    // filter/trim in Rust. The multiplier bounds cost: at most
    // FETCH_MULTIPLIER * limit rows are scanned from the engine.
    const FETCH_MULTIPLIER: usize = 10;
    // A widened vector scan reads at most this many times the first window,
    // and never less than the cap the lexical path widens to.
    const MAX_SCAN_WIDENING: usize = 4;
    let fetch_limit = limit * FETCH_MULTIPLIER;
    let (turn_namespace, turn_domain_keys, turn_query_text, turn_row_filter) = (
        namespace.clone(),
        domain_keys.clone(),
        query_text.clone(),
        row_filter.clone(),
    );
    let picked = store
        .with_conn(move |conn| {
            let (namespace, domain_keys, query_text, row_filter) =
                (turn_namespace, turn_domain_keys, turn_query_text, turn_row_filter);
            // Atomic with the query: no other writer can change the marker
            // between validation and scoring.
            identity_gate.check(conn, true)?;
            let safe_ns = escape_ladybug_string(&namespace);
            let vec_str = cypher_float_array(&vector);
            let now = chrono::Utc::now().timestamp();

            // Active generations for this namespace, resolved per source so a
            // row is validated against the source that owns it (not just any
            // active generation in the namespace). Read once per search.
            let active = ActiveGenerations::read_checked(conn, &namespace)?;

            // Types the caller did not ask for are excluded in the queries, so
            // they are never read and never consume the candidate budget.
            let mut excluded_types = STRUCTURAL_MEMORY_TYPES.to_vec();
            if !include_tasks {
                excluded_types.push("task");
            }
            if !include_code_ast {
                excluded_types.extend(["code_ast", "doc_section"]);
            }
            let excluded_types_str = excluded_types
                .iter()
                .map(|t| format!("'{}'", t))
                .collect::<Vec<_>>()
                .join(", ");

            // Step 0: Exact-name pre-pass (F1).
            let mut exact_matches: Vec<SearchResult> = Vec::new();
            if exact {
                if let Some(q) = query_text.as_ref() {
                    let q_trim = q.trim();
                    let mut targets: Vec<String> = vec![q_trim.to_string()];
                    let mut rest = q_trim;
                    while let Some(start) = rest.find('"') {
                        let after = &rest[start+1..];
                        if let Some(end) = after.find('"') {
                            let phrase = after[..end].trim();
                            if !phrase.is_empty() { targets.push(phrase.to_string()); }
                            rest = &after[end+1..];
                        } else { break; }
                    }
                    // `NOT NULL IN [...]` is NULL, so a row without a type
                    // needs its own clause to stay findable by name.
                    let exact_q = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{}' AND (m.memory_type IS NULL OR NOT m.memory_type IN [{}]) RETURN m.id, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata",
                        safe_ns, excluded_types_str
                    );
                    match conn.query(&exact_q) {
                        Ok(rows) => {
                            for row in rows {
                                let row = match row.row_result() {
                                    Ok(row) => row,
                                    Err(e) => {
                                        // Disposition: mirror this query's failure handling (warn, no further rows).
                                        tracing::warn!("query failed: {e}");
                                        break;
                                    }
                                };
                                let id: String = format!("{}", row[0]);
                                let payload = payload_of_row(&row);
                                if row_filter.excludes(&payload, now) { continue; }
                                // ns-748: exact pre-pass must honor active generation /
                                // scoped-row filtering like the vector scan, so
                                // superseded or staged/unpublished rows cannot become
                                // exact results or graph-expansion seeds.
                                if !active.reaches(&id, &namespace, &payload.memory_type, &payload.metadata) {
                                    continue;
                                }
                                let metadata_val = &payload.metadata;
                                if !domain_keys.is_empty() && !crate::domain::domain_keys(metadata_val).iter().any(|k| domain_keys.contains(k)) { continue; }
                                let symbol = metadata_val.get("symbol").and_then(|v| v.as_str()).map(|s| s.to_lowercase());
                                let location_l = payload.location.to_lowercase();
                                let content_l = payload.content.to_lowercase();
                                let mut matched = false;
                                for t in &targets {
                                    let tl = t.to_lowercase();
                                    if location_l == tl || content_l == tl { matched = true; break; }
                                    if let Some(sym) = &symbol { if *sym == tl { matched = true; break; } }
                                    if let Some(obj) = metadata_val.as_object() {
                                        for (_k, v) in obj.iter() {
                                            if let Some(s) = v.as_str() { if s.to_lowercase() == tl { matched = true; break; } }
                                        }
                                        if matched { break; }
                                    }
                                }
                                if !matched { continue; }
                                if exact_matches.iter().any(|r| r.id == id) { continue; }
                                exact_matches.push(SearchResult {
                                    id: id.clone(),
                                    score: 0.0,
                                    payload,
                                    evidence: Some(vec![crate::traits::SearchEvidence {
                                        kind: crate::traits::EvidenceKind::DirectMatch,
                                        path: vec![],
                                        explanation: "Exact name match.".to_string(),
                                        derivation: vec!["exact-name".to_string()],
                                    }]),
                                });
                            }
                        }
                        Err(e) => { tracing::warn!("query failed: {e}"); }
                    }
                }
            }

            // Step 1: Base vector search (exact scan).
            //
            // LadybugDB executes `array_distance(m.embedding, query)` over
            // candidate rows in the namespace. This is an exact distance scan
            // (no HNSW/ANN index) because LadybugDB dynamic vector extension
            // loading is intentionally disabled (LOAD vector is WAL-logged and
            // can brick DB reopen across binary versions; see memory 98d82a06).
            // Deterministic tie-break: ORDER BY dist ASC, m.id ASC.
            //
            // Structural nodes are stored with an all-zero embedding, and the
            // distance from an all-zero row is the query vector's own magnitude
            // -- the same value for every one of them, whatever was asked. Left
            // in, they tie with each other and can fill the limit with path
            // stubs. They stay reachable through the graph expansion in step 2,
            // which is where they are actually useful.
            //
            // ORDER BY dist ASC, id ASC gives deterministic tie-breaking so the
            // same query returns the same rows across runs.
            //
            // Optional exact in-memory dot-product prefilter (default OFF):
            // NEUROSTRATA_VECTOR_PREFILTER=exact_dot narrows the exact scan to
            // the highest-dot ids. It never approximates: non-unit vectors,
            // width mismatches or query errors fall back to the full scan.
            let mut prefilter_scores: Option<HashMap<String, f32>> = None;
            if prefilter_requested && fetch_limit > 0 {
                let prefilter_query =
                    prefilter_query(&safe_ns, &excluded_types_str, PREFILTER_SCAN_CAP);
                // The scan is bounded to PREFILTER_SCAN_CAP rows. On overflow
                // the prefilter declines rather than approximate: the caller
                // falls back to the exact SQL scan. Scores are pruned to the
                // best few-k rows while streaming (push_bounded_score).
                let mut scored: Vec<(String, f32)> = Vec::new();
                let mut unit_contract = is_unit_vector(&vector);
                let mut rows_read = 0usize;
                if unit_contract {
                    match conn.query(&prefilter_query) {
                        Ok(result) => {
                            for row in result {
                                rows_read += 1;
                                if rows_read > PREFILTER_SCAN_CAP {
                                    // Namespace has more rows than the bounded
                                    // prefilter may read: decline and let the
                                    // exact scan answer.
                                    unit_contract = false;
                                    break;
                                }
                                let row = match row.row_result() {
                                    Ok(r) => r,
                                    Err(_) => {
                                        unit_contract = false;
                                        break;
                                    }
                                };
                                let id = format!("{}", row[0]);
                                let mut emb: Vec<f32> = Vec::new();
                                if let lbug::Value::Array(_, vals) | lbug::Value::List(_, vals) = &row[1] {
                                    for v in vals {
                                        match v {
                                            lbug::Value::Float(f) => emb.push(*f),
                                            lbug::Value::Double(d) => emb.push(*d as f32),
                                            _ => {}
                                        }
                                    }
                                }
                                if emb.len() != vector.len() {
                                    unit_contract = false;
                                    break;
                                }
                                let norm = emb.iter().map(|x| x * x).sum::<f32>().sqrt();
                                if norm <= f32::EPSILON {
                                    continue; // all-zero embedding: no signal
                                }
                                if (norm - 1.0).abs() > 1e-3 {
                                    unit_contract = false;
                                    break;
                                }
                                if let Some(score) = dot_product(&vector, &emb) {
                                    push_bounded_score(&mut scored, (id, score), fetch_limit);
                                }
                            }
                        }
                        Err(_) => unit_contract = false,
                    }
                }
                prefilter_scores = finalize_prefilter(scored, unit_contract, fetch_limit);
            }
            let id_clause = |scores: &HashMap<String, f32>| {
                format!(
                    " AND m.id IN [{}]",
                    scores
                        .keys()
                        .map(|id| format!("'{}'", escape_ladybug_string(id)))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            let mut prefilter_clause = prefilter_scores.as_ref().map_or(String::new(), id_clause);

            // Rows the caller may not read still fill the engine's LIMIT. The
            // scan widens only to make up for them: when a full window held
            // at least one such row and fewer rows the reply keeps than the
            // page it shows, the opt-in prefilter is dropped for the exact
            // scan, and the window doubles up to `max_window`, as the lexical
            // path widens. A kept row passes every filter the reply applies:
            // the read check, row class, active generation, the caller's
            // `keeps`, and the asked domain when any row of the window is of
            // it (with none, the page falls back to other domains, as the
            // primaries below do). A window with no unreadable row behaves as
            // an unwidened scan. Still short at the cap, the scan is reported
            // incomplete.
            let max_window = fetch_limit
                .saturating_mul(MAX_SCAN_WIDENING)
                .max(MAX_LEXICAL_SCAN_ROWS);
            let target = shown.map_or(limit, |shown| shown.min(limit));
            let in_domain = |p: &MemoryPayload| {
                domain_keys.is_empty()
                    || crate::domain::domain_keys(&p.metadata)
                        .iter()
                        .any(|k| domain_keys.contains(k))
            };
            // A row of a child domain the reply leaves out: its domain
            // filter chose the rows (the row is of an expanded domain), and
            // the reply keeps only rows of the asked domains themselves.
            let only_child_domain = |p: &MemoryPayload| {
                asked_domain_keys.as_ref().is_some_and(|asked| {
                    let keys = crate::domain::domain_keys(&p.metadata);
                    keys.iter().any(|k| domain_keys.contains(k))
                        && !keys.iter().any(|k| asked.contains(k))
                })
            };
            let reply_keeps = |p: &MemoryPayload| {
                keeps
                    .as_ref()
                    .is_none_or(|k| k.keeps(&p.memory_type, &p.metadata, &p.location))
                    && !only_child_domain(p)
            };
            let mut window = fetch_limit;
            let mut hydrated: HashMap<String, MemoryPayload> = HashMap::new();
            let (budget_exhausted, window_filled, ranked) = loop {
                let search_query = format!(
                    "MATCH (m:Memory) WHERE m.namespace = '{}' AND NOT m.memory_type IN [{}]{} RETURN m.id, array_distance(m.embedding, {}) AS dist ORDER BY dist ASC, m.id ASC LIMIT {}",
                    safe_ns, excluded_types_str, prefilter_clause, vec_str, window
                );

                let result = conn.query(&search_query)?;
                let result_count = result.get_num_tuples() as usize;
                let mut ranked: Vec<(String, f32)> = Vec::with_capacity(result_count);
                for row in result {
                    let row = row.row_result()?;
                    let id: String = format!("{}", row[0]);
                    let sql_distance: Option<f32> = match &row[1] {
                        lbug::Value::Float(f) if f.is_finite() && *f >= 0.0 => Some(*f),
                        lbug::Value::Double(d) if d.is_finite() && *d >= 0.0 => Some(*d as f32),
                        _ => None,
                    };
                    // The prefilter owns the distance when active: map the exact
                    // dot product to `1 - dot` (unit vectors), never the SQL value.
                    let distance: f32 = if let Some(scores) = &prefilter_scores {
                        match scores.get(&id) {
                            Some(dot) => 1.0 - dot.clamp(-1.0, 1.0),
                            None => continue,
                        }
                    } else {
                        match sql_distance {
                            Some(d) => d,
                            None => continue,
                        }
                    };
                    ranked.push((id, distance));
                }
                if result_count < window {
                    break (false, false, ranked);
                }
                // An asked-domain row the caller may not read keeps the scan
                // widening for readable rows of that domain instead of letting
                // other domains' rows fill the target. The page itself treats
                // unreadable rows as absent: with no readable asked-domain row
                // up to the bound, it falls back to other domains, and the
                // reply says the scan was incomplete.
                let (mut unreadable, mut any_in_domain) = (0usize, false);
                let (mut kept_in_domain, mut kept_any) = (0usize, 0usize);
                for page in ranked.chunks(primary_keep_cap.max(20)) {
                    let missing: Vec<&str> = page
                        .iter()
                        .map(|(id, _)| id.as_str())
                        .filter(|id| !hydrated.contains_key(*id))
                        .collect();
                    if !missing.is_empty() {
                        hydrated.extend(rows_by_id(conn, Some(&namespace), missing)?);
                    }
                    for (id, _) in page {
                        let Some(p) = hydrated.get(id) else { continue };
                        if row_filter.unreadable(p) {
                            unreadable += 1;
                            any_in_domain |= !domain_keys.is_empty() && in_domain(p);
                            continue;
                        }
                        if row_filter.excludes(p, now)
                            || !active.reaches(id, &namespace, &p.memory_type, &p.metadata)
                        {
                            continue;
                        }
                        let matched = in_domain(p);
                        any_in_domain |= matched;
                        if reply_keeps(p) {
                            kept_any += 1;
                            kept_in_domain += usize::from(matched);
                        }
                    }
                    if kept_in_domain >= target {
                        break;
                    }
                }
                let kept = if any_in_domain { kept_in_domain } else { kept_any };
                if kept >= target || unreadable == 0 {
                    break (false, true, ranked);
                }
                if prefilter_scores.take().is_some() {
                    prefilter_clause.clear();
                    continue;
                }
                if window >= max_window {
                    break (true, true, ranked);
                }
                window = window.saturating_mul(2).min(max_window);
            };
            let vector_path = if prefilter_scores.is_some() {
                "exact_dot_prefilter"
            } else {
                "ladybug_array_distance_scan"
            };
            // `shown` holds the rows the reply keeps. `seeds` holds every row
            // in scan order, as the page did before rows the reply drops were
            // left out of it, and only picks the rows that seed graph
            // expansion: a dropped direct match still leads to its links.
            let (mut shown, mut seeds) = (PrimaryPool::default(), PrimaryPool::default());
            let (mut shown_full, mut seeds_full) = (false, false);
            let pool_full = |pool: &PrimaryPool| {
                let count = if domain_keys.is_empty() {
                    pool.all.len()
                } else {
                    pool.filtered.len()
                };
                count >= primary_keep_cap
                    && (limit < 3 || pool.normative >= normative_slot_limit(limit))
            };
            // A row of an asked domain that the reply drops still means the
            // domain filter chose the rows, as it did when such a row held a
            // place in the page.
            let mut domain_row_dropped = false;

            // The loop below usually stops well before the last ranked row, so
            // whole rows are read a page at a time, as it reaches them.
            let pages = ranked.chunks(primary_keep_cap.max(20)).flat_map(|page| {
                let missing: Vec<&str> = page
                    .iter()
                    .map(|(id, _)| id.as_str())
                    .filter(|id| !hydrated.contains_key(*id))
                    .collect();
                let fetched = if missing.is_empty() {
                    Ok(HashMap::new())
                } else {
                    rows_by_id(conn, Some(&namespace), missing)
                };
                match fetched {
                    Ok(mut rows) => page
                        .iter()
                        .filter_map(|(id, distance)| {
                            let payload = hydrated.remove(id).or_else(|| rows.remove(id))?;
                            Some(Ok((id.clone(), *distance, payload)))
                        })
                        .collect(),
                    Err(e) => vec![Err(e)],
                }
            });
            for row in pages {
                let (id, distance, payload) = row?;
                // Filtered rows do not count toward the limit.
                if row_filter.excludes(&payload, now) {
                    continue;
                }
                let metadata_val = &payload.metadata;

                // Domain filter check: happens AFTER row-class filters and BEFORE usage boost.
                // The domain_keys set is already normalized (lowercase-kebab).
                let domain_match = if domain_keys.is_empty() {
                    true // empty key set = no filter asked for
                } else {
                    crate::domain::domain_keys(metadata_val)
                        .iter()
                        .any(|k| domain_keys.contains(k))
                };

                // Active-generation filter (Wave 2.1): drop rows from superseded
                // ingest generations or other namespaces before they consume a
                // candidate slot. Unscoped normative rows always pass.
                if !active.reaches(&id, &namespace, &payload.memory_type, metadata_val) {
                    continue;
                }
                // A row the reply drops takes no place in `shown`, so the cap
                // counts only rows the reply can show.
                let kept = reply_keeps(&payload);
                if !kept {
                    domain_row_dropped |= !domain_keys.is_empty() && domain_match;
                }
                if (shown_full || !kept) && seeds_full {
                    continue;
                }

                // Usage boost: ln(1+n) gives a real gain even at n=1, and the
                // cap at half distance preserves semantic ranking order.
                //
                // FEATURE-4: provenance earns a share of that same capped
                // budget. It is added *inside* the cap rather than after it --
                // subtracting from `distance` a term that was never itself
                // bounded is how a tie-breaker quietly becomes an override and
                // starts returning the wrong memory for the right reason.
                let access_count = metadata_val.get("access_count").and_then(|v| v.as_i64()).unwrap_or(0);
                let n = access_count.max(0) as f32;
                let gain = 0.05 * (1.0 + n).ln();
                let source_gain = if crate::traits::has_source(metadata_val) { SOURCE_RANK_GAIN } else { 0.0 };
                let feedback_gain = metadata_val
                    .get("feedback_score")
                    .and_then(|v| v.as_f64())
                    .map(|r| FEEDBACK_RANK_GAIN * (r as f32).clamp(-1.0, 1.0))
                    .unwrap_or(0.0);
                let capped_gain = (gain + source_gain + feedback_gain)
                    .clamp(-FEEDBACK_RANK_GAIN.min(0.5 * distance), 0.5 * distance);
                let base_distance = if distance == 0.0 {
                    0.0
                } else {
                    distance - capped_gain
                };

                // KGE secondary distance adjustment (bounded): structural
                // closeness to the top-ranked primary earns a small distance
                // bonus, scaled by the model's own weight and a tenth of the
                // raw distance so the tie-breaker stays a tie-breaker.
                let boosted = |pool: &PrimaryPool| {
                    let mut boosted_distance = base_distance;
                    if let (Some(model), Some(first)) = (kge_model.as_ref(), pool.all.first()) {
                        let kge_norm = model.normalized_structural_distance(&first.id, &id);
                        if kge_norm < 1.0 {
                            let boost = (1.0 - kge_norm)
                                * model.kge_weight.clamp(0.0, crate::kge::DEFAULT_KGE_WEIGHT)
                                * 0.1
                                * distance;
                            boosted_distance -= boost;
                        }
                    }
                    boosted_distance
                };
                let result = |score: f32| SearchResult {
                    id: id.clone(),
                    score,
                    payload: payload.clone(),
                    evidence: Some(vec![crate::traits::SearchEvidence {
                        kind: crate::traits::EvidenceKind::DirectMatch,
                        path: vec![],
                        explanation: "This memory matched the query vector.".to_string(),
                        derivation: vec![format!("vector_path={vector_path}")],
                    }]),
                };
                let normative = |score: f32| {
                    NORMATIVE_MEMORY_TYPES.contains(&payload.memory_type.as_str())
                        && score <= MAX_NORMATIVE_DISTANCE
                        && (domain_keys.is_empty() || domain_match)
                };
                if !seeds_full {
                    let score = boosted(&seeds);
                    seeds.push(result(score), domain_match, normative(score));
                    seeds_full = pool_full(&seeds);
                }
                // Normative rows ranked beyond the limit still need to enter
                // the pool so the slot reservation below can promote them:
                // only stop once the reserved normative slots are satisfied
                // or the candidate list is exhausted.
                if kept && !shown_full {
                    let score = boosted(&shown);
                    shown.push(result(score), domain_match, normative(score));
                    shown_full = pool_full(&shown);
                }
                if shown_full && seeds_full {
                    break;
                }
            }
            let PrimaryPool {
                all: all_primaries,
                filtered: filtered_primaries,
                ..
            } = shown;
            let domain_filter_skipped = filtered_primaries.is_empty()
                && !domain_row_dropped
                && !all_primaries.is_empty();
            let active_vec_pool: &[SearchResult] = if domain_keys.is_empty() || domain_filter_skipped
            {
                &all_primaries
            } else {
                &filtered_primaries
            };
            let vec_rank_by_id: std::collections::HashMap<String, (usize, f32)> = active_vec_pool
                .iter()
                .enumerate()
                .map(|(idx, r)| (r.id.clone(), (idx + 1, r.score)))
                .collect();
            let lex_rank_by_id: std::collections::HashMap<String, (usize, f32)> =
                hybrid_lexical_primaries
                    .iter()
                    .enumerate()
                    .map(|(idx, r)| (r.id.clone(), (idx + 1, r.score)))
                    .collect();

            // Determine chosen set and mode, reserving normative slots within `limit`
            // so structural (code_ast/doc_section) primaries cannot crowd out
            // normative rules/facts/decisions/procedures before graph expansion.
            let (chosen_primaries, mode) = if domain_keys.is_empty() {
                // No filter asked for: all rows go to both lists, mode is Vector
                (reserve_normative_slots(all_primaries, primary_keep_cap), DomainMatchMode::Vector)
            } else if domain_filter_skipped {
                // Filter would empty the candidates: skip it, use unfiltered, mode is Vector
                (reserve_normative_slots(all_primaries, primary_keep_cap), DomainMatchMode::Vector)
            } else {
                // Filter applied successfully
                (reserve_normative_slots(filtered_primaries, primary_keep_cap), DomainMatchMode::Domain)
            };
            // The rows the page held before rows the reply drops were left out
            // of it. Those the reply drops seed graph expansion only, ranked
            // where that page ranked them.
            let seeds_skip_domain = seeds.filtered.is_empty() && !seeds.all.is_empty();
            let seed_pool = if domain_keys.is_empty() || seeds_skip_domain {
                seeds.all
            } else {
                seeds.filtered
            };
            let seed_page_len = seed_pool.len();
            let seed_vec_rank: HashMap<String, usize> = seed_pool
                .iter()
                .enumerate()
                .map(|(idx, r)| (r.id.clone(), idx + 1))
                .collect();
            let seed_rank = |id: &str| {
                let lex = lex_rank_by_id.get(id).map(|(rank, _)| *rank);
                match (seed_vec_rank.get(id).copied(), lex) {
                    (Some(v), Some(l)) => v.min(l),
                    (v, l) => v.or(l).unwrap_or(1),
                }
            };
            let mut seed_only: Vec<(usize, SearchResult)> =
                reserve_normative_slots(seed_pool, primary_keep_cap)
                    .into_iter()
                    .filter(|r| !reply_keeps(&r.payload))
                    .map(|r| (seed_rank(&r.id), r))
                    .collect();

            // Exact and keyword matches the reply drops take no place either.
            // Rows of a child domain are dropped only when the domain filter
            // chose the rows, as the reply narrows only then.
            let reply_shows = |p: &MemoryPayload| {
                keeps
                    .as_ref()
                    .is_none_or(|k| k.keeps(&p.memory_type, &p.metadata, &p.location))
                    && (mode != DomainMatchMode::Domain || !only_child_domain(p))
            };
            let (exact_shown, exact_dropped): (Vec<SearchResult>, Vec<SearchResult>) =
                exact_matches.iter().cloned().partition(|r| reply_shows(&r.payload));
            seed_only.extend(exact_dropped.into_iter().map(|r| (seed_rank(&r.id), r)));
            let mut all_primaries_with_exact = exact_shown;
            for cp in chosen_primaries {
                if !all_primaries_with_exact.iter().any(|r| r.id == cp.id) {
                    all_primaries_with_exact.push(cp);
                }
            }
            let mut lost_a_hit = false;
            if search_mode == crate::traits::SearchMode::Hybrid {
                for lp in hybrid_lexical_primaries {
                    let lp_bare = bare_id_of(&lp.id);
                    let already_present = all_primaries_with_exact.iter().any(|r| {
                        r.id == lp.id
                            || (lp_bare.is_some() && bare_id_of(&r.id) == lp_bare)
                    });
                    // Read in an earlier turn, so judged again here: the next
                    // turn only looks for reasons that are new since this one.
                    let stale = row_filter.excludes(&lp.payload, now)
                        || !active.reaches(
                            &lp.id,
                            &namespace,
                            &lp.payload.memory_type,
                            &lp.payload.metadata,
                        );
                    if already_present {
                        continue;
                    }
                    if !reply_shows(&lp.payload) {
                        if !stale {
                            seed_only.push((seed_rank(&lp.id), lp));
                        }
                        continue;
                    }
                    if stale {
                        lost_a_hit = true;
                    } else {
                        all_primaries_with_exact.push(lp);
                    }
                }
                for primary in &mut all_primaries_with_exact {
                    let has_vec = vec_rank_by_id.contains_key(&primary.id);
                    let has_lex = lex_rank_by_id.contains_key(&primary.id);
                    let derivation = match (has_vec, has_lex) {
                        (true, true) => vec![
                            "vector".to_string(),
                            "lexical".to_string(),
                            "rrf".to_string(),
                        ],
                        (false, true) => vec!["lexical".to_string(), "rrf".to_string()],
                        (true, false) => vec!["vector".to_string(), "rrf".to_string()],
                        (false, false) => Vec::new(),
                    };
                    if !derivation.is_empty() {
                        if let Some(evs) = primary.evidence.as_mut() {
                            for ev in evs.iter_mut() {
                                if ev.kind == crate::traits::EvidenceKind::DirectMatch {
                                    ev.derivation = derivation.clone();
                                }
                            }
                        } else {
                            primary.evidence = Some(vec![crate::traits::SearchEvidence {
                                kind: crate::traits::EvidenceKind::DirectMatch,
                                path: Vec::new(),
                                explanation: "This memory matched hybrid retrieval.".to_string(),
                                derivation,
                            }]);
                        }
                    }
                }
            }
            let mut seen: HashSet<String> =
                all_primaries_with_exact.iter().map(|r| r.id.clone()).collect();
            seed_only.retain(|(_, r)| seen.insert(r.id.clone()));
            // Kept rows rank where the page ranked them, as the dropped seeds
            // do, so both share one scale when expansion seeds are picked.
            // Rows found by widening past that page rank after it.
            let page_vec_rank: HashMap<String, usize> = all_primaries_with_exact
                .iter()
                .filter_map(|r| {
                    let rank = seed_vec_rank.get(&r.id).copied().or_else(|| {
                        vec_rank_by_id.get(&r.id).map(|(vr, _)| seed_page_len + vr)
                    })?;
                    Some((r.id.clone(), rank))
                })
                .collect();
            Ok((
                all_primaries_with_exact,
                seed_only,
                page_vec_rank,
                lost_a_hit,
                vec_rank_by_id,
                lex_rank_by_id,
                mode,
                budget_exhausted,
                window_filled,
                active,
                now,
            ))
        })
        .await?;

    let outcome = store
        .with_conn(move |conn| {
            let (
                all_primaries_with_exact,
                seed_only,
                page_vec_rank,
                lost_a_hit,
                vec_rank_by_id,
                lex_rank_by_id,
                mode,
                budget_exhausted,
                window_filled,
                picked_active,
                picked_at,
            ) = picked;
            let safe_ns = escape_ladybug_string(&namespace);
            // Read again: a row retired while this turn was awaited carries a
            // later stamp than the first turn's clock.
            let now = chrono::Utc::now().timestamp();
            let active = ActiveGenerations::read_checked(conn, &namespace)?;
            let rejections = |row: &SearchResult, when_picked: bool| {
                let (active, at) = if when_picked {
                    (&picked_active, picked_at)
                } else {
                    (&active, now)
                };
                let MemoryPayload {
                    memory_type,
                    metadata,
                    ..
                } = &row.payload;
                let [unreadable, retired, archived, conflicting, registry, task, code] =
                    row_filter.reasons(&row.payload, at);
                [
                    unreadable,
                    retired,
                    archived,
                    conflicting,
                    registry,
                    task,
                    code,
                    STRUCTURAL_MEMORY_TYPES.contains(&memory_type.as_str()),
                    !domain_keys.is_empty()
                        && !crate::domain::domain_keys(metadata)
                            .iter()
                            .any(|k| domain_keys.contains(k)),
                    !active.reaches(&row.id, &namespace, memory_type, metadata),
                ]
            };
            // Stubs name no stored row, so there is nothing to look up.
            inferred_results.retain(|row| !row.payload.content.is_empty());
            let mut lost_ids: HashSet<String> = all_primaries_with_exact
                .iter()
                .chain(&inferred_results)
                .map(|r| r.id.clone())
                .collect();
            let all_primaries_with_exact =
                recheck_rows(conn, &namespace, all_primaries_with_exact, rejections)?;
            let inferred_results = recheck_rows(conn, &namespace, inferred_results, rejections)?;
            for row in all_primaries_with_exact.iter().chain(&inferred_results) {
                lost_ids.remove(&row.id);
            }
            let lost_a_row = lost_a_hit || !lost_ids.is_empty();
            // Seeds the reply drops: rechecked like the page's rows, never
            // returned, and kept out of the expansion like them.
            let seed_rank_by_id: HashMap<String, usize> =
                seed_only.iter().map(|(rank, r)| (r.id.clone(), *rank)).collect();
            let seed_only = recheck_rows(
                conn,
                &namespace,
                seed_only.into_iter().map(|(_, r)| r).collect(),
                rejections,
            )?;

            let primary_rank_by_id: std::collections::HashMap<String, usize> =
                all_primaries_with_exact
                    .iter()
                    .enumerate()
                    .map(|(idx, r)| {
                        let best_r = match (page_vec_rank.get(&r.id), lex_rank_by_id.get(&r.id)) {
                            (Some(vr), Some((lr, _))) => (*vr).min(*lr),
                            (Some(vr), None) => *vr,
                            (None, Some((lr, _))) => *lr,
                            (None, None) => idx + 1,
                        };
                        (r.id.clone(), best_r)
                    })
                    .chain(seed_only.iter().map(|r| (r.id.clone(), seed_rank_by_id[&r.id])))
                    .collect();
            let mut sorted_primary_ids: Vec<(usize, String)> = all_primaries_with_exact
                .iter()
                .chain(&seed_only)
                .map(|r| {
                    let rk = primary_rank_by_id.get(&r.id).copied().unwrap_or(999);
                    (rk, r.id.clone())
                })
                .collect();
            sorted_primary_ids.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let expansion_seed_cap = if search_mode == crate::traits::SearchMode::Hybrid {
                limit.max(10)
            } else {
                sorted_primary_ids.len()
            };
            let primary_ids: Vec<String> = sorted_primary_ids
                .into_iter()
                .take(expansion_seed_cap)
                .map(|(_, id)| id)
                .collect();
            let all_primary_id_set: std::collections::HashSet<String> = all_primaries_with_exact
                .iter()
                .chain(&seed_only)
                .map(|r| r.id.clone())
                .collect();
            let mut results = all_primaries_with_exact;
            let mut expansion_meta_by_id: std::collections::HashMap<
                String,
                (usize, Option<usize>, f32, f32),
            > = std::collections::HashMap::new();

            // Step 2: Hybrid GraphRAG — directed evidence expansion.
            // Four bounded queries replace the old undirected ones, each using
            // label(e) for the relationship name and an outgoing flag for direction.
            // The expansion is NOT domain-filtered: a topology fact's GOVERNS neighbour
            // is the context that made the fact worth recalling, and filtering it away
            // would break the one-hop path the parent spec §4.2.3 depends on.
            if !primary_ids.is_empty() {
                let id_list = primary_ids.iter()
                    .map(|id| format!("'{}'", escape_ladybug_string(id)))
                    .collect::<Vec<_>>()
                    .join(", ");

                let supported_labels = ["RELATES_TO", "CONTAINS", "GOVERNS", "DEPENDS_ON", "EXTRACTED_FROM"];
                let primary_set: std::collections::HashSet<&str> =
                    all_primary_id_set.iter().map(|s| s.as_str()).collect();

                // One-hop neighbor queries (outgoing and incoming)
                let neighbor_out_q = format!(
                    "MATCH (a:Memory)-[e]->(b:Memory) WHERE a.id IN [{}] AND b.namespace = '{}' AND NOT b.id IN [{}] RETURN DISTINCT b.id, a.id, label(e) AS relation, e.extractor AS extractor, true AS outgoing ORDER BY b.id ASC, a.id ASC, relation ASC LIMIT {}",
                    id_list, safe_ns, id_list, fetch_limit
                );
                let neighbor_in_q = format!(
                    "MATCH (a:Memory)<-[e]-(b:Memory) WHERE a.id IN [{}] AND b.namespace = '{}' AND NOT b.id IN [{}] RETURN DISTINCT b.id, a.id, label(e) AS relation, e.extractor AS extractor, false AS outgoing ORDER BY b.id ASC, a.id ASC, relation ASC LIMIT {}",
                    id_list, safe_ns, id_list, fetch_limit
                );

                // Two-hop governing queries (outgoing and incoming)
                let govern_out_q = format!(
                    "MATCH (a:Memory)-[e]->(f:Memory)<-[:GOVERNS]-(r:Memory) WHERE a.id IN [{}] AND r.namespace = '{}' AND NOT r.id IN [{}] RETURN DISTINCT r.id, a.id, label(e) AS relation, f.id, true AS outgoing ORDER BY r.id ASC, f.id ASC, a.id ASC, relation ASC LIMIT {}",
                    id_list, safe_ns, id_list, fetch_limit
                );
                let govern_in_q = format!(
                    "MATCH (a:Memory)<-[e]-(f:Memory)<-[:GOVERNS]-(r:Memory) WHERE a.id IN [{}] AND r.namespace = '{}' AND NOT r.id IN [{}] RETURN DISTINCT r.id, a.id, label(e) AS relation, f.id, false AS outgoing ORDER BY r.id ASC, f.id ASC, a.id ASC, relation ASC LIMIT {}",
                    id_list, safe_ns, id_list, fetch_limit
                );

                let govern_out_cont_q = format!(
                    "MATCH (a:Memory)-[:CONTAINS]->(f1:Memory)-[:CONTAINS]->(f:Memory)<-[:GOVERNS]-(r:Memory) WHERE a.id IN [{}] AND r.namespace = '{}' AND NOT r.id IN [{}] RETURN DISTINCT r.id, a.id, 'CONTAINS' AS relation, f.id, f1.id, true AS outgoing ORDER BY r.id ASC, f.id ASC, f1.id ASC, a.id ASC LIMIT {}",
                    id_list, safe_ns, id_list, fetch_limit
                );
                let govern_in_cont_q = format!(
                    "MATCH (a:Memory)<-[:CONTAINS]-(f1:Memory)<-[:CONTAINS]-(f:Memory)<-[:GOVERNS]-(r:Memory) WHERE a.id IN [{}] AND r.namespace = '{}' AND NOT r.id IN [{}] RETURN DISTINCT r.id, a.id, 'CONTAINS' AS relation, f.id, f1.id, false AS outgoing ORDER BY r.id ASC, f.id ASC, f1.id ASC, a.id ASC LIMIT {}",
                    id_list, safe_ns, id_list, fetch_limit
                );

                // Episode-sibling query: memories extracted from the same task.
                // Symmetric through the task: (m:Memory)-[:EXTRACTED_FROM]->(t:Memory)<-[:EXTRACTED_FROM]-(s:Memory)
                // m = originating primary, t = intermediate task, s = sibling candidate.
                let episode_sibling_q = format!(
                    "MATCH (m:Memory)-[:EXTRACTED_FROM]->(t:Memory)<-[:EXTRACTED_FROM]-(s:Memory) WHERE m.id IN [{}] AND s.namespace = '{}' AND NOT s.id IN [{}] RETURN DISTINCT s.id, m.id, t.id ORDER BY s.id ASC, m.id ASC, t.id ASC LIMIT {}",
                    id_list, safe_ns, id_list, fetch_limit
                );

                // Content and metadata are left out of the queries above: the
                // engine reads such a column for the whole table, not only for
                // the rows that match. The rows they name are read by key here.
                let path_rows = |q: &String| {
                    let mut found: Vec<Vec<lbug::Value>> = Vec::new();
                    match conn.query(q) {
                        Ok(rows) => {
                            for row in rows {
                                match row.row_result() {
                                    Ok(row) => found.push(row),
                                    Err(e) => {
                                        tracing::warn!("query failed: {e}");
                                        break;
                                    }
                                }
                            }
                        }
                        Err(e) => tracing::warn!("query failed: {e}"),
                    }
                    found
                };
                let neighbor_rows = [&neighbor_out_q, &neighbor_in_q].map(path_rows);
                let govern_rows = [&govern_out_q, &govern_in_q].map(path_rows);
                let govern_cont_rows = [&govern_out_cont_q, &govern_in_cont_q].map(path_rows);
                let sibling_rows = path_rows(&episode_sibling_q);
                let column = |rows: &[Vec<lbug::Value>], at: usize| {
                    rows.iter()
                        .map(|row| format!("{}", row[at]))
                        .collect::<Vec<_>>()
                };
                let result_ids: Vec<String> = neighbor_rows
                    .iter()
                    .chain(&govern_rows)
                    .chain(&govern_cont_rows)
                    .chain([&sibling_rows])
                    .flat_map(|rows| column(rows, 0))
                    .collect();
                let mut via_ids = column(&sibling_rows, 2);
                via_ids.extend(govern_rows.iter().flat_map(|rows| column(rows, 3)));
                via_ids.extend(govern_cont_rows.iter().flat_map(|rows| {
                    column(rows, 3).into_iter().chain(column(rows, 4))
                }));
                let mut candidate_rows =
                    rows_by_id(conn, Some(&namespace), result_ids.iter().map(String::as_str))?;
                let reaches = |active: &ActiveGenerations, id: &str, payload: &MemoryPayload| {
                    active.reaches(id, &namespace, &payload.memory_type, &payload.metadata)
                };
                candidate_rows.retain(|id, payload| {
                    let ranked = vec_rank_by_id.contains_key(id) || lex_rank_by_id.contains_key(id);
                    !primary_set.contains(id.as_str())
                        // A row dropped above does not come back through a link.
                        && !lost_ids.contains(id)
                        && !row_filter.excludes(payload, now)
                        // Nor does one whose generation was superseded between
                        // the turns, or one this search ranked: it would keep its
                        // rank. Links do lead to rows superseded before that.
                        && (reaches(&active, id, payload)
                            || !(ranked || reaches(&picked_active, id, payload)))
                });
                // A retired node in the middle of a path invalidates only that path,
                // and so does one the caller may not read: its id would be shown.
                let live_via: std::collections::HashSet<String> =
                    rows_by_id(conn, None, via_ids.iter().map(String::as_str))?
                        .into_iter()
                        .filter(|(_, payload)| {
                            !is_retired_at(&payload.metadata, now) && !row_filter.unreadable(payload)
                        })
                        .map(|(id, _)| id)
                        .collect();

                // Phase 1: Read all rows, build evidence, group by result ID.
                // Value: (payload, evidence_list, co_occurrence_count).
                // co_occurrence_count = number of DISTINCT originating primaries that reach this candidate.
                #[derive(Default)]
                struct CandidateEntry {
                    payload: Option<MemoryPayload>,
                    evidence: Vec<crate::traits::SearchEvidence>,
                    primary_sources: std::collections::HashSet<String>,
                    best_primary_rank: Option<usize>,
                    best_edge_weight: f32,
                }
                let mut by_id: std::collections::HashMap<String, CandidateEntry> =
                    std::collections::HashMap::new();

                // Process one-hop neighbor queries (4 directed branches total).
                        for row in neighbor_rows.iter().flatten() {
                            let result_id: String = format!("{}", row[0]);
                            let Some(payload) = candidate_rows.get(&result_id) else { continue };

                            let primary_id: String = format!("{}", row[1]);
                            let relation: String = format!("{}", row[2]);
                            let extractor: String = format!("{}", row[3]);
                            let outgoing: bool = row_flag_true(&row[4]);
                            if !supported_labels.contains(&relation.as_str()) { continue; }

                            let (src, tgt) = if outgoing {
                                (primary_id.clone(), result_id.clone())
                            } else {
                                (result_id.clone(), primary_id.clone())
                            };
                            let edges = vec![crate::traits::EvidenceEdge {
                                source: src.clone(), relation: relation.clone(), target: tgt.clone(),
                            }];
                            let kind = crate::traits::EvidenceKind::OneHop;
                            let norm = norm_path(&edges, &kind);

                            let entry = by_id.entry(result_id).or_default();
                            if entry.payload.is_none() {
                                entry.payload = Some(payload.clone());
                            }
                            // Track distinct primary sources for co-occurrence ranking
                            let p_rank = primary_rank_by_id
                                .get(&primary_id)
                                .copied()
                                .unwrap_or(primary_ids.len() + 1);
                            entry.best_primary_rank = Some(
                                entry
                                    .best_primary_rank
                                    .map_or(p_rank, |cur| cur.min(p_rank)),
                            );
                            let edge_w = crate::graph_read::hybrid::canonical_edge_priority_weight(&relation);
                            entry.best_edge_weight = entry.best_edge_weight.max(edge_w);
                            entry.primary_sources.insert(primary_id);
                            let mut derivation = Vec::new();
                            if relation == "RELATES_TO" && extractor == "mention-detector" {
                                derivation.push("mention-link".to_string());
                            }
                            if !entry.evidence.iter().any(|e| e.kind == kind && norm_path(&e.path, &e.kind) == norm) {
                                entry.evidence.push(crate::traits::SearchEvidence {
                                    kind,
                                    explanation: "This memory is one graph hop from a direct match.".to_string(),
                                    derivation,
                                    path: edges,
                                });
                            }
                        }

                // Process two-hop governing queries
                        for row in govern_rows.iter().flatten() {
                            let result_id: String = format!("{}", row[0]);
                            let Some(payload) = candidate_rows.get(&result_id) else { continue };

                            let primary_id: String = format!("{}", row[1]);
                            let relation: String = format!("{}", row[2]);
                            let f_id: String = format!("{}", row[3]);
                            let outgoing: bool = row_flag_true(&row[4]);

                            // Retired intermediate invalidates only that path
                            if !live_via.contains(&f_id) { continue; }
                            if !supported_labels.contains(&relation.as_str()) { continue; }

                            let (src1, tgt1) = if outgoing {
                                (primary_id.clone(), f_id.clone())
                            } else {
                                (f_id.clone(), primary_id.clone())
                            };
                            let edges = vec![
                                crate::traits::EvidenceEdge {
                                    source: src1, relation, target: tgt1,
                                },
                                crate::traits::EvidenceEdge {
                                    source: result_id.clone(),
                                    relation: "GOVERNS".to_string(),
                                    target: f_id,
                                },
                            ];
                            let kind = crate::traits::EvidenceKind::Governs2hop;
                            let norm = norm_path(&edges, &kind);

                            let entry = by_id.entry(result_id).or_default();
                            if entry.payload.is_none() {
                                entry.payload = Some(payload.clone());
                            }
                            // Track distinct primary sources for co-occurrence ranking
                            let p_rank = primary_rank_by_id
                                .get(&primary_id)
                                .copied()
                                .unwrap_or(primary_ids.len() + 1);
                            entry.best_primary_rank = Some(
                                entry
                                    .best_primary_rank
                                    .map_or(p_rank, |cur| cur.min(p_rank)),
                            );
                            entry.best_edge_weight = entry.best_edge_weight.max(1.0);
                            entry.primary_sources.insert(primary_id);
                            if !entry.evidence.iter().any(|e| e.kind == kind && norm_path(&e.path, &e.kind) == norm) {
                                entry.evidence.push(crate::traits::SearchEvidence {
                                    kind,
                                    explanation: "This memory governs a node one hop from a direct match.".to_string(),
                                    derivation: vec![],
                                    path: edges,
                                });
                            }
                        }

                // Process 3-hop transitive governing queries (CONTAINS hops).
                        for row in govern_cont_rows.iter().flatten() {
                            let result_id: String = format!("{}", row[0]);
                            let Some(payload) = candidate_rows.get(&result_id) else { continue };

                            let primary_id: String = format!("{}", row[1]);
                            let f_id: String = format!("{}", row[3]);
                            let f1_id: String = format!("{}", row[4]);
                            let outgoing: bool = row_flag_true(&row[5]);

                            if !live_via.contains(&f_id) { continue; }
                            if !live_via.contains(&f1_id) { continue; }

                            let (src1, tgt1) = if outgoing {
                                (primary_id.clone(), f1_id.clone())
                            } else {
                                (f1_id.clone(), primary_id.clone())
                            };
                            let edges = vec![
                                crate::traits::EvidenceEdge {
                                    source: src1, relation: "CONTAINS".to_string(), target: tgt1,
                                },
                                crate::traits::EvidenceEdge {
                                    source: if outgoing { f1_id.clone() } else { f_id.clone() },
                                    relation: "CONTAINS".to_string(),
                                    target: if outgoing { f_id.clone() } else { f1_id.clone() },
                                },
                                crate::traits::EvidenceEdge {
                                    source: result_id.clone(),
                                    relation: "GOVERNS".to_string(),
                                    target: f_id.clone(),
                                },
                            ];
                            let kind = crate::traits::EvidenceKind::Governs2hop;
                            let norm = norm_path(&edges, &kind);

                            let entry = by_id.entry(result_id).or_default();
                            if entry.payload.is_none() {
                                entry.payload = Some(payload.clone());
                            }
                            let p_rank = primary_rank_by_id
                                .get(&primary_id)
                                .copied()
                                .unwrap_or(primary_ids.len() + 1);
                            entry.best_primary_rank = Some(
                                entry
                                    .best_primary_rank
                                    .map_or(p_rank, |cur| cur.min(p_rank)),
                            );
                            entry.best_edge_weight = entry.best_edge_weight.max(1.0);
                            entry.primary_sources.insert(primary_id);
                            if !entry.evidence.iter().any(|e| e.kind == kind && norm_path(&e.path, &e.kind) == norm) {
                                entry.evidence.push(crate::traits::SearchEvidence {
                                    kind,
                                    explanation: "This memory governs a node reachable via CONTAINS hops from a direct match.".to_string(),
                                    derivation: vec!["transitive-governs".to_string(), "contains-2hop".to_string()],
                                    path: edges,
                                });
                            }
                        }

                // Process episode-sibling query
                    for row in &sibling_rows {
                        let result_id: String = format!("{}", row[0]);
                        let Some(payload) = candidate_rows.get(&result_id) else { continue };

                        let primary_id: String = format!("{}", row[1]); // m.id (originating primary)
                        let t_id: String = format!("{}", row[2]);     // t.id (intermediate task)

                        // Retired intermediate task invalidates only that path (matching two-hop rule)
                        if !live_via.contains(&t_id) { continue; }

                        // Evidence path: primary -(EXTRACTED_FROM)-> task <-EXTRACTED_FROM- sibling
                        let edges = vec![
                            crate::traits::EvidenceEdge {
                                source: primary_id.clone(),
                                relation: "EXTRACTED_FROM".to_string(),
                                target: t_id.clone(),
                            },
                            crate::traits::EvidenceEdge {
                                source: result_id.clone(),
                                relation: "EXTRACTED_FROM".to_string(),
                                target: t_id,
                            },
                        ];
                        let kind = crate::traits::EvidenceKind::EpisodeSibling;

                        let entry = by_id.entry(result_id).or_default();
                        if entry.payload.is_none() {
                            entry.payload = Some(payload.clone());
                        }
                        // Track distinct primary sources for co-occurrence ranking
                        let p_rank = primary_rank_by_id
                            .get(&primary_id)
                            .copied()
                            .unwrap_or(primary_ids.len() + 1);
                        entry.best_primary_rank = Some(
                            entry
                                .best_primary_rank
                                .map_or(p_rank, |cur| cur.min(p_rank)),
                        );
                        entry.best_edge_weight = entry.best_edge_weight.max(0.8);
                        entry.primary_sources.insert(primary_id);
                        let norm = norm_path(&edges, &kind);
                        if !entry.evidence.iter().any(|e| e.kind == kind && norm_path(&e.path, &e.kind) == norm) {
                            entry.evidence.push(crate::traits::SearchEvidence {
                                kind,
                                explanation: "This memory and a direct match were both extracted from the same task.".to_string(),
                                derivation: vec![],
                                path: edges,
                            });
                        }
                    }

                // Phase 2: Admit DISTINCT result IDs in family order — one-hop
                // family first, then episode-sibling, then governing-only — capped at `limit` per family.
                // Within each family, order by co-occurrence count (distinct primary sources) DESC,
                // then by id ASC for stable tiebreak.
                let mut candidates: Vec<(usize, usize, String)> = by_id.iter()
                    .filter_map(|(id, entry)| {
                        entry.payload.as_ref()?;
                        let family = if entry.evidence.iter().any(|e| e.kind == crate::traits::EvidenceKind::OneHop) { 0 }
                            else if entry.evidence.iter().any(|e| e.kind == crate::traits::EvidenceKind::EpisodeSibling) { 1 }
                            else { 2 };
                        let co_occur = entry.primary_sources.len();
                        Some((family, co_occur, id.clone()))
                    })
                    .collect();
                // Sort by: family ASC (one-hop, then episode-sibling, then governing), co_occurrence DESC, id ASC
                candidates.sort_by(|a, b| {
                    a.0.cmp(&b.0)  // family: 0 (one-hop) before 1 (episode-sibling) before 2 (governing)
                        .then_with(|| b.1.cmp(&a.1))  // co-occurrence DESC
                        .then_with(|| a.2.cmp(&b.2))  // id ASC for stable tiebreak
                });
                let mut admitted = Vec::new();
                let mut per_family = [0usize; 3];
                for (family, _co_occur, id) in &candidates {
                    if per_family[*family] >= limit {
                        continue;
                    }
                    per_family[*family] += 1;
                    admitted.push(id.clone());
                }

                // Phase 3: Build results with capped evidence (max 3 per result).
                // Score for expansions: use a small constant that sorts after all
                // real boosted_distance scores but before the old 10.0 sentinel.
                // The real discriminator is EvidenceKind, not score.
                const EXPANSION_BASE_SCORE: f32 = 1.0; // sorts after any real boosted_distance (< 1.0 typically)
                for id in &admitted {
                    let entry = match by_id.remove(id) {
                        Some(e) => e,
                        None => {
                            tracing::warn!("admitted id {} not in by_id map (drift); skipping", id);
                            continue;
                        }
                    };
                    let payload = match entry.payload {
                        Some(p) => p,
                        None => {
                            tracing::warn!("entry for {} has no payload (drift); skipping", id);
                            continue;
                        }
                    };
                    let co_occur_len = entry.primary_sources.len();
                    let best_p_rank = entry.best_primary_rank;
                    let best_e_weight = if entry.best_edge_weight > 0.0 {
                        entry.best_edge_weight
                    } else {
                        0.6
                    };
                    let mut evidence = entry.evidence;
                    // Sort evidence: kind (OneHop < Governs2hop), then path edges
                    evidence.sort_by(|a, b| {
                        a.kind.cmp(&b.kind).then_with(|| {
                            a.path.iter().zip(b.path.iter())
                                .map(|(ae, be)| ae.source.cmp(&be.source)
                                    .then(ae.relation.cmp(&be.relation))
                                    .then(ae.target.cmp(&be.target)))
                                .find(|o| *o != std::cmp::Ordering::Equal)
                                .unwrap_or(a.path.len().cmp(&b.path.len()))
                        })
                    });
                    let hop_decay = if evidence
                        .iter()
                        .any(|e| e.kind == crate::traits::EvidenceKind::OneHop)
                    {
                        0.85
                    } else if evidence
                        .iter()
                        .any(|e| e.kind == crate::traits::EvidenceKind::EpisodeSibling)
                    {
                        0.75
                    } else {
                        0.65
                    };
                    expansion_meta_by_id.insert(
                        id.clone(),
                        (co_occur_len, best_p_rank, best_e_weight, hop_decay),
                    );
                    evidence.truncate(3);
                    results.push(SearchResult {
                        id: id.clone(),
                        score: EXPANSION_BASE_SCORE,
                        payload,
                        evidence: if evidence.is_empty() { None } else { Some(evidence) },
                    });
                }
            }

            // Merge reasoning-inferred rows: a row that the vector/graph pass
            // did not surface but reasoning derived (and whose payload was
            // hydrated to real content) joins the result set. Empty-stub rows
            // carry no content and are never merged, so reasoning cannot
            // invent a result.
            //
            // Admission applies the same predicates the preceding passes
            // apply, because `ReasoningAdapter::execute` returns a hydrated
            // row for the query itself whenever the query equals a memory
            // id, even with no ontology expansion — an unfiltered merge
            // would hand back rows every preceding pass excluded: retired
            // and mesh-conflicting rows, registry rows, archived rows and
            // task / structural row classes (gated by the same escape
            // hatches), and rows outside the requested domains.
            for inferred in inferred_results {
                if inferred.payload.content.is_empty() {
                    continue;
                }
                if row_filter.unreadable(&inferred.payload) {
                    continue;
                }
                let metadata_val = &inferred.payload.metadata;
                if is_retired_at(metadata_val, now) {
                    continue;
                }
                if !include_archived && is_archived(metadata_val) {
                    continue;
                }
                if is_mesh_conflicting(metadata_val) {
                    continue;
                }
                if crate::registry::is_registry_row(metadata_val) {
                    continue;
                }
                if !include_tasks && inferred.payload.memory_type == "task" {
                    continue;
                }
                if STRUCTURAL_MEMORY_TYPES.contains(&inferred.payload.memory_type.as_str()) {
                    continue;
                }
                if !domain_keys.is_empty()
                    && !crate::domain::domain_keys(metadata_val)
                        .iter()
                        .any(|k| domain_keys.contains(k))
                {
                    continue;
                }
                if results.iter().any(|existing| existing.id == inferred.id) {
                    continue;
                }
                results.push(inferred);
            }

            // Decision-shape gain: a `decision`-shaped fact earns a small
            // bonus. Scores here are DISTANCES (lower = better, primary sort
            // is ascending), so the gain is SUBTRACTED to genuinely pull
            // decisions above equivalently-distant unshaped facts (applied
            // before the final sort so the order reflects it).
            if search_mode != crate::traits::SearchMode::Hybrid {
                for r in results.iter_mut() {
                    r.score = (r.score - crate::search::decision_shape_boost(&r.payload.metadata)).max(0.0);
                }
            }

            // Final sort: primaries (DirectMatch, real boosted_distance) first,
            // then expansions (OneHop/Governs2hop, EXPANSION_BASE_SCORE).
            // Within expansions, the admission order (co-occurrence DESC, family order) is preserved.
            results.sort_by(|a, b| {
                let a_is_primary = a.evidence.as_ref().is_some_and(|evs| evs.iter().any(|e| e.kind == crate::traits::EvidenceKind::DirectMatch));
                let b_is_primary = b.evidence.as_ref().is_some_and(|evs| evs.iter().any(|e| e.kind == crate::traits::EvidenceKind::DirectMatch));
                match (a_is_primary, b_is_primary) {
                    (true, false) => std::cmp::Ordering::Less,
                    (false, true) => std::cmp::Ordering::Greater,
                    (true, true) => a.score.partial_cmp(&b.score).unwrap_or(std::cmp::Ordering::Equal),
                    (false, false) => std::cmp::Ordering::Equal, // preserve admission order (stable sort)
                }
            });

            // Incomplete: the widened scan reached its cap before it held
            // `limit` rows the page keeps, so such rows may lie past it; or a
            // row lost between the two turns left a slot no other row filled.
            let incomplete = budget_exhausted || lost_a_row;

            // Hybrid scoring: combine vector, graph, and symbol distances.
            // When search_mode is Hybrid, replace the default search score with the
            // When Hybrid mode is configured, compute normalized hybrid distance
            // from vector distance, graph co-occurrence, and symbol match, then
            // sort ASC by the hybrid score with MemoryId ASC tie-break.
            if search_mode == crate::traits::SearchMode::Hybrid {
                let hybrid_weights = crate::config::Config::from_default_path()
                    .map(|c| c.hybrid_weights)
                    .unwrap_or((0.5, 0.3, 0.2));
                let mut hybrid_results: Vec<SearchResult> = results.clone();
                for sr in &mut hybrid_results {
                    let fb_gain = sr
                        .payload
                        .metadata
                        .get("feedback_score")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0) as f32;
                    // Fusion uses the row's rank in the scan before the
                    // reply's filters dropped rows, so filtering never moves
                    // a kept row up the vector track.
                    let vec_info = vec_rank_by_id.get(&sr.id).map(|&(rank, distance)| {
                        (page_vec_rank.get(&sr.id).copied().unwrap_or(rank), distance)
                    });
                    let lex_info = lex_rank_by_id.get(&sr.id).copied();
                    let exp_info = expansion_meta_by_id.get(&sr.id).copied();

                    let co_from_meta = sr
                        .payload
                        .metadata
                        .get("co_occurrence_count")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    let co_count = if let Some((exp_co, _, _, _)) = exp_info {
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
                    };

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
                    let sym_grade = crate::graph_read::hybrid::compute_symbol_match(
                        query_text.as_deref().unwrap_or(""),
                        &candidate_symbols,
                    );
                    let decision_boost =
                        crate::search::decision_shape_boost(&sr.payload.metadata);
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
                    sr.score = crate::graph_read::hybrid::compute_rrf_distance(
                        &ranked_cand,
                        hybrid_weights,
                        decision_boost,
                        hop_decay,
                    );
                }
                // Sort ASC by hybrid score, tie-break MemoryId ASC.
                hybrid_results.sort_by(|a, b| {
                    a.score
                        .total_cmp(&b.score)
                        .then_with(|| a.id.cmp(&b.id))
                });
                annotate_meaning_ranks(&mut hybrid_results, &vec_rank_by_id);
                results = reserve_normative_and_expansion_slots(hybrid_results, limit);
            }

            Ok(DomainSearchOutcome {
                results,
                mode,
                incomplete,
                window_filled,
            })
        })
        .await;
    let outcome = outcome?;
    // Time-series metrics for this search: REAL measurements rather than the
    // old hardcoded placeholders (0.0 distance / 1.0 latency). The best
    // (lowest) retrieval distance across the final result set and the
    // search's measured wall-clock latency in ms. Flushed periodically into
    // the MemoryMetric table; anomalies pass through the detector + callback.
    let top_distance = outcome
        .results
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
        &metric_ns,
        crate::telemetry::anomaly::MetricKind::RetrievalDistance,
        "search",
        chrono::Utc::now().timestamp(),
        top_distance,
        std::collections::BTreeMap::new(),
    );
    store.metrics.record(
        &metric_ns,
        crate::telemetry::anomaly::Latency,
        "search",
        chrono::Utc::now().timestamp(),
        latency_ms,
        std::collections::BTreeMap::new(),
    );
    Ok(outcome)
}

/// Arguments for the disk-backed Tantivy lexical search entry point.
pub struct TantivyLexicalRequest<'a> {
    pub namespace: &'a str,
    pub query: &'a str,
    pub limit: usize,
    pub include_tasks: bool,
    pub include_archived: bool,
    pub domains: &'a [String],
    pub principal: &'a str,
    pub include_code_ast: bool,
}

/// Arguments for [`LadybugStore::search_hybrid_with_domain`].
pub struct HybridDomainSearchRequest<'a> {
    pub namespace: &'a str,
    pub vector: Vec<f32>,
    pub limit: usize,
    pub include_tasks: bool,
    pub include_archived: bool,
    pub include_code_ast: bool,
    pub domains: &'a [String],
    pub query_text: Option<&'a str>,
    pub exact: bool,
    pub search_mode: crate::traits::SearchMode,
    /// The principal the search reads for; rows it may not read are left
    /// out before the page is cut. Internal callers that see every row pass
    /// `"admin"`.
    pub principal: &'a str,
    /// How many of the `limit` rows the caller shows. A scan widened past
    /// unreadable rows stops once it holds this many rows the caller may
    /// read, and reports itself incomplete only when it holds fewer. `None`
    /// means all `limit` rows.
    pub shown: Option<usize>,
    /// The filters the caller applies to the returned rows. A direct match
    /// that fails them takes no place in the page, and a widened scan counts
    /// only rows that pass them, so what the store counts and returns is
    /// what the reply keeps. Graph-expanded rows are not filtered here.
    pub keeps: Option<std::sync::Arc<crate::domain::ReplyFilters>>,
}

/// Memory types written with a zero vector. They describe where something
/// lives, or record that a machine operation happened, not what it says, so
/// they carry no meaning for a similarity search: directory ingestion's nodes,
/// and the thalamic bus's sentinel and audit rows.
pub(super) const STRUCTURAL_MEMORY_TYPES: [&str; 10] = [
    "directory",
    "file",
    "markdown",
    "freshness_flag",
    "guard_event",
    "community_summary",
    "digital_twin",
    "digital_twin_schema",
    "action_type",
    "action_receipt",
];

/// Row-class predicates for filtering at the store seam.
/// These are applied BEFORE the candidate budget is spent.
pub(super) fn is_archived(metadata: &Value) -> bool {
    // #404: one search-visibility predicate for every read path. The store
    // must agree with Tantivy on both the boolean tombstone written by
    // `archive_memory` and the legacy integer representation.
    crate::lexical::archived_flag(metadata)
}

/// Row-class predicates for filtering at the store seam.
/// These are applied BEFORE the candidate budget is spent.
pub(super) fn is_registry_row(metadata: &Value) -> bool {
    crate::registry::is_registry_row(metadata)
}

/// Delegates to the canonical predicate rather than re-deriving it: the
/// conflict rule is stated once, in `synaptic_mesh::conflict`, so the read
/// surfaces cannot drift into disagreeing about what "conflicting" means.
pub(super) fn is_mesh_conflicting(metadata: &Value) -> bool {
    crate::synaptic_mesh::conflict::is_conflicting_metadata(metadata)
}

/// Ranking gain for a memory that carries `metadata.source` (FEATURE-4).
///
/// Sized against the usage boost's own scale: at access_count = 1 the usage
/// gain is 0.05 * ln(2) ~= 0.035, so a single provenance marker buys roughly
/// two reads' worth of promotion. Enough to settle a tie, small enough that a
/// memory about a different subject does not surface just because somebody
/// dated it.
const SOURCE_RANK_GAIN: f32 = 0.05;

const FEEDBACK_RANK_GAIN: f32 = 0.05;
