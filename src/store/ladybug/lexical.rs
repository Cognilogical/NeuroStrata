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
/// The window starts at four times `limit` (within this cap) and doubles
/// until the page is full, the index is exhausted, or this cap is reached. Widening stops here so a query whose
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

#[cfg(test)]
use super::current_store_bytes_at;
use super::effective_valid_to;
use super::escape_ladybug_string;
use super::estimate_field_row_bytes;
use super::parse_metadata_or_warn;
use super::search_inner;
use super::CallerScope;
use super::HybridDomainSearchRequest;
use super::RowResult;
use super::SearchInnerRequest;
use super::SearchPage;
use super::SearchVisibility;
use super::TantivyLexicalRequest;
use super::STRUCTURAL_MEMORY_TYPES;
use crate::parser::ingest::split_scoped_id;
use crate::traits::DomainSearchOutcome;
use crate::traits::SearchResult;
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;

impl LadybugStore {
    /// Build the lexical view of one stored row. The engine deliberately does
    /// not parse JSON, so every filter flag is decided here, next to the store's
    /// other row-class predicates.
    pub(super) fn lexical_doc(
        namespace: &str,
        id: &str,
        payload: &MemoryPayload,
    ) -> crate::fts::LexicalDoc {
        let metadata = &payload.metadata;
        let mut doc = crate::fts::LexicalDoc::new(
            id.to_string(),
            namespace.to_string(),
            payload.memory_type.clone(),
            payload.content.clone(),
        );
        doc.symbol = metadata
            .get("symbol")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        doc.location = payload.location.clone();
        doc.valid_from = metadata.get("valid_from").and_then(|v| v.as_i64());
        // The in-house engine and the WASM export judge retirement from this
        // field alone, so it carries the same reading is_retired_at uses.
        doc.valid_to = effective_valid_to(metadata, chrono::Utc::now().timestamp());
        doc.archived = is_archived(metadata);
        // PAR-02 B4 owner parity: the vector route resolves the owner as
        // user_id, then metadata.user_id / mesh / lifecycle. Using the raw
        // payload field here made a row with an empty user_id and a metadata
        // owner unowned on the lexical route only.
        doc.user_id = crate::rebac::extract_resource_owner(&payload.user_id, metadata);
        // Canonical ACL extraction (string and {principal, role} entries, with
        // the fail-closed sentinel for wholly malformed arrays). A string-only
        // parse here made object-only ACLs look unrestricted to lexical search.
        doc.visible_to = crate::rebac::extract_visible_to(metadata);
        doc.domains = crate::domain::domain_keys(metadata);
        doc.structural = STRUCTURAL_MEMORY_TYPES.contains(&payload.memory_type.as_str());
        doc.registry = crate::registry::is_registry_row(metadata);
        doc.conflicting = is_mesh_conflicting(metadata);
        // #149: the id carries the staged generation; the source identity
        // carries the worktree whose pointer governs it. Both are absent on
        // legacy/unscoped rows, which stay visible.
        doc.generation = split_scoped_id(id)
            .map(|(_, generation, _)| generation)
            .unwrap_or(0);
        doc.source_key = row_source_key(metadata).unwrap_or_default().to_string();
        doc
    }

    pub(super) fn lexical_apply_doc(&self, doc: crate::fts::LexicalDoc) {
        if let Some(ref idx) = *self
            .tantivy_lexical
            .read()
            .unwrap_or_else(|e| e.into_inner())
        {
            let mut meta = serde_json::Map::new();
            if !doc.symbol.is_empty() {
                meta.insert("symbol".to_string(), Value::String(doc.symbol.clone()));
            }
            if let Some(vf) = doc.valid_from {
                meta.insert("valid_from".to_string(), Value::Number(vf.into()));
            }
            if let Some(vt) = doc.valid_to {
                meta.insert("valid_to".to_string(), Value::Number(vt.into()));
            }
            if doc.archived {
                meta.insert("archived".to_string(), Value::Number(1.into()));
            }
            // Preserve the exclusion flags lexical_doc decided: upsert_memory
            // re-derives them from payload metadata via is_registry_row /
            // is_conflicting_metadata, so dropping them here would index rows
            // the rebuild path (full payloads) correctly excludes.
            if doc.registry {
                meta.insert(
                    "domain_registry".to_string(),
                    serde_json::json!({"domains": []}),
                );
            }
            if doc.conflicting {
                meta.insert("mesh".to_string(), serde_json::json!({"conflict": true}));
            }
            let payload = MemoryPayload {
                content: doc.content.clone(),
                user_id: doc.user_id.clone(),
                memory_type: doc.memory_type.clone(),
                agent_name: None,
                location: doc.location.clone(),
                location_lines: String::new(),
                metadata: Value::Object(meta),
            };
            if let Err(e) = idx.upsert_memory(&doc.namespace, &doc.id, &payload) {
                tracing::warn!(
                    "tantivy upsert_memory failed for {}:{}: {e}",
                    doc.namespace,
                    doc.id
                );
            }
        }
        // A scoped write can stage an unpublished row or update an active one
        // (archive, metadata, content). Rather than resolving the pointer on
        // every ingest write, drop the in-memory partition: the next read
        // reloads the active view from the database. Staged rows therefore
        // never rank, and an active row's new payload is picked up. The
        // Tantivy copy is written either way; its query filter runs before
        // TopDocs collects.
        if doc.generation != 0 {
            self.invalidate_inhouse_lexical(&doc.namespace);
            return;
        }
        let loaded = self.lexical_loaded.read().expect("lexical loaded lock");
        if !loaded.contains(&doc.namespace) {
            return;
        }
        drop(loaded);
        self.lexical
            .write()
            .expect("lexical index lock")
            .upsert(doc);
    }

    pub(super) fn lexical_remove_doc(&self, namespace: &str, id: &str) {
        if let Some(ref idx) = *self
            .tantivy_lexical
            .read()
            .unwrap_or_else(|e| e.into_inner())
        {
            if let Err(e) = idx.delete_memory(namespace, id) {
                tracing::warn!("tantivy delete_memory failed for {namespace}:{id}: {e}");
            }
        }
        let loaded = self.lexical_loaded.read().expect("lexical loaded lock");
        if !loaded.contains(namespace) {
            return;
        }
        drop(loaded);
        self.lexical
            .write()
            .expect("lexical index lock")
            .remove(namespace, id);
    }

    pub(super) fn lexical_remove_where<F>(&self, namespace: &str, predicate: F)
    where
        F: FnMut(&crate::fts::LexicalDoc) -> bool,
    {
        let loaded = self.lexical_loaded.read().expect("lexical loaded lock");
        if !loaded.contains(namespace) {
            return;
        }
        drop(loaded);
        self.lexical
            .write()
            .expect("lexical index lock")
            .remove_where(namespace, predicate);
    }

    /// `VectorStore::search` with explicit `include_code_ast` gating: when it
    /// is false, ingested code and document rows (`code_ast`, `doc_section`)
    /// are left out before the candidate budget is spent, so they never take
    /// a slot another memory could have filled.
    pub async fn search_with_code_ast(
        &self,
        principal: &str,
        namespace: &str,
        vector: Vec<f32>,
        limit: usize,
        include_code_ast: bool,
    ) -> Result<Vec<SearchResult>> {
        let outcome = search_inner(
            self,
            SearchInnerRequest {
                principal,
                namespace,
                vector,
                limit,
                include_tasks: false,
                include_archived: false,
                include_code_ast,
                domain_keys: HashSet::new(),
                query_text: None,
                exact: true,
                search_mode: crate::traits::SearchMode::Default,
                shown: None,
                keeps: None,
                asked_domain_keys: None,
            },
        )
        .await?;
        Ok(outcome.results)
    }

    /// Search with domain expansion, explicit `include_code_ast` gating, and
    /// configurable `SearchMode` (`Default` vs `Hybrid` RRF).
    pub async fn search_hybrid_with_domain(
        &self,
        request: HybridDomainSearchRequest<'_>,
    ) -> Result<DomainSearchOutcome> {
        let HybridDomainSearchRequest {
            namespace,
            vector,
            limit,
            include_tasks,
            include_archived,
            include_code_ast,
            domains,
            query_text,
            exact,
            search_mode,
            principal,
            shown,
            keeps,
        } = request;
        self.refresh_ontology(namespace).await;
        let ontology = self.get_ontology(namespace);

        let mut expanded: HashSet<String> = HashSet::new();
        let reasoner = crate::rdf::reasoning::ReasoningAdapter::new();
        for d in domains {
            if let Some(slug) = ontology.canonical_slug(d) {
                for e in reasoner.expand_domain(&ontology, &slug) {
                    expanded.insert(e);
                }
            } else if let Some(s) = crate::domain::normalize_domain_slug(d) {
                expanded.insert(s);
            }
        }
        let domain_keys: HashSet<String> = expanded;
        // The same keys the reply narrows to when it leaves child domains out.
        let asked_domain_keys = keeps
            .as_ref()
            .filter(|k| k.asked_domains_only && !domains.is_empty())
            .map(|_| {
                domains
                    .iter()
                    .filter_map(|d| {
                        ontology
                            .canonical_slug(d)
                            .or_else(|| crate::domain::normalize_domain_slug(d))
                    })
                    .collect::<HashSet<String>>()
            });
        let query_owned = query_text.map(|s| s.to_string());
        let outcome = search_inner(
            self,
            SearchInnerRequest {
                principal,
                namespace,
                vector,
                limit,
                include_tasks,
                include_archived,
                include_code_ast,
                domain_keys,
                query_text: query_owned,
                exact,
                search_mode,
                shown,
                keeps,
                asked_domain_keys,
            },
        )
        .await?;
        if outcome.incomplete {
            tracing::debug!(
                "search_with_domain in '{}' stopped short of a full page of kept rows ({} results); outcome.incomplete=true",
                namespace,
                outcome.results.len()
            );
        }
        Ok(outcome)
    }

    pub(super) async fn ensure_lexical_loaded(&self, namespace: &str) -> Result<()> {
        // `#8`: never index the recovery namespace into a tenant lexical
        // partition.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(());
        }
        if self
            .lexical_loaded
            .read()
            .expect("lexical loaded lock")
            .contains(namespace)
        {
            return Ok(());
        }

        // A publish/abort can land while the fetch is in flight. The epoch is
        // bumped before the cache is cleared, and re-checked under the index
        // lock, so a load that raced an invalidation cannot install the
        // superseded generation nor mark the namespace loaded.
        for _ in 0..2 {
            let epoch = self.lexical_epoch.load(std::sync::atomic::Ordering::SeqCst);
            let namespace_owned = namespace.to_string();
            let docs = self
                .with_conn(move |conn| {
                    let safe_ns = escape_ladybug_string(&namespace_owned);
                    let query = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{}' RETURN m.id, m.content, m.user_id, m.memory_type, m.location, m.metadata",
                        safe_ns
                    );
                    let rows = conn.query(&query)?;
                    // #149: load only rows the active pointers still reach.
                    let active = ActiveGenerations::read_checked(conn, &namespace_owned)?;
                    let mut docs = Vec::new();
                    for row in rows {
                        let row = row.row_result()?;
                        let id: String = format!("{}", row[0]);
                        let content: String = format!("{}", row[1]);
                        let user_id: String = format!("{}", row[2]);
                        let memory_type: String = format!("{}", row[3]);
                        let location: String = format!("{}", row[4]);
                        let metadata_str: String = format!("{}", row[5]);
                        let metadata: Value =
                            parse_metadata_or_warn(&metadata_str, "metadata");
                        let payload = MemoryPayload {
                            content,
                            user_id,
                            memory_type,
                            agent_name: None,
                            location,
                            location_lines: String::new(),
                            metadata,
                        };
                        let doc = Self::lexical_doc(&namespace_owned, &id, &payload);
                        let source =
                            (!doc.source_key.is_empty()).then_some(doc.source_key.as_str());
                        if !active.reaches_source(
                            &doc.id,
                            &namespace_owned,
                            &doc.memory_type,
                            source,
                        ) {
                            continue;
                        }
                        docs.push(doc);
                    }
                    Ok(docs)
                })
                .await?;

            {
                let mut index = self.lexical.write().unwrap_or_else(|e| e.into_inner());
                if self.lexical_epoch.load(std::sync::atomic::Ordering::SeqCst) != epoch {
                    // Invalidated mid-load: fetch the active view again.
                    continue;
                }
                // Another search may have loaded the namespace meanwhile: rows
                // it holds already cost nothing here.
                for doc in docs {
                    index.add(doc);
                }
                self.lexical_loaded
                    .write()
                    .expect("lexical loaded lock")
                    .insert(namespace.to_string());
            }
            return Ok(());
        }

        // Two invalidations in a row: leave the partition unloaded so the next
        // read retries; this call degrades to "no in-house hits", never stale
        // ones.
        Ok(())
    }

    pub fn local_path(&self) -> &std::path::Path {
        &self.local_path
    }

    /// The store's current on-disk footprint (database plus both WAL sides).
    #[cfg(test)]
    pub fn current_store_bytes(&self) -> u64 {
        current_store_bytes_at(&self.local_path)
    }

    pub fn metrics(&self) -> &crate::time_series::TimeSeriesStore {
        &self.metrics
    }

    pub fn tantivy_index_dir(&self) -> PathBuf {
        let mut os = self.local_path.as_os_str().to_os_string();
        os.push(".tantivy");
        PathBuf::from(os)
    }

    fn ensure_tantivy_open(&self) -> Result<()> {
        if self
            .tantivy_lexical
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return Ok(());
        }
        let dir = self.tantivy_index_dir();
        // An existing directory is opened as-is first: recreating it would
        // silently drop the persisted index. Only a fresh/failed open falls
        // back to create-or-rebuild semantics.
        let idx = if dir.exists() {
            match crate::lexical::TantivyLexicalIndex::open(&dir) {
                Ok(idx) => {
                    let _ = idx.index_dir();
                    idx
                }
                Err(_) => crate::lexical::TantivyLexicalIndex::open_or_create(&dir)?,
            }
        } else {
            crate::lexical::TantivyLexicalIndex::open_or_create(&dir)?
        };
        *self
            .tantivy_lexical
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(idx);
        Ok(())
    }

    /// Rebuild the disk-backed Tantivy lexical index from stored Memory rows.
    pub async fn rebuild_tantivy_lexical(
        &self,
        namespace: Option<&str>,
    ) -> Result<(usize, String)> {
        let _guard = self.lexical_refresh_lock.lock().await;
        self.rebuild_tantivy_lexical_locked(namespace).await
    }

    /// The rebuild body. Callers must hold `lexical_refresh_lock`: it
    /// serialises the fetch/install with `publish_generation`'s refresh, so a
    /// rebuild that read the pre-publish rows cannot replace the namespace
    /// after the refresh installed the new generation.
    async fn rebuild_tantivy_lexical_locked(
        &self,
        namespace: Option<&str>,
    ) -> Result<(usize, String)> {
        // `#8`: the recovery namespace is never part of the tenant index, and
        // a whole-store rebuild skips its rows below.
        if namespace == Some(QUARANTINE_NAMESPACE) {
            return Ok((0, crate::lexical::INDEX_VERSION.to_string()));
        }
        self.init("default").await?;
        let ns_opt = namespace.map(|s| s.to_string());
        let rows_data = self
            .with_conn(move |conn| {
                let query = match &ns_opt {
                    Some(ns) => format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{}' RETURN m.namespace, m.id, m.content, m.user_id, m.memory_type, m.location, m.agent_name, m.location_lines, m.metadata",
                        escape_ladybug_string(ns)
                    ),
                    None => "MATCH (m:Memory) RETURN m.namespace, m.id, m.content, m.user_id, m.memory_type, m.location, m.agent_name, m.location_lines, m.metadata".to_string(),
                };
                let rows = conn.query(&query)?;
                let mut out = Vec::new();
                // #149: index only rows the active pointers still reach. The
                // snapshot is per namespace; a whole-store rebuild reuses it.
                let mut snapshots: HashMap<String, ActiveGenerations> = HashMap::new();
                for row in rows {
                    let row = row.row_result()?;
                    let ns: String = format!("{}", row[0]);
                    // `#8`: a whole-store rebuild never indexes quarantine.
                    if ns == QUARANTINE_NAMESPACE {
                        continue;
                    }
                    let id: String = format!("{}", row[1]);
                    let content: String = format!("{}", row[2]);
                    let user_id: String = format!("{}", row[3]);
                    let memory_type: String = format!("{}", row[4]);
                    let location: String = format!("{}", row[5]);
                    let agent_name: String = format!("{}", row[6]);
                    let location_lines: String = format!("{}", row[7]);
                    let metadata_str: String = format!("{}", row[8]);
                    let metadata: Value =
                        parse_metadata_or_warn(&metadata_str, "metadata");
                    let payload = MemoryPayload {
                        content,
                        user_id,
                        memory_type,
                        agent_name: if agent_name.is_empty() || agent_name == "unknown" {
                            None
                        } else {
                            Some(agent_name)
                        },
                        location,
                        location_lines,
                        metadata,
                    };
                    let active = match snapshots.entry(ns.clone()) {
                        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            entry.insert(ActiveGenerations::read_checked(conn, &ns)?)
                        }
                    };
                    let source = row_source_key(&payload.metadata);
                    if !active.reaches_source(&id, &ns, &payload.memory_type, source) {
                        continue;
                    }
                    out.push((ns, id, payload));
                }
                Ok(out)
            })
            .await?;

        self.ensure_tantivy_open()?;
        let indexed = {
            let guard = self
                .tantivy_lexical
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let idx = guard.as_ref().expect("tantivy open");
            idx.rebuild_scoped(&rows_data, namespace)?
        };
        Ok((indexed, crate::lexical::INDEX_VERSION.to_string()))
    }

    /// #149 C3: drop the namespace's cached lexical view and rebuild it from
    /// the rows the new pointer reaches.
    ///
    /// Best-effort by design: the graph flip already committed, and every
    /// lexical read re-checks the row's generation against the pointers, so a
    /// failed refresh delays index hygiene but cannot surface a stale row. The
    /// next load/rebuild retries.
    pub(super) async fn refresh_lexical_after_pointer_change(&self, namespace: &str) {
        // Hold the refresh lock across invalidation and rebuild: a concurrent
        // rebuild that fetched the pre-publish rows waits here instead of
        // replacing the namespace after the refresh completes.
        let _guard = self.lexical_refresh_lock.lock().await;
        self.invalidate_inhouse_lexical(namespace);
        let tantivy_open = self
            .tantivy_lexical
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if tantivy_open {
            if let Err(e) = self.rebuild_tantivy_lexical_locked(Some(namespace)).await {
                tracing::warn!("lexical refresh after publish failed for {namespace}: {e}");
            }
        }
    }

    /// Drop a namespace's in-memory partition. Bumps the epoch before
    /// clearing so a load that fetched before this point sees the new epoch
    /// under the index lock and refetches instead of marking the namespace
    /// loaded with superseded or stale documents.
    fn invalidate_inhouse_lexical(&self, namespace: &str) {
        self.lexical_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut index = self.lexical.write().unwrap_or_else(|e| e.into_inner());
        index.clear_namespace(namespace);
        self.lexical_loaded
            .write()
            .expect("lexical loaded lock")
            .remove(namespace);
    }

    /// Hydrate a slice of Tantivy hits into visible search results.
    ///
    /// The index entry is a derived, possibly stale view of the row. Every
    /// backstop the index promised (namespace, generation/source, task and
    /// code-AST gating, archive tombstone, registry/conflict exclusion,
    /// retirement, and ReBAC ACL including object-form `visible_to`) is
    /// re-asked of the store here, so a corrupted or stale index cannot leak
    /// a restricted row. Hits are returned in the same `(score, id)` order the
    /// index produced.
    pub(super) async fn hydrate_lexical_hits(
        &self,
        namespace: &str,
        hits: &[crate::lexical::TantivyHit],
        active: &ActiveGenerations,
        options: &LexicalHydrationOptions<'_>,
    ) -> Result<Vec<crate::traits::SearchResult>> {
        // Defense in depth: the index query already scopes to `namespace`,
        // but a hit whose stored namespace drifted (stale cross-namespace
        // row) must not surface outside its own namespace.
        let hits = hits.iter().filter(|hit| hit.namespace == namespace);
        let mut rows =
            lexical_rows(self, namespace, hits.clone().map(|hit| hit.id.as_str())).await?;
        let mut candidates = Vec::new();
        for hit in hits {
            let Some(payload) = take_lexical_row(self, namespace, &mut rows, &hit.id).await? else {
                continue;
            };
            // #149 C2.4: a superseded or still-staged row must not surface
            // even when the index entry is stale. The row's own source
            // decides, so two worktrees sharing a namespace stay separate.
            if !active.reaches_source(
                &hit.id,
                namespace,
                &payload.memory_type,
                row_source_key(&payload.metadata),
            ) {
                continue;
            }
            if !options.include_tasks && payload.memory_type == "task" {
                continue;
            }
            if !options.include_code_ast
                && (payload.memory_type == "code_ast" || payload.memory_type == "doc_section")
            {
                continue;
            }
            // Defense in depth: never surface an archived row when the caller
            // excluded archived rows, even if its index entry predates the
            // tombstone fix. One predicate covers both tombstone shapes.
            if !options.include_archived && crate::lexical::archived_flag(&payload.metadata) {
                continue;
            }
            // Defense in depth: registry and mesh-conflicting rows are
            // excluded at index time, but a stale index entry must not
            // surface them either (the in-house engine's doc_visible
            // rejects both classes on every read).
            if is_registry_row(&payload.metadata) || is_mesh_conflicting(&payload.metadata) {
                continue;
            }
            // Defense in depth: never surface a retired row, even if its
            // index entry predates the valid_to handling. Uses the
            // is_retired_at predicate defined in this module: a non-null
            // valid_to that does not parse as an integer reads as 0,
            // i.e. retired.
            if is_retired_at(&payload.metadata, chrono::Utc::now().timestamp()) {
                continue;
            }
            if !crate::rebac::can_read_memory(
                options.principal,
                &payload.user_id,
                &payload.metadata,
            ) {
                continue;
            }
            candidates.push(crate::traits::SearchResult {
                id: hit.id.clone(),
                score: hit.score,
                payload,
                evidence: Some(vec![crate::traits::SearchEvidence {
                    kind: crate::traits::EvidenceKind::DirectMatch,
                    path: Vec::new(),
                    explanation: "Matched via Tantivy full-text lexical index.".to_string(),
                    derivation: vec!["lexical".to_string()],
                }]),
            });
        }
        Ok(candidates)
    }

    /// Search using the disk-backed Tantivy lexical index, hydrating payloads from LadybugDB.
    ///
    /// Test-only positional convenience over [`TantivyLexicalRequest`]; the
    /// production entry point is [`Self::search_tantivy_lexical_with_options`].
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub async fn search_tantivy_lexical(
        &self,
        namespace: &str,
        query: &str,
        limit: usize,
        visibility: SearchVisibility,
        caller: CallerScope<'_>,
    ) -> Result<crate::traits::LexicalSearchOutcome> {
        let SearchVisibility {
            include_tasks,
            include_archived,
        } = visibility;
        let CallerScope { domains, principal } = caller;
        self.search_tantivy_lexical_with_options(TantivyLexicalRequest {
            namespace,
            query,
            limit,
            include_tasks,
            include_archived,
            domains,
            principal,
            include_code_ast: true,
        })
        .await
    }

    /// Search using the disk-backed Tantivy lexical index with explicit `include_code_ast` gating.
    pub async fn search_tantivy_lexical_with_options(
        &self,
        request: TantivyLexicalRequest<'_>,
    ) -> Result<crate::traits::LexicalSearchOutcome> {
        let TantivyLexicalRequest {
            namespace,
            query,
            limit,
            include_tasks,
            include_archived,
            domains,
            principal,
            include_code_ast,
        } = request;
        self.search_tantivy_lexical_paged(
            namespace,
            query,
            SearchPage { offset: 0, limit },
            SearchVisibility {
                include_tasks,
                include_archived,
            },
            CallerScope { domains, principal },
            include_code_ast,
        )
        .await
    }

    /// Page a Tantivy lexical search. `offset` skips ranked candidates an
    /// earlier truncated page already consumed; `next_offset` reports where
    /// the next page resumes.
    ///
    /// A fixed window can come back short: hydration re-asks the store for
    /// every backstop the index promised, so a stale index entry (archived,
    /// retired, ACL-revoked, superseded generation) is dropped after it
    /// consumed a slot. The window therefore doubles until the page fills,
    /// the index runs out, or [`MAX_LEXICAL_SCAN_ROWS`] is reached; a page
    /// that still cannot be filled is reported as `incomplete` rather than
    /// silently presented as the end of the results.
    pub async fn search_tantivy_lexical_paged(
        &self,
        namespace: &str,
        query: &str,
        page: SearchPage,
        visibility: SearchVisibility,
        caller: CallerScope<'_>,
        include_code_ast: bool,
    ) -> Result<crate::traits::LexicalSearchOutcome> {
        let SearchPage { offset, limit } = page;
        let SearchVisibility {
            include_tasks,
            include_archived,
        } = visibility;
        let CallerScope { domains, principal } = caller;
        // Recovery-only rows must not enter the disk-backed tenant index.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(crate::traits::LexicalSearchOutcome::new(Vec::new(), false));
        }
        self.init(namespace).await?;
        if self
            .tantivy_lexical
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
        {
            let _ = self.rebuild_tantivy_lexical(Some(namespace)).await?;
        }
        // #149: read the pointers once for the whole page, then use the same
        // snapshot for the query clause (no stale row consumes a slot) and
        // for hydration (per-source re-check).
        let ns_owned = namespace.to_string();
        // ns-748: fail closed on read errors. A swallowed read error used to
        // look like "no pointers" and skipped generation filtering, admitting
        // staged/superseded docs.
        let active = self
            .with_conn(move |conn| ActiveGenerations::read_checked(conn, &ns_owned))
            .await?;
        // ns-748: match shared reachability. With no pointer rows at all
        // (`is_empty`), nothing is superseded and `reaches` keeps scoped rows,
        // so pass None to keep them searchable. Once pointer rows exist, apply
        // the generation clause so staged/superseded scoped docs are excluded
        // before TopDocs even when the active set is empty (scoped gen>0 rows
        // drop, unscoped gen0 rows stay).
        let active_set = if active.is_empty() {
            None
        } else {
            Some(active.active_generations_u64())
        };
        // Clamp before any arithmetic: a hostile offset must not turn into an
        // unbounded TopDocs request or overflow the engine's internal x8.
        let offset = offset.min(MAX_LEXICAL_SCAN_ROWS);
        let hydration_options = LexicalHydrationOptions {
            include_tasks,
            include_archived,
            include_code_ast,
            principal,
        };
        let matches_domains = |result: &crate::traits::SearchResult| {
            if domains.is_empty() {
                return true;
            }
            let row_domains = crate::domain::domain_keys(&result.payload.metadata);
            domains.iter().any(|d| row_domains.contains(d))
        };
        // A request larger than the scan cap cannot be satisfied even when the
        // capped page comes back full: say so instead of implying completion.
        let cap_restricted = limit > MAX_LEXICAL_SCAN_ROWS;
        let target = limit.clamp(1, MAX_LEXICAL_SCAN_ROWS);
        // Keep the historical `limit * 4` first fetch as the floor, then
        // double only when hydration drops enough hits to shorten the page.
        let mut window = target
            .saturating_mul(4)
            .clamp(target, MAX_LEXICAL_SCAN_ROWS);
        let mut attempted: HashSet<String> = HashSet::new();
        let mut hydrated_by_id: HashMap<String, crate::traits::SearchResult> = HashMap::new();
        let mut candidates: Vec<crate::traits::SearchResult> = Vec::new();
        let mut unfiltered: Vec<crate::traits::SearchResult> = Vec::new();
        let mut examined: usize;
        let last_exhausted = loop {
            let fetch = offset
                .saturating_add(window)
                .min(MAX_LEXICAL_SCAN_ROWS.saturating_mul(2));
            let hits = {
                let guard = self
                    .tantivy_lexical
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                let idx = guard.as_ref().expect("tantivy open");
                idx.search_with_active_generations(crate::lexical::LexicalSearchRequest {
                    namespace,
                    query_str: query,
                    limit: fetch,
                    include_tasks,
                    include_archived,
                    as_of: None,
                    active_generations: active_set.as_ref(),
                    include_code_ast,
                })?
            };
            let fetched = hits.len();
            // The caller's cursor skips candidates an earlier page already
            // examined; those are never re-hydrated for this page.
            let page_hits: Vec<_> = hits.into_iter().skip(offset).collect();
            // Hydrate by id, not by prefix position. Widening a window can
            // shift tied hits across the old boundary; a positional slice
            // then re-hydrates a displaced row and skips the row that moved
            // into the prefix. `attempted` also keeps dropped hits from being
            // re-queried on every widening.
            let fresh: Vec<_> = page_hits
                .iter()
                .filter(|hit| attempted.insert(hit.id.clone()))
                .cloned()
                .collect();
            if !fresh.is_empty() {
                for result in self
                    .hydrate_lexical_hits(namespace, &fresh, &active, &hydration_options)
                    .await?
                {
                    hydrated_by_id.insert(result.id.clone(), result);
                }
            }
            // Read the page back in rank order so widening cannot reorder it.
            examined = 0;
            candidates.clear();
            unfiltered.clear();
            for hit in &page_hits {
                if candidates.len() >= target {
                    break;
                }
                examined += 1;
                if let Some(result) = hydrated_by_id.get(&hit.id) {
                    if matches_domains(result) {
                        candidates.push(result.clone());
                    }
                    unfiltered.push(result.clone());
                }
            }
            let exhausted_now = fetched < fetch;
            if candidates.len() >= target || exhausted_now || window >= MAX_LEXICAL_SCAN_ROWS {
                break exhausted_now;
            }
            window = window.saturating_mul(2).min(MAX_LEXICAL_SCAN_ROWS);
        };
        // Documented fallback: a requested domain that selects nothing on this
        // page returns the unfiltered page instead, and says the filter was
        // applied nowhere.
        let mut domain_filter_applied = !domains.is_empty() && !candidates.is_empty();
        if candidates.is_empty() && !domains.is_empty() {
            candidates = std::mem::take(&mut unfiltered);
            domain_filter_applied = false;
        }
        let mut results = candidates;
        // A short page with the index exhausted is the true end of the
        // results; a short page that hit the widening cap still hides rows
        // below the examined prefix. A request above the cap is truncated by
        // definition.
        let mut incomplete = (results.len() < limit && !last_exhausted) || cap_restricted;
        results.truncate(target);
        // Re-read pointers and payloads at the seam so a concurrent archive or
        // ACL revoke cannot survive into the response.
        let recheck_ns = namespace.to_string();
        let current = self
            .with_conn(move |conn| ActiveGenerations::read_checked(conn, &recheck_ns))
            .await?;
        let before_revalidation = results.len();
        let results = revalidate_lexical_results(
            self,
            RevalidateRequest {
                namespace,
                results,
                active: &current,
                principal,
                include_tasks,
                include_archived,
                include_code_ast,
                domains,
                check_domain: domain_filter_applied,
            },
        )
        .await?;
        incomplete |= results.len() < before_revalidation;
        Ok(crate::traits::LexicalSearchOutcome {
            results,
            domain_filter_applied,
            incomplete,
            next_offset: offset.saturating_add(examined),
        })
    }

    /// Flush buffered time-series metrics into the `MemoryMetric` node table.
    pub async fn flush_metrics(&self) -> Result<usize> {
        self.init("default").await?;
        let batch = self.metrics.take_unflushed(None);
        if batch.is_empty() {
            return Ok(0);
        }
        let mut total_written = 0usize;
        for (key, samples, max_seq) in batch {
            let (ns, kind, name) = key.clone();
            let kind_str = kind.as_str().to_string();
            let count = samples.len();
            // Merge the buffered samples into the in-memory aggregates before
            // the write takes ownership, so query_metrics sees one continuous
            // series across the flush boundary.
            let _merged = self.metrics.range(&key, 0, i64::MAX, &samples);
            // #453: a metrics flush inserts a new node per sample, so it must
            // pay for its rows at admission like any other growing write.
            let incoming = samples.iter().fold(0u64, |total, sample| {
                let labels =
                    serde_json::to_string(&sample.labels).unwrap_or_else(|_| "{}".to_string());
                total.saturating_add(estimate_field_row_bytes(&[
                    &sample.id, &ns, &kind_str, &name, &labels,
                ]))
            });
            self.write_with_deadline_within_cap(
                "flushing time-series metrics",
                Some(incoming),
                move |conn| {
                let safe_ns = escape_ladybug_string(&ns);
                let safe_kind = escape_ladybug_string(&kind_str);
                let safe_name = escape_ladybug_string(&name);
                for s in &samples {
                    let safe_id = escape_ladybug_string(&s.id);
                    let labels_json =
                        serde_json::to_string(&s.labels).unwrap_or_else(|_| "{}".to_string());
                    let safe_labels = escape_ladybug_string(&labels_json);
                    let q = format!(
                        "MERGE (m:MemoryMetric {{id: '{}'}}) SET m.namespace = '{}', m.kind = '{}', m.name = '{}', m.ts = {}, m.value = {}, m.labels = '{}'",
                        safe_id, safe_ns, safe_kind, safe_name, s.ts, s.value, safe_labels
                    );
                    conn.query(&q)?;
                }
                Ok(())
            },
            )
            .await?;
            self.metrics.mark_flushed(&key, max_seq);
            total_written += count;
        }
        self.dirty.mark();
        Ok(total_written)
    }

    /// Query persisted `MemoryMetric` samples from LadybugDB, merged with in-memory samples.
    pub async fn query_db_metrics(
        &self,
        namespace: &str,
        kind: crate::time_series::MetricKind,
        name: &str,
        since_ts: Option<i64>,
        until_ts: Option<i64>,
        limit: usize,
    ) -> Result<Vec<crate::time_series::Sample>> {
        self.init(namespace).await?;
        let ns_owned = namespace.to_string();
        let kind_str = kind.as_str().to_string();
        let name_owned = name.to_string();
        let db_samples = self
            .with_conn(move |conn| {
                let safe_ns = escape_ladybug_string(&ns_owned);
                let safe_kind = escape_ladybug_string(&kind_str);
                let safe_name = escape_ladybug_string(&name_owned);
                let q = format!(
                    "MATCH (m:MemoryMetric) WHERE m.namespace = '{}' AND m.kind = '{}' AND m.name = '{}' RETURN m.id, m.ts, m.value, m.labels",
                    safe_ns, safe_kind, safe_name
                );
                let rows = conn.query(&q)?;
                let mut out = Vec::new();
                for row in rows {
                    let row = row.row_result()?;
                    let id = format!("{}", row[0]);
                    let ts = format!("{}", row[1]).parse::<i64>().unwrap_or(0);
                    let value = format!("{}", row[2]).parse::<f64>().unwrap_or(0.0);
                    let labels_str = format!("{}", row[3]);
                    let labels: std::collections::BTreeMap<String, String> = if !labels_str.trim().is_empty() {
                        match serde_json::from_str(&labels_str) {
                            Ok(v) => v,
                            Err(e) => {
                                tracing::warn!("failed to parse task labels JSON '{}': {e}", labels_str);
                                std::collections::BTreeMap::new()
                            }
                        }
                    } else {
                        std::collections::BTreeMap::new()
                    };
                    out.push(crate::time_series::Sample {
                        id,
                        seq: 0,
                        ts,
                        value,
                        labels,
                    });
                }
                Ok(out)
            })
            .await?;

        let key = (namespace.to_string(), kind, name.to_string());
        let mut samples = self.metrics.range(
            &key,
            since_ts.unwrap_or(i64::MIN),
            until_ts.unwrap_or(i64::MAX),
            &db_samples,
        );
        if limit > 0 && samples.len() > limit {
            let start = samples.len() - limit;
            samples = samples.split_off(start);
        }
        Ok(samples)
    }

    /// Export a namespace's lexical documents and graph edges for WASM edge snapshot.
    pub async fn export_wasm_snapshot(
        &self,
        namespace: &str,
        include_retired: bool,
    ) -> Result<(
        Vec<crate::fts::LexicalDoc>,
        Vec<crate::graph_read::related::EdgeSpec>,
    )> {
        // `#8`: check BEFORE `init` -- a snapshot of the recovery namespace
        // is empty by definition and must not perform tenant schema work.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok((Vec::new(), Vec::new()));
        }
        self.init(namespace).await?;
        let ns_owned = namespace.to_string();
        let warn_ns = ns_owned.clone();
        let now_ts = chrono::Utc::now().timestamp();
        self.with_conn(move |conn| {
            let safe_ns = escape_ladybug_string(&ns_owned);
            let q = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' RETURN m.id, m.content, m.user_id, m.memory_type, m.location, m.metadata",
                safe_ns
            );
            let rows = conn.query(&q)?;
            let mut docs = Vec::new();
            for row in rows {
                let row = row.row_result()?;
                let id = format!("{}", row[0]);
                let content = format!("{}", row[1]);
                let user_id = format!("{}", row[2]);
                let memory_type = format!("{}", row[3]);
                let location = format!("{}", row[4]);
                let metadata_str = format!("{}", row[5]);
                let metadata: Value =
                    parse_metadata_or_warn(&metadata_str, "metadata");
                let payload = MemoryPayload {
                    content,
                    user_id,
                    memory_type,
                    agent_name: None,
                    location,
                    location_lines: String::new(),
                    metadata,
                };
                let doc = Self::lexical_doc(&ns_owned, &id, &payload);
                if !include_retired {
                    if let Some(vt) = doc.valid_to {
                        if vt <= now_ts {
                            continue;
                        }
                    }
                    if doc.archived {
                        continue;
                    }
                }
                docs.push(doc);
            }

            let mut edges = Vec::new();
            for (table, rel_name) in [
                ("RELATES_TO", "related_to"),
                ("CONTAINS", "contained_by"),
                ("GOVERNS", "governs"),
                ("EXTRACTED_FROM", "extracted_from"),
                ("DEPENDS_ON", "depends_on"),
            ] {
                let eq = format!(
                    "MATCH (a:Memory)-[r:{}]->(b:Memory) WHERE a.namespace = '{}' AND b.namespace = '{}' RETURN a.id, b.id, r.source, r.valid_from, r.valid_to",
                    table, safe_ns, safe_ns
                );
                match conn.query(&eq) {
                    Ok(erows) => {
                        for erow in erows {
                            let erow = erow.row_result()?;
                            let from = format!("{}", erow[0]);
                            let to = format!("{}", erow[1]);
                            let src_str = format!("{}", erow[2]);
                            let vf = format!("{}", erow[3]).parse::<i64>().ok().filter(|v| *v > 0);
                            let vt = format!("{}", erow[4]).parse::<i64>().ok().filter(|v| *v > 0);
                            if !include_retired {
                                if let Some(vt_val) = vt {
                                    if vt_val <= now_ts {
                                        continue;
                                    }
                                }
                            }
                            if !src_str.is_empty() && src_str != *warn_ns {
                                tracing::debug!(
                                    "edge in '{}' carries origin source '{}'",
                                    warn_ns,
                                    src_str
                                );
                            }
                            edges.push(crate::graph_read::related::EdgeSpec {
                                source: from,
                                relation: rel_name.to_string(),
                                target: to,
                                valid_from: vf.unwrap_or(0),
                                valid_to: vt.unwrap_or(0),
                            });
                        }
                    }
                    Err(e) => { tracing::warn!("export_wasm_snapshot edge query failed: {e}"); }
                }
            }

            Ok((docs, edges))
        })
        .await
    }
}
