use super::active_generation_of_source;
use super::active_generations_checked;
use super::active_generations_of;
use super::cypher_float_array;
use super::escape_ladybug_string;
use super::explain_engine_error;
use super::has_exact_edge_targets;
use super::is_active_id;
use super::is_archived;
use super::is_mesh_conflicting;
use super::is_registry_row;
use super::is_retired_at;
use super::is_store_busy;
use super::parse_metadata_or_warn;
use super::row_source_key;
use super::split_scoped_id;
use super::stop_checkpoints_after_pool_failure;
use super::ActiveGenerations;
#[cfg(test)]
use super::FormScanCounts;
use super::GraphMatchKind;
use super::GraphRead;
use super::LadybugStore;
use super::MemoryHit;
use super::MemoryPayload;
use super::RowResult;
use super::VectorStore;
#[cfg(test)]
use super::BRIDGE_ENRICHMENT_TEST_ACTIVE;
use super::QUARANTINE_NAMESPACE;
use anyhow::Result;
use lbug::Connection;
use serde_json::Value;
use std::collections::HashMap;
use std::collections::HashSet;

impl LadybugStore {
    /// How many `linked_files` census queries this store has run.
    ///
    /// The folded census reads the fan-out inside the candidate queries, so
    /// this only moves for the hits no edge query reached (the metadata
    /// fallback), and the fallback reads them all in one query. A test that
    /// seeds a large hit set asserts it does not grow.
    #[cfg(test)]
    pub fn census_reads(&self) -> u64 {
        self.census_reads.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Whether `ancestor` is a directory prefix of `path`: strict, at a `/`
/// boundary, so `src` matches `src/lib.rs` but `sr` and `src/lib` do not match
/// `src/lib.rs`.
fn is_ancestor_of(ancestor: &str, path: &str) -> bool {
    !ancestor.is_empty()
        && ancestor != path
        && path.starts_with(ancestor)
        && path[ancestor.len()..].starts_with('/')
}

/// Whether a symbol node's logical path (`path#kind:name@hash`) is the named
/// symbol in `path`.
fn is_symbol_of(logical_path: &str, path: &str, symbol: &str) -> bool {
    let Some(rest) = logical_path.strip_prefix(path) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix('#') else {
        return false;
    };
    let Some((_kind, name_at_hash)) = rest.split_once(':') else {
        return false;
    };
    let name = name_at_hash.split('@').next().unwrap_or(name_at_hash);
    name == symbol
}

/// The extractor the mention detector stamps on the `RELATES_TO` edges it
/// writes from a memory's text.
const MENTION_EXTRACTOR: &str = "mention-detector";

/// Whether a memory that governs a file inside the folder `folder_id` is
/// about that file rather than the whole folder. Then naming the folder in
/// its text (an automatic mention link) must not serve it on every file the
/// folder holds. Declared links are not judged here: the caller asks only
/// for mention edges.
pub(super) fn governs_a_file_inside(folder_id: &str, metadata: &Value) -> bool {
    let path = |id: &str| -> String {
        let logical = crate::parser::generation::logical_path_of(id);
        // `./a`, `a\b` and a trailing `/` are the same path to the store.
        crate::parser::ingest::normalize_node_path(logical.split('#').next().unwrap_or(""))
    };
    let folder = path(folder_id);
    if folder.is_empty() {
        return false;
    }
    let inside = format!("{folder}/");
    metadata
        .get("governs")
        .and_then(Value::as_array)
        .is_some_and(|governs| {
            governs
                .iter()
                .filter_map(Value::as_str)
                .any(|g| path(g).starts_with(&inside))
        })
}

/// Runs one edge query and turns its rows into hits. `kind_of` maps a returned
/// target id, the hit's metadata and the edge's extractor (the optional 11th
/// column, empty when the query returns none) to the match kind it
/// represents, or to `None` when that edge does not make the memory a match;
/// `edge_name` names the relation in the explanation (`governs` vs
/// `relates to`).
fn edge_hits_from_rows(
    conn: &Connection,
    query: &str,
    memory_types: &[String],
    kind_of: impl Fn(&str, &Value, &str) -> Option<GraphMatchKind>,
    edge_name: &str,
    census: &mut LinkedFilesCensus,
    active_by_ns: &mut std::collections::HashMap<String, ActiveGenerations>,
) -> Result<Vec<MemoryHit>> {
    let now = chrono::Utc::now().timestamp();
    let rows = conn.query(query)?;
    let mut hits = Vec::new();
    for row in rows {
        let row = row.row_result()?;
        let target_id = format!("{}", row[0]);
        let id = format!("{}", row[1]);
        let content = format!("{}", row[2]);
        let memory_type = format!("{}", row[3]);
        let metadata_str = format!("{}", row[4]);
        let metadata: Value = parse_metadata_or_warn(&metadata_str, "metadata");

        // The hit's own fan-out rides along with the hit: the query joins the
        // hit with every `GOVERNS`/`RELATES_TO` target it reaches, so the
        // `linked_files` count costs no census query at all. The columns
        // after the hit's own are the fan-out target's id, namespace,
        // location, type and metadata.
        let fan_id = format!("{}", row[5]);
        let fan_ns = format!("{}", row[6]);
        let fan_location = format!("{}", row[7]);
        let fan_type = format!("{}", row[8]);
        let fan_metadata = parse_metadata_or_warn(&format!("{}", row[9]), "metadata");
        if let Some(key) = census_target_key(
            CensusTarget {
                target: &fan_id,
                target_ns: &fan_ns,
                location: &fan_location,
                target_type: &fan_type,
                metadata: &fan_metadata,
                active_by_ns,
            },
            conn,
            now,
        )? {
            census.note(&id, key, fan_type == "directory");
        }
        // The join read this hit's fan-out in full, whether or not the hit
        // itself survives the filters below.

        if !memory_types.is_empty() && !memory_types.iter().any(|t| t == &memory_type) {
            continue;
        }
        // The domain registry row is bookkeeping, not guidance for any file.
        if is_archived(&metadata)
            || is_retired_at(&metadata, now)
            || is_mesh_conflicting(&metadata)
            || is_registry_row(&metadata)
        {
            continue;
        }
        let extractor = match row.get(10) {
            Some(lbug::Value::String(s)) => s.as_str(),
            _ => "",
        };
        let Some(match_kind) = kind_of(&target_id, &metadata, extractor) else {
            continue;
        };
        let access_count = metadata
            .get("access_count")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        hits.push(MemoryHit {
            id,
            memory_type,
            content,
            match_kind,
            access_count,
            explanation: format!("{} {}", edge_name, target_id),
            metadata,
            conceptual_bridges: Vec::new(),
            linked_files: 0,
        });
    }
    Ok(hits)
}

/// The graph-edge paths that reach a governing or related memory: direct
/// `GOVERNS` onto the candidate targets, 2-hop symbol governance
/// (`memory -GOVERNS-> symbol <-CONTAINS- file`), and `RELATES_TO` onto the
/// candidate targets in both directions (the relation is undirected).
///
/// Every query also joins the hit with its own fan-out
/// (`hit -[:GOVERNS|RELATES_TO]- target`), so the `linked_files` count comes
/// back with the hit instead of costing a census query per batch of hit ids.
/// The join is an inner join, and that is safe: a hit found here always has
/// at least one `GOVERNS`/`RELATES_TO` edge -- the very edge that found it.
fn graph_hits_from_edges(
    conn: &Connection,
    namespace: &str,
    candidates: &[(String, GraphMatchKind)],
    file_ids: &[String],
    memory_types: &[String],
    census: &mut LinkedFilesCensus,
    active_by_ns: &mut std::collections::HashMap<String, ActiveGenerations>,
) -> Result<Vec<MemoryHit>> {
    let safe_ns = escape_ladybug_string(namespace);
    let mut hits = Vec::new();

    if !candidates.is_empty() {
        let id_list = candidates
            .iter()
            .map(|(id, _)| format!("'{}'", escape_ladybug_string(id)))
            .collect::<Vec<_>>()
            .join(", ");
        let kind_by_id: std::collections::HashMap<&str, GraphMatchKind> = candidates
            .iter()
            .map(|(id, kind)| (id.as_str(), *kind))
            .collect();

        let governs_query = format!(
            "MATCH (m:Memory)-[:GOVERNS]->(t:Memory) WHERE t.id IN [{}] AND m.namespace = '{}' MATCH (m:Memory)-[:GOVERNS|RELATES_TO]-(fan:Memory) RETURN t.id, m.id, m.content, m.memory_type, m.metadata, fan.id, fan.namespace, fan.location, fan.memory_type, fan.metadata",
            id_list, safe_ns
        );
        hits.extend(edge_hits_from_rows(
            conn,
            &governs_query,
            memory_types,
            |target, _, _| {
                Some(
                    kind_by_id
                        .get(target)
                        .copied()
                        .unwrap_or(GraphMatchKind::MetadataFallback),
                )
            },
            "governs",
            census,
            active_by_ns,
        )?);

        // RELATES_TO is undirected, so both orientations are queried explicitly
        // (the stored edge is still a directed row).
        let relates_out_query = format!(
            "MATCH (m:Memory)-[r:RELATES_TO]->(t:Memory) WHERE t.id IN [{}] AND m.namespace = '{}' MATCH (m:Memory)-[:GOVERNS|RELATES_TO]-(fan:Memory) RETURN t.id, m.id, m.content, m.memory_type, m.metadata, fan.id, fan.namespace, fan.location, fan.memory_type, fan.metadata, r.extractor",
            id_list, safe_ns
        );
        // Only this orientation carries automatic mention links (the mention
        // detector writes `memory -RELATES_TO-> target`). A mention link to a
        // folder does not count when the memory governs a file inside it; a
        // declared link to the same folder is its own row and still counts.
        hits.extend(edge_hits_from_rows(
            conn,
            &relates_out_query,
            memory_types,
            |target, metadata, extractor| {
                let folder = kind_by_id.get(target) == Some(&GraphMatchKind::AncestorDirectory);
                if folder
                    && extractor == MENTION_EXTRACTOR
                    && governs_a_file_inside(target, metadata)
                {
                    None
                } else {
                    Some(GraphMatchKind::Related)
                }
            },
            "relates to",
            census,
            active_by_ns,
        )?);
        let relates_in_query = format!(
            "MATCH (m:Memory)<-[:RELATES_TO]-(t:Memory) WHERE t.id IN [{}] AND m.namespace = '{}' MATCH (m:Memory)-[:GOVERNS|RELATES_TO]-(fan:Memory) RETURN t.id, m.id, m.content, m.memory_type, m.metadata, fan.id, fan.namespace, fan.location, fan.memory_type, fan.metadata",
            id_list, safe_ns
        );
        hits.extend(edge_hits_from_rows(
            conn,
            &relates_in_query,
            memory_types,
            |_, _, _| Some(GraphMatchKind::Related),
            "relates to",
            census,
            active_by_ns,
        )?);
    }

    if !file_ids.is_empty() {
        let file_list = file_ids
            .iter()
            .map(|id| format!("'{}'", escape_ladybug_string(id)))
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            "MATCH (m:Memory)-[:GOVERNS]->(sym:Memory)<-[:CONTAINS]-(f:Memory) WHERE f.id IN [{}] AND m.namespace = '{}' MATCH (m:Memory)-[:GOVERNS|RELATES_TO]-(fan:Memory) RETURN sym.id, m.id, m.content, m.memory_type, m.metadata, fan.id, fan.namespace, fan.location, fan.memory_type, fan.metadata",
            file_list, safe_ns
        );
        hits.extend(edge_hits_from_rows(
            conn,
            &query,
            memory_types,
            |_, _, _| Some(GraphMatchKind::SymbolTwoHop),
            "governs",
            census,
            active_by_ns,
        )?);
    }

    Ok(hits)
}

#[derive(Default)]
struct FileFormTargets {
    files: Vec<String>,
    matches: Vec<(String, GraphMatchKind)>,
}

/// Discovers the target nodes a query can match: the exact file node, the
/// exact symbol nodes (when a symbol is named), and the ancestor directory
/// nodes (when `include_ancestors`). The lookups are location-scoped Cypher
/// queries rather than a whole-namespace scan, and each row is then narrowed
/// to the active generation set so a superseded tree never contributes.
fn discover_candidates(
    conn: &Connection,
    safe_ns: &str,
    paths: &[String],
    symbol: Option<&str>,
    include_ancestors: bool,
    active_gens: &std::collections::HashSet<u64>,
    #[cfg(test)] scans: &FormScanCounts,
) -> Result<Vec<FileFormTargets>> {
    let mut targets: Vec<_> = paths.iter().map(|_| FileFormTargets::default()).collect();

    // The file node and its symbol nodes share `location = path`: the file's
    // logical path is the path itself, a symbol's is `path#kind:name@hash`.
    let path_indices: HashMap<_, _> = paths.iter().map(String::as_str).zip(0..).collect();
    let query = if let [path] = paths {
        let safe_path = escape_ladybug_string(path);
        format!("MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.location = '{safe_path}' RETURN m.id")
    } else {
        let locations = paths
            .iter()
            .map(|path| format!("'{}'", escape_ladybug_string(path)))
            .collect::<Vec<_>>()
            .join(", ");
        format!("MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.location IN [{locations}] RETURN m.id, m.location")
    };
    #[cfg(test)]
    scans.check_exact(paths.iter().map(String::as_str))?;
    let rows = conn.query(&query)?;
    #[cfg(test)]
    scans
        .exact
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    for row in rows {
        let row = row.row_result()?;
        let id = format!("{}", row[0]);
        if !is_active_id(&id, active_gens) {
            continue;
        }
        let index = if paths.len() == 1 {
            0
        } else {
            let lbug::Value::String(location) = &row[1] else {
                continue;
            };
            let Some(&index) = path_indices.get(location.as_str()) else {
                continue;
            };
            index
        };
        let path = &paths[index];
        let form = &mut targets[index];
        let logical = crate::parser::ingest::logical_path_of(&id);
        if logical == path {
            form.files.push(id.clone());
            form.matches.push((id, GraphMatchKind::ExactFile));
        } else if let Some(sym) = symbol {
            if is_symbol_of(logical, path, sym) {
                form.matches.push((id, GraphMatchKind::ExactSymbol));
            }
        }
    }

    if include_ancestors {
        let dir_query = format!(
            "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.memory_type = 'directory' RETURN m.id, m.location",
            safe_ns
        );
        let rows = conn.query(&dir_query)?;
        #[cfg(test)]
        scans
            .directory
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        for row in rows {
            let row = row.row_result()?;
            let id = format!("{}", row[0]);
            if !is_active_id(&id, active_gens) {
                continue;
            }
            let location = format!("{}", row[1]);
            for (path, form) in paths.iter().zip(&mut targets) {
                if is_ancestor_of(&location, path) {
                    form.matches
                        .push((id.clone(), GraphMatchKind::AncestorDirectory));
                }
            }
        }
    }

    Ok(targets)
}

/// The `memory_type IN [...]` condition of a type-scoped query, or `None`
/// when there is no type filter (the trait contract: an empty list means
/// "every type").
fn memory_type_condition(memory_types: &[String]) -> Option<String> {
    if memory_types.is_empty() {
        return None;
    }
    let list = memory_types
        .iter()
        .map(|t| format!("'{}'", escape_ladybug_string(t)))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!("m.memory_type IN [{}]", list))
}

struct MetadataFallbackRow {
    id: String,
    content: String,
    memory_type: String,
    metadata: Value,
    declared_paths: Vec<String>,
    /// What the row cites without governing: `refs[].file`,
    /// `locations[].path` and its own `location`, as written.
    cited_paths: Vec<String>,
    access_count: i64,
}

/// The files a row cites: `refs[].file`, `locations[].path` and its
/// `location` column.
fn cited_paths_of(metadata: &Value, location: &str) -> Vec<String> {
    let mut cited: Vec<String> = ["refs", "locations"]
        .iter()
        .zip(["file", "path"])
        .filter_map(|(list, key)| Some((metadata.get(*list)?.as_array()?, key)))
        .flat_map(|(entries, key)| entries.iter().filter_map(move |e| e.get(key)?.as_str()))
        .map(str::to_string)
        .collect();
    if !location.is_empty() {
        cited.push(location.to_string());
    }
    cited
}

/// Read the rows the fallback stages match against once. Their retirement is
/// evaluated in each form's fallback stage, after that form's edge reads.
///
/// The query is scoped to the memory types asked for (rules/facts/procedures
/// by default), so the ingested AST bulk -- file/symbol/directory rows -- is
/// never scanned. A row is kept when it declares `governs` or, as a rule,
/// fact or procedure, cites a file (`GraphMatchKind::CitesFile`).
fn read_metadata_fallback_rows(
    conn: &Connection,
    safe_ns: &str,
    memory_types: &[String],
    active_gens: &std::collections::HashSet<u64>,
    published_gens: Option<&std::collections::HashSet<u64>>,
    #[cfg(test)] shared: bool,
    #[cfg(test)] scans: &FormScanCounts,
) -> Result<Vec<MetadataFallbackRow>> {
    // An empty `memory_types` means "no type filter" (the trait contract), so
    // the type condition is omitted entirely; a non-empty list is pushed into
    // the WHERE clause so only those rows are read.
    let where_clause = match memory_type_condition(memory_types) {
        Some(tc) => format!("m.namespace = '{}' AND {}", safe_ns, tc),
        None => format!("m.namespace = '{}'", safe_ns),
    };
    let query = format!(
        "MATCH (m:Memory) WHERE {} RETURN m.id, m.content, m.memory_type, m.metadata, m.location",
        where_clause
    );
    #[cfg(test)]
    if shared
        && scans
            .fail_shared_metadata
            .load(std::sync::atomic::Ordering::Relaxed)
    {
        anyhow::bail!("injected shared metadata query failure");
    }
    let rows = conn.query(&query)?;
    #[cfg(test)]
    scans
        .metadata
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut declarations = Vec::new();
    for row in rows {
        let row = row.row_result()?;
        let id = format!("{}", row[0]);
        // A superseded tree declares nothing to the reader, the same way the
        // edge path refuses a superseded node.
        if !is_active_id(&id, active_gens) {
            continue;
        }
        let metadata_str = format!("{}", row[3]);
        let metadata: Value = parse_metadata_or_warn(&metadata_str, "metadata");
        if is_archived(&metadata) || is_mesh_conflicting(&metadata) {
            continue;
        }
        // `ns::path` in this namespace names the same file as the bare path,
        // from any worktree, and so does `ns::G::path` when G is the caller's
        // own generation or is no longer published. A target pinned to another
        // worktree's published generation stays with that worktree, so its
        // rule never reaches this caller. When publication could not be read
        // (`None`), every pin outside the caller's generations is treated as
        // another worktree's. An exact-target row names other rows by id, so
        // its `governs` entries are never read as file paths, bare or
        // `ns::path`.
        let exact = has_exact_edge_targets(&metadata);
        let pinned_to_live = |declared: &str| {
            crate::parser::ingest::split_scoped_id(declared).is_some_and(|(_, generation, _)| {
                !active_gens.contains(&generation)
                    && published_gens.is_none_or(|published| published.contains(&generation))
            })
        };
        let declared_paths: Vec<String> = match metadata.get("governs") {
            Some(Value::Array(governs)) if !exact => governs
                .iter()
                .filter_map(Value::as_str)
                .map(|declared| match pinned_to_live(declared) {
                    true => declared,
                    false => crate::parser::ingest::own_namespace_path(safe_ns, declared)
                        .unwrap_or(declared),
                })
                .map(crate::parser::ingest::normalize_node_path)
                .collect(),
            _ => Vec::new(),
        };
        let memory_type = format!("{}", row[2]);
        // Only written memories cite a file: with no type filter the query
        // also returns the ingested bulk, and a file node "cites" its own
        // path. The namespace's registry row cites nothing.
        let cited_paths = if crate::graph_read::memories_for_file::DEFAULT_MEMORY_TYPES
            .contains(&memory_type.as_str())
            && !is_registry_row(&metadata)
        {
            let location = match &row[4] {
                lbug::Value::String(location) => location.as_str(),
                _ => "",
            };
            cited_paths_of(&metadata, location)
        } else {
            Vec::new()
        };
        // Keep only what a fallback stage can match, so the rest is not held
        // in memory.
        if declared_paths.is_empty() && cited_paths.is_empty() {
            continue;
        }
        let access_count = metadata
            .get("access_count")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        declarations.push(MetadataFallbackRow {
            id,
            content: format!("{}", row[1]),
            memory_type,
            metadata,
            declared_paths,
            cited_paths,
            access_count,
        });
    }
    Ok(declarations)
}

fn add_metadata_fallback_hits(
    declarations: &[MetadataFallbackRow],
    path: &str,
    include_ancestors: bool,
    now: i64,
    form: &mut FileFormHits,
) {
    // A row the edges already found is reported once, as linked, and carries
    // its own fan-out; reading it again here would cost a census query.
    let edge_ids: std::collections::HashSet<String> =
        form.hits.iter().map(|hit| hit.id.clone()).collect();
    for row in declarations {
        if edge_ids.contains(&row.id) || is_retired_at(&row.metadata, now) {
            continue;
        }
        let declared = row.declared_paths.iter().find(|declared| {
            *declared == path || (include_ancestors && is_ancestor_of(declared, path))
        });
        // A governs declaration wins over a citation of the file. Each has
        // its own match kind so a caller can tell a link from a citation.
        let (match_kind, explanation) = if let Some(declared) = declared {
            form.fallback_ids.insert(row.id.clone());
            (
                GraphMatchKind::MetadataFallback,
                format!("declares governs {declared}"),
            )
        } else if let Some(cited) = row
            .cited_paths
            .iter()
            .find(|cited| crate::graph_read::memories_for_file::cites_path(cited, path))
        {
            (GraphMatchKind::CitesFile, format!("cites {cited}"))
        } else {
            continue;
        };
        form.hits.push(MemoryHit {
            id: row.id.clone(),
            memory_type: row.memory_type.clone(),
            content: row.content.clone(),
            match_kind,
            access_count: row.access_count,
            explanation,
            metadata: row.metadata.clone(),
            conceptual_bridges: Vec::new(),
            linked_files: 0,
        });
    }
}

/// The most memory ids one `linked_files` census query of the oracle carries.
///
/// The census used to run one query per this many hit ids, so the total work
/// grew with the *pre-limit* hit count (fan-out feeds the ranking, so the
/// census cannot be measured after truncation). The census is folded into the
/// candidate queries now: every hit comes back with its own fan-out, and the
/// metadata fallback reads its fan-out in one query, so the counts cost no
/// census query per batch of hits. The batching survives only in the oracle,
/// which is the reference the fold is compared against.
///
/// 128 is a transport cap, not a semantic limit: it keeps every generated
/// query far below the engine's statement-length headroom. Hit counts above
/// it only add batches; they never change a per-hit count.
#[cfg(test)]
pub(super) const LINKED_FILES_ID_BATCH: usize = 128;

/// The key one census target contributes to a hit's `linked_files` count.
///
/// The key is `(owner namespace, source key, file path)`, so the same
/// relative path under two namespaces or two sources counts twice, while one
/// path reached through two edges counts once. A target is ignored when it is
/// archived, retired, mesh-conflicting, a registry row, or not reachable
/// under its namespace's active generation.
///
/// This is the ONE place a census target is judged. The folded census and the
/// batched oracle both call it with the same arguments, so the two cannot
/// drift apart and the fold stays exact.
pub(super) struct CensusTarget<'a> {
    pub(super) target: &'a str,
    pub(super) target_ns: &'a str,
    pub(super) location: &'a str,
    pub(super) target_type: &'a str,
    pub(super) metadata: &'a Value,
    pub(super) active_by_ns: &'a mut std::collections::HashMap<String, ActiveGenerations>,
}

pub(super) fn census_target_key(
    census_target: CensusTarget<'_>,
    conn: &Connection,
    now: i64,
) -> Result<Option<(String, String, String)>> {
    let CensusTarget {
        target,
        target_ns,
        location,
        target_type,
        metadata,
        active_by_ns,
    } = census_target;
    if is_archived(metadata)
        || is_retired_at(metadata, now)
        || is_mesh_conflicting(metadata)
        || is_registry_row(metadata)
    {
        return Ok(None);
    }
    let owner_ns = split_scoped_id(target)
        .map(|(ns, _, _)| ns)
        .or_else(|| {
            target
                .split_once(crate::parser::ingest::NAMESPACE_SEPARATOR)
                .map(|(ns, _)| ns.to_string())
        })
        .unwrap_or_else(|| target_ns.to_string());
    let active = match active_by_ns.entry(owner_ns.clone()) {
        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(ActiveGenerations::read_checked(conn, &owner_ns)?)
        }
    };
    if !active.reaches(target, &owner_ns, target_type, metadata) {
        return Ok(None);
    }
    let source_key = row_source_key(metadata).unwrap_or("").to_string();
    let raw_path = if location.is_empty() {
        crate::parser::ingest::logical_path_of(target)
    } else {
        location
    };
    let file_path = raw_path
        .split_once('#')
        .map(|(f, _)| f)
        .unwrap_or(raw_path)
        .to_string();
    Ok(Some((owner_ns, source_key, file_path)))
}

/// The distinct-file census of a hit set.
///
/// The counts are exact: every distinct `(owner namespace, source key, file
/// path)` a hit reaches counts once, and a directory target counts ten (the
/// widest fan-out bucket). Every hit's fan-out is read in full -- the edge
/// hits with their own join, the metadata-fallback hits with the fallback's
/// own query -- so a hit that reaches nothing counts zero rather than
/// counting something nobody read.
#[derive(Default)]
struct LinkedFilesCensus {
    files: std::collections::HashMap<String, std::collections::HashSet<(String, String, String)>>,
    directories:
        std::collections::HashMap<String, std::collections::HashSet<(String, String, String)>>,
}

impl LinkedFilesCensus {
    /// Notes one target of one hit.
    fn note(&mut self, hit_id: &str, key: (String, String, String), is_directory: bool) {
        if is_directory {
            self.directories
                .entry(hit_id.to_string())
                .or_default()
                .insert(key);
        } else {
            self.files
                .entry(hit_id.to_string())
                .or_default()
                .insert(key);
        }
    }

    /// The `linked_files` count of one hit.
    fn count(&self, hit_id: &str) -> usize {
        self.files.get(hit_id).map_or(0, |s| s.len())
            + 10 * self.directories.get(hit_id).map_or(0, |s| s.len())
    }
}

/// Reads the fan-out of `ids` and notes every surviving target in the
/// census. Returns how many queries it ran.
///
/// This is the batched oracle's read. The production path folds its own
/// reads; the differential test reaches this one directly, as the oracle the
/// folded census is compared against.
#[cfg(test)]
fn read_fan_out(
    conn: &Connection,
    ids: &[String],
    batch_size: usize,
    census: &mut LinkedFilesCensus,
    active_by_ns: &mut std::collections::HashMap<String, ActiveGenerations>,
) -> Result<usize> {
    if ids.is_empty() {
        return Ok(0);
    }
    let batch_size = batch_size.max(1);
    let now = chrono::Utc::now().timestamp();
    let mut queries = 0usize;
    for batch in ids.chunks(batch_size) {
        let id_list = batch
            .iter()
            .map(|id| format!("'{}'", escape_ladybug_string(id)))
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            "MATCH (m:Memory)-[:GOVERNS|RELATES_TO]-(t:Memory) WHERE m.id IN [{}] RETURN DISTINCT m.id, t.id, t.namespace, t.location, t.memory_type, t.metadata",
            id_list
        );
        queries += 1;
        let rows = conn.query(&query)?;
        for row in rows {
            let row = row.row_result()?;
            let id = format!("{}", row[0]);
            let target = format!("{}", row[1]);
            let target_ns = format!("{}", row[2]);
            let location = format!("{}", row[3]);
            let target_type = format!("{}", row[4]);
            let metadata = parse_metadata_or_warn(&format!("{}", row[5]), "metadata");
            let Some(key) = census_target_key(
                CensusTarget {
                    target: &target,
                    target_ns: &target_ns,
                    location: &location,
                    target_type: &target_type,
                    metadata: &metadata,
                    active_by_ns,
                },
                conn,
                now,
            )?
            else {
                continue;
            };
            census.note(&id, key, target_type == "directory");
        }
    }
    Ok(queries)
}

/// Sets each hit's `linked_files`: the distinct active files its `GOVERNS` and
/// `RELATES_TO` edges reach (a symbol counts as its file, a linked memory as
/// one, keyed by project/source and file path so equal relative paths across
/// namespaces do not collapse). A directory link reaches every file under it,
/// so it counts as ten, enough for the widest fan-out bucket. Inactive or
/// superseded targets are ignored.
///
/// This is the batched oracle: the production path folds the same count into
/// the candidate queries, and the two must agree exactly.
///
/// It is the oracle now, not the production path: it lives in the test build
/// only, and the differential test compares the folded census against it.
#[cfg(test)]
pub(super) fn set_linked_files(conn: &Connection, hits: &mut [MemoryHit]) -> Result<()> {
    set_linked_files_batched(conn, hits, LINKED_FILES_ID_BATCH)
}

/// `set_linked_files` with the batch width spelled out, so the boundary the
/// census crosses between batches can be tested at a small size as well as at
/// `LINKED_FILES_ID_BATCH`. The batching itself must not change any count.
#[cfg(test)]
pub(super) fn set_linked_files_batched(
    conn: &Connection,
    hits: &mut [MemoryHit],
    batch_size: usize,
) -> Result<()> {
    if hits.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = hits.iter().map(|h| h.id.clone()).collect();
    let mut census = LinkedFilesCensus::default();
    let mut active_by_ns: std::collections::HashMap<String, ActiveGenerations> =
        std::collections::HashMap::new();
    read_fan_out(conn, &ids, batch_size, &mut census, &mut active_by_ns)?;
    for hit in hits.iter_mut() {
        hit.linked_files = census.count(&hit.id);
    }
    Ok(())
}

/// Reads the fan-out of the metadata-fallback hits in ONE query.
///
/// The fallback hits are the rows whose `metadata.governs` names the path but
/// whose edge never materialised. Their fan-out used to be read in batches of
/// `LINKED_FILES_ID_BATCH` hit ids, so the total work grew with the number of
/// fallback hits. One namespace-and-type scoped query reads the fan-out of
/// every row of that shape at once: the reads are constant, and the counts
/// are the same ones the batched oracle produces, because the same
/// `census_target_key` judges every target.
///
/// The hits themselves come from the declaration scan, not from this query: a
/// fallback hit with no edge at all has no row here, and it must still be a
/// hit with a count of zero.
///
/// Returns how many queries it ran.
fn read_fallback_fan_out(
    conn: &Connection,
    safe_ns: &str,
    memory_types: &[String],
    fallback_ids: &std::collections::HashSet<String>,
    census: &mut LinkedFilesCensus,
    active_by_ns: &mut std::collections::HashMap<String, ActiveGenerations>,
) -> Result<usize> {
    if fallback_ids.is_empty() {
        return Ok(0);
    }
    let where_clause = match memory_type_condition(memory_types) {
        Some(tc) => format!("m.namespace = '{}' AND {}", safe_ns, tc),
        None => format!("m.namespace = '{}'", safe_ns),
    };
    let query = format!(
        "MATCH (m:Memory)-[:GOVERNS|RELATES_TO]-(fan:Memory) WHERE {} RETURN DISTINCT m.id, fan.id, fan.namespace, fan.location, fan.memory_type, fan.metadata",
        where_clause
    );
    let now = chrono::Utc::now().timestamp();
    let rows = conn.query(&query)?;
    for row in rows {
        let row = row.row_result()?;
        let id = format!("{}", row[0]);
        if !fallback_ids.contains(&id) {
            continue;
        }
        let target = format!("{}", row[1]);
        let target_ns = format!("{}", row[2]);
        let location = format!("{}", row[3]);
        let target_type = format!("{}", row[4]);
        let metadata = parse_metadata_or_warn(&format!("{}", row[5]), "metadata");
        let Some(key) = census_target_key(
            CensusTarget {
                target: &target,
                target_ns: &target_ns,
                location: &location,
                target_type: &target_type,
                metadata: &metadata,
                active_by_ns,
            },
            conn,
            now,
        )?
        else {
            continue;
        };
        census.note(&id, key, target_type == "directory");
    }
    // A fallback hit with no edge has no row above, and it counts zero: the
    // hit itself came from the declaration scan, so it is a hit either way.
    Ok(1)
}

/// Keep the best hit per memory id: a lower match-kind priority wins, so a
/// direct `GOVERNS` edge is never shadowed by a weaker metadata-fallback hit.
fn dedup_hits(hits: &mut Vec<MemoryHit>) {
    use std::collections::hash_map::Entry;
    let mut best: std::collections::HashMap<String, MemoryHit> = std::collections::HashMap::new();
    for hit in hits.drain(..) {
        match best.entry(hit.id.clone()) {
            Entry::Vacant(e) => {
                e.insert(hit);
            }
            Entry::Occupied(mut e) => {
                if hit.match_kind.priority() < e.get().match_kind.priority() {
                    e.insert(hit);
                }
            }
        }
    }
    hits.extend(best.into_values());
}

/// The result of a per-logical-file, multi-form memory retrieval.
///
/// `candidate_truncated` reports that at least one spelling's raw candidate
/// pool exceeded the per-form safety budget before the global merge, so the
/// answer may not include every candidate the spelling matched.
#[derive(Debug, Clone, Default)]
pub struct MultiFormMemoryRetrieval {
    pub hits: Vec<crate::graph_read::memories_for_file::MemoryHit>,
    pub candidate_truncated: bool,
}

#[cfg(test)]
static BRIDGE_ENRICHMENT_COUNTER_FOR_TESTS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
pub fn set_bridge_enrichment_test_active(active: bool) {
    BRIDGE_ENRICHMENT_TEST_ACTIVE.with(|flag| flag.set(active));
}

#[cfg(test)]
pub fn reset_bridge_enrichment_counter_for_tests() {
    BRIDGE_ENRICHMENT_COUNTER_FOR_TESTS.store(0, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(test)]
pub fn bridge_enrichment_counter_for_tests() -> usize {
    BRIDGE_ENRICHMENT_COUNTER_FOR_TESTS.load(std::sync::atomic::Ordering::SeqCst)
}

/// Safety budget on raw candidates collected from a single spelling before the
/// global merge ranks and caps them. Prevents one high-fan-out spelling from
/// monopolizing the candidate pool when many forms are queried.
const MAX_RAW_CANDIDATES_PER_FORM: usize = 1024;

#[derive(Default)]
struct FileFormHits {
    hits: Vec<MemoryHit>,
    census: LinkedFilesCensus,
    census_active: HashMap<String, ActiveGenerations>,
    fallback_ids: HashSet<String>,
}

type RawFileFormHits = (Vec<MemoryHit>, bool);

/// Bridge enrichment's per-pass read cache: node id to its 1-hop neighbors
/// as (id, memory_type).
type BridgeNeighborCache = HashMap<String, Vec<(String, String)>>;

fn rank_and_cap_file_form(mut form: FileFormHits, exclude_ids: &[String]) -> RawFileFormHits {
    // Drop exclusions before they can crowd out a live hit at either cap.
    if !exclude_ids.is_empty() {
        form.hits.retain(|hit| !exclude_ids.contains(&hit.id));
    }
    dedup_hits(&mut form.hits);
    for hit in &mut form.hits {
        hit.linked_files = form.census.count(&hit.id);
    }
    crate::graph_read::memories_for_file::rank_hits(&mut form.hits);
    let truncated = form.hits.len() > MAX_RAW_CANDIDATES_PER_FORM;
    form.hits.truncate(MAX_RAW_CANDIDATES_PER_FORM);
    (form.hits, truncated)
}

impl LadybugStore {
    /// Populate conceptual bridges on an already-ranked, capped hit set.
    ///
    /// Kept separate from candidate collection so a multi-form query enriches
    /// the merged, per-logical-file result exactly once rather than once per
    /// spelling.
    pub(super) async fn enrich_conceptual_bridges(
        &self,
        namespace: &str,
        hits: &mut [crate::graph_read::memories_for_file::MemoryHit],
    ) {
        #[cfg(test)]
        if !hits.is_empty() {
            if BRIDGE_ENRICHMENT_TEST_ACTIVE.with(|flag| flag.get()) {
                BRIDGE_ENRICHMENT_COUNTER_FOR_TESTS
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            crate::server::context_plan_benchmark_instrumentation::record_bridge_enrichment_pass();
        }

        // Populate conceptual_bridges: for each seed hit, find up to 2
        // 2-hop cross-domain bridges via 1-hop via nodes whose domain
        // is disjoint from the seed's domain. Target must be normative.
        //
        // Hits that govern the same file share their via node and its
        // targets, so one pass reads each neighborhood and each target row
        // once, not once per hit.
        let relations_vec: Vec<String> = [
            "GOVERNS",
            "CONTAINS",
            "RELATES_TO",
            "EXTRACTED_FROM",
            "DEPENDS_ON",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let is_normative =
            |memory_type: &str| matches!(memory_type, "rule" | "fact" | "decision" | "procedure");
        let mut neighbors: BridgeNeighborCache = HashMap::new();
        let mut payloads: HashMap<String, Option<MemoryPayload>> = HashMap::new();
        for hit in hits.iter_mut() {
            let mut bridges: Vec<crate::graph_read::memories_for_file::ConceptualBridge> =
                Vec::with_capacity(2);
            let mut seen_targets: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let Some(via_nodes) = self
                .bridge_neighbors(namespace, &hit.id, &relations_vec, &mut neighbors)
                .await
            else {
                hit.conceptual_bridges = bridges;
                continue;
            };
            let mut seed_tokens: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            seed_tokens.extend(crate::task::feature_tokens(&hit.metadata, ""));
            for (via_id, _) in via_nodes.iter().filter(|(id, _)| *id != hit.id) {
                if bridges.len() >= 2 {
                    break;
                }
                let Some(targets) = self
                    .bridge_neighbors(namespace, via_id, &relations_vec, &mut neighbors)
                    .await
                else {
                    continue;
                };
                for (target_id, target_type) in targets.iter() {
                    if bridges.len() >= 2 {
                        break;
                    }
                    if *target_id == hit.id || target_id == via_id {
                        continue;
                    }
                    if seen_targets.contains(target_id) {
                        continue;
                    }
                    // The traversal node carries the row's memory_type, so a
                    // code or file node is ruled out without reading its row.
                    if !is_normative(target_type) {
                        continue;
                    }
                    if !payloads.contains_key(target_id) {
                        // A failed read is retried by the next hit, as before.
                        let Ok(row) = self.get(namespace, target_id).await else {
                            continue;
                        };
                        payloads.insert(target_id.clone(), row.map(|(_, payload)| payload));
                    }
                    let Some(target_payload) = payloads.get(target_id).and_then(Option::as_ref)
                    else {
                        continue;
                    };
                    if !is_normative(&target_payload.memory_type) {
                        continue;
                    }
                    // Cross-domain token sets for the jaccard < 0.35 filter.
                    let target_domain = crate::domain::domain_keys(&target_payload.metadata);
                    let mut target_tokens: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    for d in &target_domain {
                        target_tokens.insert(d.clone());
                    }
                    target_tokens.extend(crate::task::feature_tokens(
                        &target_payload.metadata,
                        &target_payload.location,
                    ));
                    if !target_tokens.is_empty() {
                        let sim = crate::task::jaccard_similarity(&seed_tokens, &target_tokens);
                        if sim >= 0.35 {
                            continue;
                        }
                    }
                    seen_targets.insert(target_id.clone());
                    let target_summary = if target_payload.content.chars().count() > 160 {
                        target_payload.content.chars().take(160).collect::<String>()
                    } else {
                        target_payload.content.clone()
                    };
                    bridges.push(crate::graph_read::memories_for_file::ConceptualBridge {
                        source_id: hit.id.clone(),
                        via_id: via_id.clone(),
                        target_id: target_id.clone(),
                        target_domain: target_domain.first().cloned().unwrap_or_default(),
                        target_type: target_payload.memory_type.clone(),
                        target_summary,
                        path: format!("{} -> {} -> {}", hit.id, via_id, target_id),
                    });
                }
            }
            hit.conceptual_bridges = bridges;
        }
    }

    /// The 1-hop neighbors (id, memory_type) of `id` that bridge enrichment
    /// walks, read once per enrichment pass. `None` when the read failed; a
    /// failed read is not cached, so the next hit retries it.
    async fn bridge_neighbors(
        &self,
        namespace: &str,
        id: &str,
        relations: &[String],
        cache: &mut BridgeNeighborCache,
    ) -> Option<Vec<(String, String)>> {
        if let Some(cached) = cache.get(id) {
            return Some(cached.clone());
        }
        let nodes = self
            .related(crate::traits::RelatedRequest {
                namespace,
                seed: id,
                relations,
                direction: crate::graph_read::related::Direction::Both,
                max_hops: 1,
                memory_types: &[],
                limit: 50,
                cursor: None,
                cross_namespace: &crate::graph_read::traversal::CrossNamespacePolicy::default(),
            })
            .await
            .ok()?
            .nodes
            .into_iter()
            .map(|n| (n.id, n.memory_type))
            .collect::<Vec<_>>();
        cache.insert(id.to_string(), nodes.clone());
        Some(nodes)
    }

    /// Collect raw candidate hits for one normalized spelling, without applying
    /// the caller's `limit` and without conceptual-bridge enrichment. Both are
    /// deferred to the global merge in `memories_for_file_forms`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn raw_memories_for_single_form(
        &self,
        namespace: &str,
        source: Option<&str>,
        normalized_path: &str,
        symbol: Option<&str>,
        include_ancestors: bool,
        memory_types: &[String],
        exclude_ids: &[String],
    ) -> Result<RawFileFormHits> {
        self.raw_memories_for_forms(
            namespace,
            source,
            vec![normalized_path.to_string()],
            symbol,
            include_ancestors,
            memory_types,
            exclude_ids,
        )
        .await?
        .pop()
        .expect("one result for the single form")
    }

    /// Share discovery and metadata scans, retaining one edge/census result
    /// and candidate budget per form. An outer error means the shared work
    /// failed and individual queries can be retried on fresh connections.
    #[allow(clippy::too_many_arguments)]
    async fn raw_memories_for_forms(
        &self,
        namespace: &str,
        source: Option<&str>,
        paths: Vec<String>,
        symbol: Option<&str>,
        include_ancestors: bool,
        memory_types: &[String],
        exclude_ids: &[String],
    ) -> Result<Vec<Result<RawFileFormHits>>> {
        // `#8`: no quarantine row is ever a file-form candidate. Return one
        // empty hit set per requested form so the caller's per-form zip keeps
        // its shape.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(paths.into_iter().map(|_| Ok((Vec::new(), false))).collect());
        }
        let ns = namespace.to_string();
        let sym_c = symbol.map(|s| s.to_string());
        let types = memory_types.to_vec();
        let source = source.map(|s| s.to_string());
        let census_reads = self.census_reads.clone();
        let checkpoints = self.checkpoints.clone();
        #[cfg(test)]
        let scans = self.form_scans.clone();

        let form_hits = self
            .with_conn(move |conn| {
                let safe_ns = escape_ladybug_string(&ns);
                let explain_form_error = |error| {
                    stop_checkpoints_after_pool_failure(conn, &checkpoints, &error, false);
                    explain_engine_error(error)
                };

                // A source key pins the query to that source's active
                // generation; `None` keeps every published generation (the
                // same set `list` reads).
                let active_gens: std::collections::HashSet<u64> = match &source {
                    Some(s) => {
                        let g = active_generation_of_source(conn, &ns, s);
                        if g > 0 {
                            [g].into_iter().collect()
                        } else {
                            std::collections::HashSet::new()
                        }
                    }
                    None => active_generations_of(conn, &ns),
                };
                // Read in the same store turn as `active_gens`. A failed read
                // is `None`: the fallback then keeps other worktrees' pins out.
                let published_gens = match &source {
                    Some(_) => match active_generations_checked(conn, &ns) {
                        Ok(gens) => Some(gens),
                        Err(error) => {
                            tracing::warn!(
                                "memories_for_file could not read published generations: {error}"
                            );
                            None
                        }
                    },
                    None => Some(active_gens.clone()),
                };

                let targets = discover_candidates(
                    conn,
                    &safe_ns,
                    &paths,
                    sym_c.as_deref(),
                    include_ancestors,
                    &active_gens,
                    #[cfg(test)]
                    &scans,
                )?;

                // Complete each form's time-sensitive reads in their original
                // order. Cache the declarations at the first fallback stage.
                #[cfg(test)]
                let shared = paths.len() > 1;
                let mut declarations = None;
                let mut form_hits = Vec::with_capacity(paths.len());
                for (path, targets) in paths.iter().zip(targets) {
                    let mut form = FileFormHits::default();
                    form.hits = match graph_hits_from_edges(
                        conn,
                        &ns,
                        &targets.matches,
                        &targets.files,
                        &types,
                        &mut form.census,
                        &mut form.census_active,
                    ) {
                        Ok(hits) => hits,
                        Err(error) => {
                            form_hits.push(Err(explain_form_error(error)));
                            continue;
                        }
                    };
                    #[cfg(not(test))]
                    let now = chrono::Utc::now().timestamp();
                    #[cfg(test)]
                    let now = {
                        scans.finish_edges(path);
                        scans.metadata_now()
                    };
                    let rows = match &mut declarations {
                        Some(rows) => rows,
                        slot @ None => slot.insert(read_metadata_fallback_rows(
                            conn,
                            &safe_ns,
                            &types,
                            &active_gens,
                            published_gens.as_ref(),
                            #[cfg(test)]
                            shared,
                            #[cfg(test)]
                            &scans,
                        )?),
                    };
                    add_metadata_fallback_hits(rows, path, include_ancestors, now, &mut form);

                    // Edge hits carry their own fan-out. Read the metadata
                    // hits' fan-out before starting the next form's edges.
                    let result = read_fallback_fan_out(
                        conn,
                        &safe_ns,
                        &types,
                        &form.fallback_ids,
                        &mut form.census,
                        &mut form.census_active,
                    )
                    .map(|reads| {
                        census_reads.fetch_add(reads as u64, std::sync::atomic::Ordering::Relaxed);
                        form
                    })
                    .map_err(explain_form_error);
                    form_hits.push(result);
                }
                Ok(form_hits)
            })
            .await?;

        Ok(form_hits
            .into_iter()
            .map(|result| result.map(|form| rank_and_cap_file_form(form, exclude_ids)))
            .collect())
    }

    /// The distance from `vector` to the stored embedding of each listed
    /// memory, measured by the engine's `array_distance` as `search` measures
    /// it (before search's boosts): lower is closer. Only the listed ids are
    /// read, so the cost is bounded by the list, not the namespace. A memory
    /// without a usable embedding is absent from the answer.
    pub async fn embedding_distances(
        &self,
        namespace: &str,
        ids: &[String],
        vector: &[f32],
    ) -> Result<HashMap<String, f32>> {
        self.embedding_measures(namespace, ids, vector, "array_distance", |d| {
            (d.is_finite() && d >= 0.0).then_some(d as f32)
        })
        .await
    }

    /// The cosine distance (1 - cosine similarity) from `vector` to the
    /// stored embedding of each listed memory: lower is closer, and unlike
    /// [`Self::embedding_distances`] it does not depend on the vectors being
    /// normalized. Same bounds and identity check.
    pub async fn embedding_cosine_distances(
        &self,
        namespace: &str,
        ids: &[String],
        vector: &[f32],
    ) -> Result<HashMap<String, f32>> {
        self.embedding_measures(namespace, ids, vector, "array_cosine_similarity", |s| {
            s.is_finite().then(|| (1.0 - s).clamp(0.0, 2.0) as f32)
        })
        .await
    }

    /// One engine array function from `vector` to each listed memory's
    /// embedding, turned into a distance by `to_distance` (`None` drops it).
    async fn embedding_measures(
        &self,
        namespace: &str,
        ids: &[String],
        vector: &[f32],
        function: &'static str,
        to_distance: fn(f64) -> Option<f32>,
    ) -> Result<HashMap<String, f32>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        // A distance to a vector embedded under another model means nothing,
        // so this read refuses the same way vector search does.
        self.check_data_bearing_identity()?;
        let query = format!(
            "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id IN [{}] RETURN m.id, {function}(m.embedding, {})",
            escape_ladybug_string(namespace),
            ids.iter()
                .map(|id| format!("'{}'", escape_ladybug_string(id)))
                .collect::<Vec<_>>()
                .join(", "),
            cypher_float_array(vector)
        );
        self.with_conn(move |conn| {
            let mut distances: HashMap<String, f32> = HashMap::new();
            for row in conn.query(&query)? {
                let row = row.row_result()?;
                let raw = match &row[1] {
                    lbug::Value::Float(f) => *f as f64,
                    lbug::Value::Double(d) => *d,
                    _ => continue,
                };
                let Some(distance) = to_distance(raw) else {
                    continue;
                };
                let id = format!("{}", row[0]);
                let best = distances.entry(id).or_insert(distance);
                *best = best.min(distance);
            }
            Ok(distances)
        })
        .await
    }

    /// Retrieve memories for every distinct logical form of one file as a
    /// single logical query: collect raw candidates per form, merge/rank/dedup
    /// globally, cap to the caller's limit, then enrich bridges exactly once.
    #[allow(clippy::too_many_arguments)]
    pub async fn memories_for_file_forms(
        &self,
        namespace: &str,
        source: Option<&str>,
        forms: &[String],
        symbol: Option<&str>,
        include_ancestors: bool,
        memory_types: &[String],
        exclude_ids: &[String],
        limit: usize,
    ) -> Result<MultiFormMemoryRetrieval> {
        let mut retrieval = self
            .memories_for_file_forms_without_bridges(
                namespace,
                source,
                forms,
                symbol,
                include_ancestors,
                memory_types,
                exclude_ids,
                limit,
            )
            .await?;
        // One enrichment pass over the final per-logical-file hit set.
        self.enrich_conceptual_bridges(namespace, &mut retrieval.hits)
            .await;
        Ok(retrieval)
    }

    /// `memories_for_file_forms` without conceptual bridges, for callers that
    /// never read them. Bridge enrichment is most of a lookup's time.
    #[allow(clippy::too_many_arguments)]
    pub async fn memories_for_file_forms_without_bridges(
        &self,
        namespace: &str,
        source: Option<&str>,
        forms: &[String],
        symbol: Option<&str>,
        include_ancestors: bool,
        memory_types: &[String],
        exclude_ids: &[String],
        limit: usize,
    ) -> Result<MultiFormMemoryRetrieval> {
        // `_quarantine` rows are isolated for recovery; ordinary file reads
        // must not surface them to a caller who merely names that namespace.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(MultiFormMemoryRetrieval::default());
        }
        let mut hits: Vec<crate::graph_read::memories_for_file::MemoryHit> = Vec::new();
        let mut candidate_truncated = false;
        let mut any_success = false;
        let mut first_error: Option<anyhow::Error> = None;
        let mut seen_paths = HashSet::new();
        let (originals, paths): (Vec<_>, Vec<_>) = forms
            .iter()
            .filter_map(|form| {
                let path = crate::parser::ingest::normalize_node_path(form);
                if !seen_paths.insert(path.clone()) {
                    return None;
                }
                // The context-plan benchmark counts distinct logical forms.
                // Physical scans and retries are counted at their query sites.
                #[cfg(test)]
                crate::server::context_plan_benchmark_instrumentation::record_store_memory_multiform_op(
                );
                Some((form, path))
            })
            .unzip();

        let mut batched = if paths.len() > 1 {
            match self
                .raw_memories_for_forms(
                    namespace,
                    source,
                    paths.clone(),
                    symbol,
                    include_ancestors,
                    memory_types,
                    exclude_ids,
                )
                .await
            {
                Ok(results) => Some(results.into_iter()),
                // A busy turn is not a query failure. Replaying each form
                // would queue one more turn per form behind the same holder
                // and make the contention worse, so report busy instead.
                Err(error) if is_store_busy(&error) => return Err(error),
                Err(error) => {
                    tracing::warn!("shared memories_for_file query failed, retrying forms individually: {error}");
                    None
                }
            }
        } else {
            None
        };

        for (form, path) in originals.into_iter().zip(paths) {
            let result = match &mut batched {
                Some(results) => results.next().expect("one result per form"),
                None => {
                    self.raw_memories_for_single_form(
                        namespace,
                        source,
                        &path,
                        symbol,
                        include_ancestors,
                        memory_types,
                        exclude_ids,
                    )
                    .await
                }
            };
            match result {
                Ok((batch, truncated)) => {
                    any_success = true;
                    candidate_truncated |= truncated;
                    hits.extend(batch);
                }
                Err(e) => {
                    tracing::warn!("memories_for_file lookup of {form:?} failed: {e}");
                    first_error.get_or_insert(e);
                }
            }
        }

        if !any_success {
            if let Some(e) = first_error {
                return Err(e);
            }
        }

        // Global merge: rank the whole candidate pool, dedup by id keeping the
        // best-ranked occurrence, then cap to the caller's limit.
        crate::graph_read::memories_for_file::rank_hits(&mut hits);
        let mut seen = std::collections::HashSet::new();
        hits.retain(|h| seen.insert(h.id.clone()));
        let effective_limit = limit.min(crate::graph_read::memories_for_file::MAX_LIMIT);
        hits.truncate(effective_limit);

        Ok(MultiFormMemoryRetrieval {
            hits,
            candidate_truncated,
        })
    }
}
