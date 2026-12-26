use super::GenerationScope;
use super::known_id_namespace;
use super::known_path_candidate;

/// The ids a namespace actually holds, indexed so a declaration can be resolved
/// without scanning them.
///
/// Node ids became repository-relative, so a memory written when ingestion
/// produced absolute ids declares `C:/proj/src/foo.rs` and matches nothing now.
/// Its tail still identifies the file, so a declaration ending in `/<id>`
/// resolves to that id, and a suffix matching more than one node is left alone.
///
/// That rule is unchanged. Asking it of every known id in turn was the problem:
/// O(declarations x nodes) comparisons with a `format!` allocation per
/// comparison, on the path that runs at the end of every ingest. A declaration
/// has only as many path suffixes as it has separators, so looking each of
/// those up answers the same question in a handful of hashes however large the
/// namespace grows.
pub struct KnownIds<'a> {
    ids: std::collections::HashSet<&'a str>,
    /// Qualified ids indexed by the bare path inside them, so a rule naming
    /// `src/lib.rs` finds `NeuroStrata::src/lib.rs` without scanning. A path
    /// held by more than one namespace is recorded as ambiguous and resolves to
    /// neither: a GOVERNS edge into another project's file is worse than none.
    /// A path held by several generations of one namespace keeps the
    /// deterministic lowest-generation candidate (F0181) so a plain target is
    /// classified as Declared rather than Orphaned.
    by_path: std::collections::HashMap<&'a str, Option<&'a str>>,
    /// Qualified ids indexed by (namespace, logical path), so `ns::path` (a
    /// rule target stored without a generation) resolves only to a node of
    /// that namespace. Several generations of one namespace keep the
    /// deterministic lowest-generation candidate (F0181); a namespace never
    /// resolves to another namespace's path.
    by_ns_path: std::collections::HashMap<(&'a str, &'a str), Option<&'a str>>,
    /// The generation scope the caller asked for. One scope enum built through
    /// [`KnownIds::for_scope`], so consumers share construction while stating
    /// their policy explicitly instead of ad-hoc filtering.
    generation_scope: GenerationScope<'a>,
    /// The mention candidate map, derived once on first use. Rebuilding it
    /// per memory was O(memories x ids) on the edge-replay pass.
    candidates_cache: std::sync::OnceLock<std::collections::HashMap<String, String>>,
}

impl crate::mention::SymbolIndex for KnownIds<'_> {
    /// The candidate map the detector needs is already memoized on the
    /// index, so it is handed back instead of re-derived per memory.
    fn cached_candidates(&self) -> Option<std::collections::HashMap<String, String>> {
        Some(self.mention_candidates())
    }
}

impl<'a> KnownIds<'a> {
    /// Index every id. A bare path is reachable exactly as-is; a qualified or
    /// generation-scoped id is reachable by its logical path. No generation
    /// filter: used by tests and by callers that have already narrowed the set.
    pub fn new(ids: impl IntoIterator<Item = &'a str>) -> Self {
        Self::for_scope(ids, GenerationScope::Unpinned)
    }

    /// Index only one source's active generation nodes. Callers must pass the
    /// rows scoped to that source; a generation-scoped id whose generation is
    /// not `active_gen` is left out, and so is any id that is not
    /// generation-scoped at all (a rule/task UUID, or a pre-generation
    /// qualified id) -- only that source's published generation is reachable.
    /// This is relink's `GenerationScope::SourceActive` policy (#746 F0160).
    pub fn active(ids: impl IntoIterator<Item = &'a str>, active_gen: u64) -> Self {
        Self::for_scope(ids, GenerationScope::SourceActive(active_gen))
    }

    /// Index every id except a generation-scoped id whose generation is not in
    /// `active_generations`, and never treat a declaration whose generation is
    /// still active as superseded.
    ///
    /// A superseded generation's rows remain in the store as history and are
    /// unreachable through edge resolution, so they must not count as live
    /// targets. Pinning also keeps `resolve` from rebinding a declaration that
    /// is *not* superseded onto another source's newer row: generation numbers
    /// are per source, so a higher number alone proves nothing (#632). This is
    /// classification's `GenerationScope::NamespacePinned` policy (#746 F0160).
    ///
    /// Non-scoped ids (rules, tasks, UUIDs, legacy qualified ids) are indexed
    /// exactly as [`KnownIds::new`] indexes them. This is the settled form, so
    /// an empty set really means "no active generations" and every
    /// generation-scoped id is history. Use it only after a bracketed
    /// snapshot: a caller with no pin must use [`KnownIds::new`], whose empty
    /// set keeps the legacy no-filter behavior.
    pub fn pinned_settled(
        ids: impl IntoIterator<Item = &'a str>,
        active_generations: &'a std::collections::HashSet<u64>,
    ) -> Self {
        Self::for_scope(
            ids,
            GenerationScope::NamespacePinned {
                active_generations,
                settled: true,
            },
        )
    }

    /// Shared construction point for every [`KnownIds`] scope. Relink passes
    /// [`GenerationScope::SourceActive`] and classification passes
    /// [`GenerationScope::NamespacePinned`]; see [`GenerationScope`] for why
    /// their policies deliberately differ.
    pub fn for_scope(ids: impl IntoIterator<Item = &'a str>, scope: GenerationScope<'a>) -> Self {
        Self::build(ids, scope)
    }

    fn build(ids: impl IntoIterator<Item = &'a str>, scope: GenerationScope<'a>) -> Self {
        let mut id_set: std::collections::HashSet<&'a str> = std::collections::HashSet::new();
        let mut by_path: std::collections::HashMap<&'a str, Option<&'a str>> =
            std::collections::HashMap::new();
        let mut by_ns_path: std::collections::HashMap<(&'a str, &'a str), Option<&'a str>> =
            std::collections::HashMap::new();

        for id in ids.into_iter().filter(|id| !id.is_empty()) {
            match scope {
                GenerationScope::SourceActive(active) => {
                    match crate::parser::ingest::split_scoped_id(id) {
                        Some((_, generation_no, _)) => {
                            if generation_no != active {
                                continue; // a stale generation is not reachable
                            }
                        }
                        // Not generation-scoped: not part of any active generation.
                        None => continue,
                    }
                }
                GenerationScope::NamespacePinned {
                    active_generations: generations,
                    settled,
                } => {
                    if settled || !generations.is_empty() {
                        if let Some((_, generation_no, _)) =
                            crate::parser::ingest::split_scoped_id(id)
                        {
                            if !generations.contains(&generation_no) {
                                continue; // history, not a live target
                            }
                        }
                    }
                }
                GenerationScope::Unpinned => {}
            }

            id_set.insert(id);
            // Only namespace- (or generation-) scoped ids are indexed by their
            // logical path; a bare id stays reachable exactly as-is.
            if id.contains(crate::parser::ingest::NAMESPACE_SEPARATOR) {
                let path = crate::parser::ingest::logical_path_of(id);
                if let Some((namespace, _)) =
                    id.split_once(crate::parser::ingest::NAMESPACE_SEPARATOR)
                {
                    if !path.is_empty() {
                        match by_ns_path.entry((namespace, path)) {
                            std::collections::hash_map::Entry::Vacant(slot) => {
                                slot.insert(Some(id));
                            }
                            std::collections::hash_map::Entry::Occupied(mut slot) => {
                                // F0181: several generations of one namespace keep
                                // a deterministic candidate (lowest generation,
                                // then smallest id) instead of collapsing to None
                                // (which misclassifies as Orphaned) or depending on
                                // row-return order.
                                if let Some(existing) = *slot.get() {
                                    slot.insert(Some(known_path_candidate(existing, id)));
                                }
                            }
                        }
                    }
                }
                if !path.is_empty() {
                    match by_path.entry(path) {
                        std::collections::hash_map::Entry::Vacant(slot) => {
                            slot.insert(Some(id));
                        }
                        std::collections::hash_map::Entry::Occupied(mut slot) => {
                            if let Some(existing) = *slot.get() {
                                if known_id_namespace(existing) == known_id_namespace(id) {
                                    // F0181: same-namespace generations keep a
                                    // deterministic candidate; row order from the
                                    // store never decides the worktree.
                                    slot.insert(Some(known_path_candidate(existing, id)));
                                } else {
                                    // A path held by two namespaces stays
                                    // ambiguous: a GOVERNS edge into another
                                    // project's file is worse than none.
                                    slot.insert(None);
                                }
                            }
                        }
                    }
                }
            }
        }

        Self {
            ids: id_set,
            by_path,
            by_ns_path,
            generation_scope: scope,
            candidates_cache: std::sync::OnceLock::new(),
        }
    }

    pub fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    /// Iterate the indexed ids (for mention candidate derivation).
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.ids.iter().copied()
    }

    /// Build the mention candidate map (candidate string -> symbol id),
    /// memoized: repeated calls share one derivation.
    pub fn mention_candidates(&self) -> std::collections::HashMap<String, String> {
        self.candidates_cache
            .get_or_init(|| crate::mention::build_candidates(self))
            .clone()
    }

    /// Finds the node a declaration means, when it does not name one exactly.
    pub fn resolve(&self, declared: &str) -> Option<String> {
        // Trailing slashes name a directory the same way the path without
        // one does; the ingested node id carries no trailing slash.
        let declared = declared.trim_end_matches('/');
        // Deliberately before normalisation: an id stored with backslashes is
        // still matched by naming it exactly, as it always was.
        if self.ids.contains(declared) {
            return Some(declared.to_string());
        }

        let declared = declared.replace('\\', "/");

        // An id qualified by its namespace is LONGER than the declaration that
        // names it: a rule says `src/lib.rs`, the id is `NeuroStrata::src/lib.rs`.
        // That is the common case now, so it is asked first. A path held by two
        // namespaces was indexed as ambiguous and resolves to neither.
        if let Some(found) = self.by_path.get(declared.as_str()) {
            return found.map(str::to_string);
        }

        // A rule target stored without a generation (`ns::path`) names the
        // same logical path in whichever generation is indexed. A generation-
        // scoped declaration (`ns::G::path`) keeps its generation: it is pinned
        // when it resolves exactly, and only a *superseded* one (the row it
        // names was pruned) is remapped onto the newer row for the same logical
        // path (#556). A declaration naming a newer or unknown generation is
        // not superseded and must not silently rebind onto an older row.
        if let Some((namespace, rest)) =
            declared.split_once(crate::parser::ingest::NAMESPACE_SEPARATOR)
        {
            if !namespace.contains('/') {
                if let Some((scoped_ns, declared_gen, bare)) =
                    crate::parser::ingest::split_scoped_id(&declared)
                {
                    match self.by_ns_path.get(&(scoped_ns.as_str(), bare.as_str())) {
                        Some(Some(found)) => {
                            let found_gen = crate::parser::ingest::split_scoped_id(found)
                                .map(|(_, generation, _)| generation);
                            // A declaration whose own generation is still
                            // active is not superseded, whatever number the
                            // found row carries: generation numbers are per
                            // source, so a higher one may belong to another
                            // source entirely. Rebinding would point this
                            // source's edge at that source's row (#632).
                            let declaration_is_pinned = match self.generation_scope {
                                GenerationScope::NamespacePinned {
                                    active_generations: generations,
                                    ..
                                } => generations.contains(&declared_gen),
                                GenerationScope::SourceActive(_) | GenerationScope::Unpinned => {
                                    false
                                }
                            };
                            if declaration_is_pinned {
                                return None;
                            }
                            // `None` means the indexed row predates generation
                            // scoping: there is no generation to compare, so the
                            // historical remap stands.
                            if found_gen.is_none_or(|found_gen| declared_gen < found_gen) {
                                return Some((*found).to_string());
                            }
                            return None;
                        }
                        Some(None) => return None,
                        None => {}
                    }
                } else if let Some(found) = self.by_ns_path.get(&(namespace, rest)) {
                    return found.map(str::to_string);
                }
                // Ids became qualified in the same change that made them
                // repository-relative, so a qualified declaration is never a
                // legacy absolute path. A suffix of it names a different file.
                return None;
            }
        }

        // The other direction: a declaration longer than the id it means, which
        // is a legacy absolute path naming a file the graph already holds.
        //
        // Its suffix can name that file two ways. Before migrating it is an id
        // (`src/lib.rs`); after doctor's migration, a re-ingest, it is the path
        // inside a qualified id (`NeuroStrata::src/lib.rs`). Checking only ids
        // meant every absolute declaration lost its edge at exactly the step
        // the migration tells people to take.
        let mut only: Option<&str> = None;
        for (separator, _) in declared.match_indices('/') {
            let suffix = &declared[separator + 1..];
            let mut hits: Vec<&str> = Vec::new();
            if let Some(id) = self.ids.get(suffix) {
                hits.push(id);
            }
            match self.by_path.get(suffix) {
                Some(Some(qualified)) => hits.push(qualified),
                // Held by more than one namespace: ambiguous, as above.
                Some(None) => return None,
                None => {}
            }
            for id in hits {
                if only.is_some() {
                    // A suffix matching more than one node is ambiguous, and a
                    // wrong edge is worse than a missing one.
                    return None;
                }
                only = Some(id);
            }
        }
        only.map(|id| id.to_string())
    }
}
