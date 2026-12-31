use crate::store::ladybug::DomainMatchMode;
use crate::store::ladybug::HashMap;
use crate::store::ladybug::HashSet;
use crate::store::ladybug::MemoryPayload;
use crate::store::ladybug::SearchResult;
use crate::store::ladybug::bare_id_of;
use crate::store::ladybug::split_scoped_id;

/// The vector scan's widening floor: the lexical path's cap, kept here so
/// search does not import lexical (a test keeps the two equal).
pub(in crate::store::ladybug) const MIN_WIDENED_SCAN_ROWS: usize = 1024;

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
        let generation_no = split_scoped_id(&sr.id).map(|(_, g, _)| g).unwrap_or(0);
        match self.best_by_bare.get(&bare) {
            Some(&(existing_gen, idx)) if generation_no > existing_gen => {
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
                self.best_by_bare.insert(bare, (generation_no, idx));
            }
            Some(_) => {}
            None => {
                self.best_by_bare
                    .insert(bare, (generation_no, self.all.len()));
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

/// What the reply keeps of a direct match: the request's reply filters and
/// its domain filter, as the store counts and cuts the page.
pub(super) struct ReplyScope<'a> {
    /// The asked domains with their expansions; empty when none was asked.
    pub(super) domain_keys: &'a HashSet<String>,
    /// The asked domains alone, set when expansion is off.
    pub(super) asked: Option<&'a HashSet<String>>,
    pub(super) keeps: Option<&'a crate::domain::ReplyFilters>,
}

impl ReplyScope<'_> {
    /// Of an asked or expanded domain; every row when no domain was asked.
    pub(super) fn in_domain(&self, p: &MemoryPayload) -> bool {
        self.domain_keys.is_empty()
            || crate::domain::domain_keys(&p.metadata)
                .iter()
                .any(|k| self.domain_keys.contains(k))
    }

    /// A row of a child domain the reply leaves out: its domain filter chose
    /// the rows (the row is of an expanded domain), and the reply keeps only
    /// rows of the asked domains themselves.
    pub(super) fn only_child_domain(&self, p: &MemoryPayload) -> bool {
        self.asked.is_some_and(|asked| {
            let keys = crate::domain::domain_keys(&p.metadata);
            keys.iter().any(|k| self.domain_keys.contains(k))
                && !keys.iter().any(|k| asked.contains(k))
        })
    }

    fn passes_filters(&self, p: &MemoryPayload) -> bool {
        self.keeps
            .is_none_or(|k| k.keeps(&p.memory_type, &p.metadata, &p.location))
    }

    /// A direct match the scan counts as kept.
    pub(super) fn keeps(&self, p: &MemoryPayload) -> bool {
        self.passes_filters(p) && !self.only_child_domain(p)
    }

    /// An exact or keyword match the reply shows once the page's mode is
    /// known: rows of a child domain are dropped only when the domain filter
    /// chose the rows, as the reply narrows only then.
    pub(super) fn shows(&self, p: &MemoryPayload, mode: DomainMatchMode) -> bool {
        self.passes_filters(p) && (mode != DomainMatchMode::Domain || !self.only_child_domain(p))
    }
}
