use crate::store::ladybug::bare_id_of;
use crate::store::ladybug::escape_ladybug_string;
use crate::store::ladybug::exact_prefixed_bare_row;
use crate::store::ladybug::generation_is_closed;
use crate::store::ladybug::legacy_alias_exists;
use crate::store::ladybug::logical_path_in_namespace;
use crate::store::ladybug::parse_metadata_or_warn;
use crate::store::ladybug::split_scoped_id;
use crate::store::ladybug::HashMap;
use crate::store::ladybug::MemoryPayload;
use crate::store::ladybug::RowResult;
use crate::store::ladybug::SearchResult;
use anyhow::Result;
use lbug::Connection;

/// Whether a vector is unit length within float tolerance. The optional
/// exact dot-product prefilter is only meaningful for unit vectors.
pub(in crate::store::ladybug) fn is_unit_vector(v: &[f32]) -> bool {
    is_unit_norm(v.iter().map(|x| x * x).sum::<f32>().sqrt())
}

/// Whether a vector length is 1 within the store's tolerance (1e-3).
pub(in crate::store::ladybug) fn is_unit_norm(norm: f32) -> bool {
    (norm - 1.0).abs() <= 1e-3
}

/// The payload of a row returned as `m.id, m.content, m.user_id,
/// m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata`.
pub(super) fn payload_of_row(row: &[lbug::Value]) -> MemoryPayload {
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

/// Direct matches in scan order, deduplicated by logical id across ingest
/// generations (the highest generation wins), with the rows of the asked
/// domains among them and how many normative rows they hold.
#[derive(Default)]
pub(super) struct PrimaryPool {
    pub(super) all: Vec<SearchResult>,
    pub(super) filtered: Vec<SearchResult>,
    /// bare id -> (generation, index in `all`).
    pub(super) best_by_bare: HashMap<String, (u64, usize)>,
    pub(super) normative: usize,
}

impl PrimaryPool {
    pub(super) fn push(&mut self, sr: SearchResult, domain_match: bool, normative: bool) {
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

    pub(super) fn add(&mut self, sr: SearchResult, domain_match: bool, normative: bool) {
        if domain_match {
            self.filtered.push(sr.clone());
        }
        self.all.push(sr);
        self.normative += usize::from(normative);
    }
}

/// The stored id a qualified id reads from when no row carries that id itself:
/// `LadybugStore::resolve_legacy_alias` for a caller already inside a turn.
/// `legacy_alias_in_conn` is the writer's form and refuses protected rows,
/// which a read must still find.
pub(super) fn legacy_alias_for_read(
    conn: &Connection,
    namespace: &str,
    id: &str,
) -> Result<Option<String>> {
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
