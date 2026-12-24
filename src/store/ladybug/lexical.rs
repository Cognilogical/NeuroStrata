use super::is_archived;
use super::is_mesh_conflicting;
use super::is_registry_row;
use super::is_retired_at;
use super::row_source_key;
use super::rows_by_id;
use super::ActiveGenerations;
use super::HashMap;
use super::LadybugStore;
use super::MemoryPayload;
use super::VectorStore;
#[cfg(test)]
use super::LEXICAL_PUBLISH_AFTER_HYDRATION;
use super::QUARANTINE_NAMESPACE;
use anyhow::Result;

/// Rows read per store turn while a lexical search loads its hits, so a
/// waiting writer gets in between.
pub(super) const LEXICAL_ROWS_PER_TURN: usize = 128;

/// The rows stored under the ids of lexical hits, read in batches. Take them
/// out with [`take_lexical_row`], which also finds the others.
pub(super) async fn lexical_rows<'a>(
    store: &LadybugStore,
    namespace: &str,
    ids: impl Iterator<Item = &'a str>,
) -> Result<HashMap<String, MemoryPayload>> {
    let ids: Vec<String> = ids.map(str::to_string).collect();
    let mut rows = HashMap::with_capacity(ids.len());
    for turn in ids.chunks(LEXICAL_ROWS_PER_TURN) {
        let (namespace, turn) = (namespace.to_string(), turn.to_vec());
        rows.extend(
            store
                .with_conn(move |conn| {
                    rows_by_id(conn, Some(&namespace), turn.iter().map(String::as_str))
                })
                .await?,
        );
    }
    Ok(rows)
}

/// The row of one hit. An id no row carries is asked for alone, and only once
/// the search needs it: `get` also finds a legacy row by the id it is known by
/// and repairs the list of those ids.
pub(super) async fn take_lexical_row(
    store: &LadybugStore,
    namespace: &str,
    rows: &mut HashMap<String, MemoryPayload>,
    id: &str,
) -> Result<Option<MemoryPayload>> {
    match rows.remove(id) {
        Some(row) => Ok(Some(row)),
        None => Ok(store.get(namespace, id).await?.map(|(_, row)| row)),
    }
}

/// Upper bound on how many ranked hits one lexical search may examine while
/// backing up a page whose top hits were dropped during hydration (#404).
/// The window doubles from `limit` until the page is full, the index is
/// exhausted, or this cap is reached. Widening stops here so a query whose
/// hits are all rejected cannot scan the whole index.
pub(super) const MAX_LEXICAL_SCAN_ROWS: usize = 1024;

/// Read-gating options shared by the Tantivy hydration backstop.
pub(super) struct LexicalHydrationOptions<'a> {
    pub(super) include_tasks: bool,
    pub(super) include_archived: bool,
    pub(super) include_code_ast: bool,
    pub(super) principal: &'a str,
}

/// Hydrate one batch of lexical hits through every store-side veto.
/// Returns accepted results plus the ids vetoed *only* by the hydrated
/// payload domain predicate, so a stale index domain can trigger the
/// documented unfiltered retry without re-admitting the stale rows.
#[allow(clippy::too_many_arguments)]
pub(super) async fn hydrate_lexical_hits(
    store: &LadybugStore,
    namespace: &str,
    hits: Vec<crate::fts::LexicalHit>,
    options: &crate::fts::SearchOptions,
    active: &ActiveGenerations,
    check_domain: bool,
    skip: &std::collections::HashSet<String>,
    seen: &mut std::collections::HashSet<String>,
    remaining: usize,
) -> Result<(
    Vec<crate::traits::SearchResult>,
    std::collections::HashSet<String>,
    usize,
)> {
    let mut accepted = Vec::new();
    let mut domain_vetoed = std::collections::HashSet::new();
    let mut examined = 0usize;
    let mut rows = HashMap::new();
    for (position, hit) in hits.iter().enumerate() {
        if accepted.len() >= remaining {
            break;
        }
        if position % LEXICAL_ROWS_PER_TURN == 0 {
            let turn = &hits[position..hits.len().min(position + LEXICAL_ROWS_PER_TURN)];
            let unread = turn
                .iter()
                .map(|hit| hit.id.as_str())
                .filter(|id| !skip.contains(*id) && !seen.contains(*id));
            rows = lexical_rows(store, namespace, unread).await?;
        }
        examined += 1;
        if skip.contains(&hit.id) || !seen.insert(hit.id.clone()) {
            continue;
        }
        let Some(payload) = take_lexical_row(store, namespace, &mut rows, &hit.id).await? else {
            continue;
        };
        if !active.reaches_source(
            &hit.id,
            namespace,
            &payload.memory_type,
            row_source_key(&payload.metadata),
        ) {
            continue;
        }
        // Backstop: re-derive the index doc from the hydrated payload and
        // apply the query path's own verdict under the same options.
        let derived = LadybugStore::lexical_doc(namespace, &hit.id, &payload);
        if !crate::fts::doc_visible(&derived, options) {
            continue;
        }
        if check_domain && !crate::fts::domain_matches(&derived, &options.domains) {
            domain_vetoed.insert(hit.id.clone());
            continue;
        }
        accepted.push(crate::traits::SearchResult {
            id: hit.id.clone(),
            score: hit.score,
            payload,
            evidence: Some(vec![crate::traits::SearchEvidence {
                kind: crate::traits::EvidenceKind::DirectMatch,
                path: Vec::new(),
                explanation: "This memory matched the lexical query.".to_string(),
                derivation: vec!["lexical-inhouse".to_string()],
            }]),
        });
    }
    Ok((accepted, domain_vetoed, examined))
}

/// Re-read pointers after the async hydration awaits and drop results a
/// concurrent publish has superseded. Returns the number dropped.
fn retain_reachable_lexical_results(
    results: &mut Vec<crate::traits::SearchResult>,
    active: &ActiveGenerations,
    namespace: &str,
) -> usize {
    let before = results.len();
    results.retain(|r| {
        active.reaches_source(
            &r.id,
            namespace,
            &r.payload.memory_type,
            row_source_key(&r.payload.metadata),
        )
    });
    before - results.len()
}

async fn expanded_lexical_domains(
    store: &LadybugStore,
    namespace: &str,
    domains: &[String],
) -> Vec<String> {
    store.refresh_ontology(namespace).await;
    let ontology = store.get_ontology(namespace);
    let mut expanded = Vec::new();
    for domain in domains {
        if let Some(slug) = ontology.canonical_slug(domain) {
            expanded.extend(ontology.expand_domain(&slug));
        } else if let Some(slug) = crate::domain::normalize_domain_slug(domain) {
            expanded.push(slug);
        }
    }
    expanded
}

/// Revalidate a page selected from the server's frozen lexical snapshot.
/// Snapshot stability governs ranking and offsets only; visibility and access
/// always come from the current store contents.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn revalidate_lexical_snapshot_page(
    store: &LadybugStore,
    namespace: &str,
    results: Vec<crate::traits::SearchResult>,
    principal: &str,
    include_tasks: bool,
    include_archived: bool,
    include_code_ast: bool,
    domains: &[String],
    check_domain: bool,
) -> Result<Vec<crate::traits::SearchResult>> {
    let recheck_ns = namespace.to_string();
    let active = store
        .with_conn(move |conn| ActiveGenerations::read_checked(conn, &recheck_ns))
        .await?;
    let expanded = expanded_lexical_domains(store, namespace, domains).await;
    revalidate_lexical_results(
        store,
        RevalidateRequest {
            namespace,
            results,
            active: &active,
            principal,
            include_tasks,
            include_archived,
            include_code_ast,
            domains: &expanded,
            check_domain,
        },
    )
    .await
}

/// Final visibility gate: re-read every payload immediately before the search
/// returns and re-apply the full store-side predicate set. A writer that
/// archives a row or revokes its ACL between hydration and the response must
/// not leave a revoked row in the page. Refreshed payloads are copied back so
/// the response never carries pre-revocation metadata.
pub(super) struct RevalidateRequest<'a> {
    pub(super) namespace: &'a str,
    pub(super) results: Vec<crate::traits::SearchResult>,
    pub(super) active: &'a ActiveGenerations,
    pub(super) principal: &'a str,
    pub(super) include_tasks: bool,
    pub(super) include_archived: bool,
    pub(super) include_code_ast: bool,
    pub(super) domains: &'a [String],
    pub(super) check_domain: bool,
}

pub(super) async fn revalidate_lexical_results(
    store: &LadybugStore,
    request: RevalidateRequest<'_>,
) -> Result<Vec<crate::traits::SearchResult>> {
    let RevalidateRequest {
        namespace,
        results,
        active,
        principal,
        include_tasks,
        include_archived,
        include_code_ast,
        domains,
        check_domain,
    } = request;
    let mut rows = lexical_rows(store, namespace, results.iter().map(|r| r.id.as_str())).await?;
    let mut kept = Vec::with_capacity(results.len());
    for mut result in results {
        let Some(payload) = take_lexical_row(store, namespace, &mut rows, &result.id).await? else {
            continue;
        };
        if !active.reaches_source(
            &result.id,
            namespace,
            &payload.memory_type,
            row_source_key(&payload.metadata),
        ) {
            continue;
        }
        if !include_tasks && payload.memory_type == "task" {
            continue;
        }
        if !include_code_ast
            && (payload.memory_type == "code_ast" || payload.memory_type == "doc_section")
        {
            continue;
        }
        if !include_archived && is_archived(&payload.metadata) {
            continue;
        }
        if is_registry_row(&payload.metadata) || is_mesh_conflicting(&payload.metadata) {
            continue;
        }
        // Fresh here: a row that expires while others are read must not be
        // admitted against a timestamp captured before that work.
        if is_retired_at(&payload.metadata, chrono::Utc::now().timestamp()) {
            continue;
        }
        // The refreshed payload is authoritative: a row that changed domain
        // or structural class after hydration no longer satisfies the query.
        if check_domain {
            let row_domains = crate::domain::domain_keys(&payload.metadata);
            if !domains.iter().any(|d| row_domains.contains(d)) {
                continue;
            }
        }
        if !crate::rebac::can_read_memory(principal, &payload.user_id, &payload.metadata) {
            continue;
        }
        result.payload = payload;
        kept.push(result);
    }
    Ok(kept)
}

/// Page an in-house lexical search. `offset` skips ranked candidates an
/// earlier truncated page already consumed; `next_offset` reports where the
/// next page resumes. The caller's limit and the bounded scan cap stay
/// separate so a capped page is never presented as complete.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn search_lexical_paged(
    store: &LadybugStore,
    namespace: &str,
    query: &str,
    offset: usize,
    requested_limit: usize,
    include_tasks: bool,
    include_archived: bool,
    domains: &[String],
    principal: &str,
    fuzzy_max_distance: usize,
) -> Result<crate::traits::LexicalSearchOutcome> {
    // The lexical partition is keyed by namespace; `_quarantine` is
    // recovery-only and must never be searchable as a tenant namespace.
    if namespace == QUARANTINE_NAMESPACE {
        return Ok(crate::traits::LexicalSearchOutcome::new(Vec::new(), false));
    }
    // Bound the continuation offset before it reaches any fetch arithmetic.
    // A cursor beyond this ceiling cannot be honored, but it stays finite and
    // the honest `incomplete` flag tells the caller the scan was truncated.
    const MAX_LEXICAL_TOTAL_ROWS: usize = MAX_LEXICAL_SCAN_ROWS * 8;
    let offset = offset.min(MAX_LEXICAL_TOTAL_ROWS);
    let limit = requested_limit.min(MAX_LEXICAL_SCAN_ROWS);
    let cap_restricted = requested_limit > limit;
    let ns_owned = namespace.to_string();
    let mut active = store
        .with_conn(move |conn| ActiveGenerations::read_checked(conn, &ns_owned))
        .await?;
    let expanded = expanded_lexical_domains(store, namespace, domains).await;
    let now = chrono::Utc::now().timestamp();
    let mut options = crate::fts::SearchOptions {
        now,
        as_of: None,
        include_tasks,
        include_archived,
        principal: principal.to_string(),
        domains: expanded,
        fuzzy_max_distance: fuzzy_max_distance.min(2),
        limit,
    };
    // Hydration vetoes (generation reachability, ACL, retirement and the
    // stale-index backstops) can drop hits after the index filled the page.
    let cap = MAX_LEXICAL_SCAN_ROWS.max(limit);
    let mut width = limit.saturating_mul(4).max(limit).min(cap);
    let mut results = Vec::with_capacity(limit);
    let mut seen = std::collections::HashSet::new();
    let mut domain_vetoed = std::collections::HashSet::new();
    let mut domain_filter_applied;
    let mut last_fetched;
    let mut full_fetch;
    let mut examined = offset;
    let mut retried_saturated = false;
    let mut retry_budget_exhausted = false;
    loop {
        // A concurrent publish can invalidate the loaded partition between
        // attempts; reload it before reusing the same or a widened window.
        store.ensure_lexical_loaded(namespace).await?;
        // Fetch the consumed prefix plus a fresh window. Skipping offset
        // inside a capped prefix alone can never reach later matches.
        let fetch = offset.saturating_add(width).min(MAX_LEXICAL_TOTAL_ROWS);
        options.limit = fetch;
        let outcome = store
            .lexical
            .read()
            .expect("lexical index lock")
            .search(namespace, query, &options);
        last_fetched = outcome.hits.len();
        full_fetch = last_fetched >= fetch;
        domain_filter_applied = outcome.domain_filter_applied;
        // Resume below the prefix consumed by an earlier page.
        let page_hits: Vec<_> = outcome.hits.into_iter().skip(offset).collect();
        // Honor the index's own verdict: when the fts layer fell back to an
        // unfiltered search because no row matched the domain, hydration must
        // not re-apply the veto that the fallback deliberately lifted.
        let (batch, vetoed, hydrate_examined) = hydrate_lexical_hits(
            store,
            namespace,
            page_hits,
            &options,
            &active,
            domain_filter_applied,
            &std::collections::HashSet::new(),
            &mut seen,
            limit - results.len(),
        )
        .await?;
        results.extend(batch);
        domain_vetoed.extend(vetoed);
        examined = examined.max(offset.saturating_add(hydrate_examined));
        #[cfg(test)]
        if let Some((source, generation)) =
            LEXICAL_PUBLISH_AFTER_HYDRATION.with(|pending| pending.borrow_mut().pop_front())
        {
            store
                .publish_generation(namespace, &source, generation)
                .await?;
        }
        // Revalidate pointers after the async awaits; a publish may have
        // flipped an active generation in the meantime.
        let recheck_ns = namespace.to_string();
        let current = store
            .with_conn(move |conn| ActiveGenerations::read_checked(conn, &recheck_ns))
            .await?;
        let removed = retain_reachable_lexical_results(&mut results, &current, namespace);
        active = current;
        if results.len() >= limit || fetch >= MAX_LEXICAL_TOTAL_ROWS {
            break;
        }
        // A publish race can drop a hit after hydration filled the page. Keep
        // widening while either vetoes or that revalidation left eligible
        // candidates below the examined prefix.
        if last_fetched < fetch && removed == 0 {
            break;
        }
        let next_width = width.saturating_mul(2).min(cap);
        if next_width == width {
            if removed == 0 {
                // A saturated window without publish removals cannot progress.
                break;
            }
            if retried_saturated {
                // Sustained publication must not turn the bounded scan into an
                // unbounded reload/rescan loop.
                retry_budget_exhausted = true;
                break;
            }
            retried_saturated = true;
        }
        width = next_width;
    }

    // A short fetch proves exhaustion unless sustained publication exhausted
    // the retry budget; either that budget or a full fetch means truncation.
    let mut incomplete = full_fetch || retry_budget_exhausted;
    if results.is_empty() && !domain_vetoed.is_empty() && !options.domains.is_empty() {
        // Stale index domain metadata selected hits whose hydrated payloads
        // reject the domain: retry unfiltered, but never re-admit those ids.
        let mut fallback_options = options.clone();
        fallback_options.domains.clear();
        // The fallback ranking also starts at rank zero: fetch the consumed
        // prefix so the caller's offset is honored here too.
        fallback_options.limit = offset.saturating_add(cap).min(MAX_LEXICAL_TOTAL_ROWS);
        // The publish that exhausted the retry budget also invalidated the
        // partition; fallback must not read the invalidated empty index.
        store.ensure_lexical_loaded(namespace).await?;
        let fallback = store.lexical.read().expect("lexical index lock").search(
            namespace,
            query,
            &fallback_options,
        );
        let fallback_fetched = fallback.hits.len();
        let fallback_full = fallback_fetched >= fallback_options.limit;
        let fallback_hits = fallback.hits.into_iter().skip(offset).collect();
        let (mut fallback_results, _, fallback_examined) = hydrate_lexical_hits(
            store,
            namespace,
            fallback_hits,
            &fallback_options,
            &active,
            false,
            &domain_vetoed,
            &mut seen,
            limit,
        )
        .await?;
        examined = offset.saturating_add(fallback_examined);
        let recheck_ns = namespace.to_string();
        let current = store
            .with_conn(move |conn| ActiveGenerations::read_checked(conn, &recheck_ns))
            .await?;
        retain_reachable_lexical_results(&mut fallback_results, &current, namespace);
        results = fallback_results;
        domain_filter_applied = false;
        incomplete = fallback_full || retry_budget_exhausted;
    }
    // A request larger than the scan cap cannot be satisfied even when the
    // capped page is full: say so instead of implying completion.
    incomplete |= cap_restricted && results.len() >= limit;

    let recheck_ns = namespace.to_string();
    let current = store
        .with_conn(move |conn| ActiveGenerations::read_checked(conn, &recheck_ns))
        .await?;
    let before_revalidation = results.len();
    let results = revalidate_lexical_results(
        store,
        RevalidateRequest {
            namespace,
            results,
            active: &current,
            principal,
            include_tasks,
            include_archived,
            include_code_ast: true,
            domains: &options.domains,
            check_domain: domain_filter_applied,
        },
    )
    .await?;
    incomplete |= results.len() < before_revalidation;
    let next_offset = examined;
    Ok(crate::traits::LexicalSearchOutcome {
        results,
        domain_filter_applied,
        incomplete,
        // Diagnostic only: handler-side continuation uses a stable snapshot,
        // and this count never advances past a candidate the caller did not
        // receive.
        next_offset,
    })
}
