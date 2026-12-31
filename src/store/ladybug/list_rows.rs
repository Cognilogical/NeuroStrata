//! Listing a namespace's rows in one scan: the body of `list_rows_where`
//! and the several-namespace read, each with its generation filter, dedup
//! and shadow check.

use super::bare_id_of;
use super::checked_generations_by_source_of;
use super::escape_ladybug_string;
use super::is_active_scoped_row;
use super::parse_metadata_or_warn;
use super::split_scoped_id;
use super::Connection;
use super::HashMap;
use super::HashSet;
use super::LadybugStore;
use super::MemoryPayload;
use super::Result;
use super::RowResult;
use super::SearchResult;
use super::Value;
use super::QUARANTINE_NAMESPACE;

impl LadybugStore {
    /// The body of `list_rows`: the rows of `namespace` that match every one
    /// of `conditions` (Cypher predicates over `m`, values already escaped),
    /// through the same generation and dedup rules as `list`. One scan with a
    /// filter returns rows in the same relative order as the unfiltered scan.
    pub(super) async fn list_rows_where(
        &self,
        namespace: &str,
        conditions: Vec<String>,
    ) -> Result<Vec<SearchResult>> {
        let namespace = namespace.to_string();
        // `_quarantine` is reachable only through the explicit recovery path.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        self.with_conn(move |conn| list_rows_on(conn, &namespace, conditions))
            .await
    }
}

/// The body of [`LadybugStore::list_rows_where`] on a connection the caller
/// already holds. The caller keeps `_quarantine` out.
pub(super) fn list_rows_on(
    conn: &Connection,
    namespace: &str,
    conditions: Vec<String>,
) -> Result<Vec<SearchResult>> {
    let scope = ListScope {
        namespace: namespace.to_string(),
        memory_types: Vec::new(),
    };
    Ok(list_rows_in(conn, &[scope], conditions)?
        .pop()
        .unwrap_or_default())
}

/// One namespace of a [`list_rows_in`] read, limited to `memory_types`
/// (every type when empty).
pub(super) struct ListScope {
    pub(super) namespace: String,
    pub(super) memory_types: Vec<String>,
}

/// Several namespaces' rows in one scan: element `i` holds the rows of
/// `scopes[i]` that `list_rows_on` would return. A scan costs about the same
/// however few rows match, so one scan for all of them is cheaper than one
/// per namespace. Each namespace's rows keep the scan's relative order and go
/// through that namespace's own generation filter, dedup and shadow check.
///
/// A scope limited to types is deduped and shadow-checked per type, exactly
/// as one `list_rows_on` call per type would be, so its rows of each type are
/// what `list(namespace, None, Some(memory_type))` returns. The shadow check
/// reads the namespace's generation-scoped ids, as `list_rows_on` does, only
/// when generation-scoped rows were listed. The caller keeps `_quarantine`
/// out.
pub(super) fn list_rows_in(
    conn: &Connection,
    scopes: &[ListScope],
    conditions: Vec<String>,
) -> Result<Vec<Vec<SearchResult>>> {
    struct Listing {
        by_source: HashMap<String, i64>,
        active_set: HashSet<i64>,
        max_code_gen: Option<i64>,
        by_type: bool,
        // Keyed by bare id, or by type and bare id for a typed scope.
        best_by_bare: HashMap<(String, String), (u64, usize)>,
        results: Vec<SearchResult>,
    }
    if scopes.is_empty() {
        return Ok(Vec::new());
    }

    // The active generations for each namespace, resolved per source so a
    // row is validated against the source that owns it (not just any
    // active generation in the namespace). Read once per listing.
    let mut listings = Vec::with_capacity(scopes.len());
    for scope in scopes {
        let (by_source, active_set, max_code_gen) =
            checked_generations_by_source_of(conn, &scope.namespace)?;
        listings.push(Listing {
            by_source,
            active_set,
            max_code_gen,
            by_type: !scope.memory_types.is_empty(),
            best_by_bare: HashMap::new(),
            results: Vec::new(),
        });
    }

    let conditioned = !conditions.is_empty();
    let scope_clauses: Vec<String> = scopes
        .iter()
        .map(|scope| {
            let mut clause = format!(
                "m.namespace = '{}'",
                escape_ladybug_string(&scope.namespace)
            );
            if !scope.memory_types.is_empty() {
                let types = scope
                    .memory_types
                    .iter()
                    .map(|t| format!("'{}'", escape_ladybug_string(t)))
                    .collect::<Vec<_>>()
                    .join(", ");
                clause.push_str(&format!(" AND m.memory_type IN [{types}]"));
            }
            clause
        })
        .collect();
    let scope_clause = if scope_clauses.len() == 1 {
        scope_clauses[0].clone()
    } else {
        format!("(({}))", scope_clauses.join(") OR ("))
    };
    let mut where_parts = vec![scope_clause];
    where_parts.extend(conditions);
    let where_clause = where_parts.join(" AND ");

    let query = format!("MATCH (m:Memory) WHERE {} RETURN m.id, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata, m.namespace", where_clause);

    let result = conn.query(&query)?;

    for row in result {
        let row = row.row_result()?;
        let text = |index: usize| format!("{}", row[index]);
        let row_namespace = text(8);
        let Some(i) = scopes.iter().position(|s| s.namespace == row_namespace) else {
            continue;
        };
        let namespace = &scopes[i].namespace;
        let listing = &mut listings[i];
        let (id, memory_type) = (text(0), text(3));
        let metadata_val: Value = parse_metadata_or_warn(&text(7), "metadata");

        // Wave 2.1 row filter: same generation-scoped reachability the
        // search path applies, so diagnostics never see superseded rows.
        if is_active_scoped_row(
            &id,
            namespace,
            &memory_type,
            &metadata_val,
            &listing.by_source,
            &listing.active_set,
            listing.max_code_gen,
        )
        .is_none()
        {
            continue;
        }

        let dedup_type = if listing.by_type {
            memory_type.clone()
        } else {
            String::new()
        };
        let sr = SearchResult {
            id: id.clone(),
            score: 0.0,
            payload: MemoryPayload {
                content: text(1),
                user_id: text(2),
                memory_type,
                agent_name: Some(text(4)),
                location: text(5),
                location_lines: text(6),
                metadata: metadata_val,
            },
            evidence: None,
        };

        // Dedup by bare_id across generations: keep the highest
        // generation for each logical id. Unscoped rows (bare_id_of
        // returns None) are never deduped.
        if let Some(bare) = bare_id_of(&id) {
            let gen = split_scoped_id(&id).map(|(_, g, _)| g).unwrap_or(0);
            let key = (dedup_type, bare);
            match listing.best_by_bare.get(&key) {
                Some(&(existing_gen, idx)) if gen > existing_gen => {
                    listing.results[idx] = sr.clone();
                    listing.best_by_bare.insert(key, (gen, idx));
                }
                // The kept entry has a higher or equal generation.
                Some(_) => continue,
                None => {
                    let idx = listing.results.len();
                    listing.best_by_bare.insert(key, (gen, idx));
                    listing.results.push(sr);
                }
            }
        } else {
            listing.results.push(sr);
        }
    }

    let mut out = Vec::with_capacity(listings.len());
    for (scope, listing) in scopes.iter().zip(listings) {
        let mut results = listing.results;
        // The filter ran before the dedup above, so a row can survive it while
        // a newer active twin, the row the unfiltered list keeps, did not.
        // Drop those rows: a filtered list never holds a row a strictly newer
        // active twin shadows. Equal-generation twins resolve per dedup key
        // (first scanned wins), so twins of different types are each kept by
        // their own type's listing. A typed scope is checked type by type.
        if (conditioned || listing.by_type) && !listing.best_by_bare.is_empty() {
            let mut per_type: HashMap<String, HashMap<String, (u64, usize)>> = HashMap::new();
            for ((memory_type, bare), kept) in listing.best_by_bare {
                per_type.entry(memory_type).or_default().insert(bare, kept);
            }
            let mut drop: HashSet<usize> = HashSet::new();
            for kept in per_type.values() {
                let shadowed = bare_ids_with_a_newer_active_twin(
                    conn,
                    &scope.namespace,
                    kept,
                    &listing.by_source,
                    &listing.active_set,
                    listing.max_code_gen,
                )?;
                drop.extend(
                    shadowed
                        .iter()
                        .filter_map(|bare| kept.get(bare).map(|&(_, idx)| idx)),
                );
            }
            if !drop.is_empty() {
                results = results
                    .into_iter()
                    .enumerate()
                    .filter(|(idx, _)| !drop.contains(idx))
                    .map(|(_, row)| row)
                    .collect();
            }
        }
        out.push(results);
    }
    Ok(out)
}

/// The bare ids in `kept` (bare id -> (generation, index), as a filtered
/// `list_rows_where` scan kept them) that a newer reachable generation of the
/// namespace also holds. The unfiltered list keeps that newer row instead, so
/// the filtered list must not return the older one.
///
/// With generation pointers a reachable row's generation is one of the active
/// ones, so the twins are keyed lookups of `kept x newer active generations`,
/// not a second scan. Without pointers every scoped row is reachable, so the
/// scoped ids are read (ids only).
fn bare_ids_with_a_newer_active_twin(
    conn: &Connection,
    namespace: &str,
    kept: &HashMap<String, (u64, usize)>,
    by_source: &HashMap<String, i64>,
    active_set: &HashSet<i64>,
    max_code_gen: Option<i64>,
) -> Result<HashSet<String>> {
    let safe_ns = escape_ladybug_string(namespace);
    let mut shadowed = HashSet::new();
    if by_source.is_empty() && active_set.is_empty() {
        let prefix = escape_ladybug_string(&crate::parser::ingest::qualified_id(namespace, ""));
        let query = format!(
            "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id STARTS WITH '{prefix}' RETURN m.id"
        );
        for row in conn.query(&query)? {
            let row = row.row_result()?;
            let id = format!("{}", row[0]);
            if let Some((ns, generation, bare)) = split_scoped_id(&id) {
                if ns == namespace && kept.get(&bare).is_some_and(|&(g, _)| generation > g) {
                    shadowed.insert(bare);
                }
            }
        }
        return Ok(shadowed);
    }
    let candidates: Vec<String> = kept
        .iter()
        .flat_map(|(bare, &(generation, _))| {
            active_set
                .iter()
                .filter(move |&&g| g > 0 && g as u64 > generation)
                .map(move |&g| {
                    crate::parser::ingest::generation_scoped_id(namespace, g as u64, bare)
                })
        })
        .collect();
    for chunk in candidates.chunks(500) {
        let ids = chunk
            .iter()
            .map(|id| format!("'{}'", escape_ladybug_string(id)))
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id IN [{ids}] RETURN m.id, m.memory_type, m.metadata"
        );
        for row in conn.query(&query)? {
            let row = row.row_result()?;
            let id = format!("{}", row[0]);
            let memory_type = format!("{}", row[1]);
            let metadata: Value = parse_metadata_or_warn(&format!("{}", row[2]), "metadata");
            if is_active_scoped_row(
                &id,
                namespace,
                &memory_type,
                &metadata,
                by_source,
                active_set,
                max_code_gen,
            )
            .is_some()
            {
                if let Some(bare) = bare_id_of(&id) {
                    shadowed.insert(bare);
                }
            }
        }
    }
    Ok(shadowed)
}
