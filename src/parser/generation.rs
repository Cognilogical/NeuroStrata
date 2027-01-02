//! Source/generation-scoped physical IDs and hash capture.
//!
//! Ingestion writes many nodes for one namespace. Two concurrent worktrees of
//! the same repository ingest into the same namespace, and the Memory table is
//! PRIMARY KEY (id) — one column — so "projects are separated by namespace" is
//! only true for a node if its id also separates *generations*. Otherwise the
//! second worktree's staging rows MERGE onto the first's and one worktree's
//! half-built tree silently overwrites the other's.
//!
//! A physical id is therefore three segments: `namespace`, `generation`, and
//! the logical path a rule names:
//!
//! ```text
//! NeuroStrata::7::src/store/ladybug.rs
//! ```
//!
//! The generation is a monotonic counter owned by the store
//! (`IngestGeneration`). Only the *active* generation's nodes are reachable
//! through edge resolution; earlier generations remain as history.
//!
//! This module is deliberately free of `crate::` dependencies so an
//! integration test can compile it from its real path and pin the id scheme
//! without a library target (see `tests/ingest/staged_publication_test.rs`).
//! `src/parser/ingest.rs` re-exports these helpers, and the store resolves
//! edge targets through them.

use sha2::{Digest, Sha256};

/// The separator between the segments of a physical id.
///
/// Two colons because a path cannot contain them on any platform we ingest
/// from, so splitting a qualified id back apart is unambiguous. `ingest.rs`
/// re-exports this as its `NAMESPACE_SEPARATOR` so the store and the server
/// keep referring to the same constant through the path they already use.
pub const NAMESPACE_SEPARATOR: &str = "::";

/// The physical id a node gets during staged ingestion: namespace, generation,
/// and the logical path a rule names. The generation is what keeps two
/// worktrees' nodes apart even when they share a namespace and a path.
pub fn generation_scoped_id(namespace: &str, generation: u64, logical_path: &str) -> String {
    format!(
        "{}{}{}{}{}",
        namespace, NAMESPACE_SEPARATOR, generation, NAMESPACE_SEPARATOR, logical_path
    )
}

/// The row key for one source's staged-ingestion pointer: the namespace and the
/// source that owns the generation. The active pointer lives under this key so
/// two worktrees of one repository (two sources, one namespace) never overwrite
/// each other's published generation.
pub fn generation_key(namespace: &str, source_key: &str) -> String {
    format!("{}{}{}", namespace, NAMESPACE_SEPARATOR, source_key)
}

/// Unambiguous provenance for the owner of a staged publication.
///
/// `generation_key` joins with `::`, which is also legal inside a namespace,
/// so lookalike owners (`("probe", "sub::src")` and `("probe::sub", "src")`)
/// collide on one pointer row. Length-prefixing each segment keeps their lease
/// ids distinct, letting recovery tell which owner actually published the
/// pending generation instead of collapsing the two into one.
pub fn stage_lease_id(namespace: &str, source_key: &str, generation: u64) -> String {
    format!(
        "{}:{}+{}:{}@{}",
        namespace.len(),
        namespace,
        source_key.len(),
        source_key,
        generation
    )
}

/// Splits a generation-scoped id back into its three segments.
///
/// Returns `None` for anything that is not generation-scoped: a bare path
/// (`src/lib.rs`), a legacy namespace-qualified id (`NeuroStrata::src/lib.rs`),
/// or a memory id a UUID produced. The middle segment must parse as a `u64`;
/// a qualified id whose path happens to look numeric (`ns::42`) has no second
/// separator, so it does not pass for a generation.
pub fn split_scoped_id(id: &str) -> Option<(String, u64, String)> {
    let mut parts = id.splitn(3, NAMESPACE_SEPARATOR);
    let namespace = parts.next()?;
    let generation = parts.next()?;
    let logical_path = parts.next()?; // a third segment is what scopes it
    let generation: u64 = generation.parse().ok()?;
    Some((namespace.to_string(), generation, logical_path.to_string()))
}

/// The logical path inside a physical id: namespace and generation stripped.
///
/// This is the string a rule names (`src/lib.rs`), so edge resolution and
/// `KnownIds` index on it. The stripping is deliberately lazier than
/// [`split_scoped_id`]:
///
/// * [`split_scoped_id`] only recognises a *generation-scoped* id — all three
///   segments (`<namespace>::<generation>::<logical path>`) with the middle
///   one parsing as a `u64` generation — and returns `None` otherwise. That
///   strictness is what makes it a safe inverse of [`generation_scoped_id`].
/// * [`logical_path_of`] accepts unscoped ids and is total. A namespace-only
///   id (`NeuroStrata::src/lib.rs`, no generation) still has its
///   `<namespace>::` prefix stripped even though there is no `@g<gen>::`
///   segment to peel, because a two-segment id's tail is the logical path a
///   rule would name. The `<generation>::` middle segment is dropped only
///   when it actually parses as a number; if it does not (or there is no
///   second separator), the id was never generation-scoped, so the tail after
///   the namespace is returned as the logical path. An id with no separator
///   at all (a bare UUID or an already-logical path) is returned unchanged.
pub fn logical_path_of(id: &str) -> &str {
    if let Some(first) = id.find(NAMESPACE_SEPARATOR) {
        let after_namespace = first + NAMESPACE_SEPARATOR.len();
        let rest = &id[after_namespace..];
        if let Some(second) = rest.find(NAMESPACE_SEPARATOR) {
            let middle = &rest[..second];
            if middle.parse::<u64>().is_ok() {
                return &rest[second + NAMESPACE_SEPARATOR.len()..];
            }
        }
        return rest;
    }
    id
}

/// The generation-free spelling of a generation-scoped id: `ns::G::path`
/// becomes `ns::path`. `None` for an id that is not generation-scoped.
///
/// A rule's relation targets are stored this way so they outlive the ingest
/// generation that was active when the rule was written: edges are relinked to
/// whichever generation is published, but the stored target never names one.
pub fn unpinned_target(id: &str) -> Option<String> {
    let (namespace, _, logical_path) = split_scoped_id(id)?;
    Some(format!(
        "{}{}{}",
        namespace, NAMESPACE_SEPARATOR, logical_path
    ))
}

/// The logical path a declared target names inside `namespace`: `ns::path`
/// and `ns::G::path` both give `path`. `None` when the target does not start
/// with this namespace's prefix, or nothing follows it.
pub fn own_namespace_path<'a>(namespace: &str, declared: &'a str) -> Option<&'a str> {
    let rest = declared
        .strip_prefix(namespace)?
        .strip_prefix(NAMESPACE_SEPARATOR)?;
    let path = match rest.split_once(NAMESPACE_SEPARATOR) {
        Some((generation, path)) if generation.parse::<u64>().is_ok() => path,
        _ => rest,
    };
    (!path.is_empty()).then_some(path)
}

/// Whether a declared target is this namespace's `ns::path` spelling: own
/// namespace, no generation segment. This is the form post-ingest
/// normalization stores, so checks that look for targets still needing
/// resolution must not count it.
pub fn is_unpinned_own_target(namespace: &str, declared: &str) -> bool {
    split_scoped_id(declared).is_none() && own_namespace_path(namespace, declared).is_some()
}

/// Whether `declared` is already the stored form of the node it `resolved`
/// to: a plain own-namespace target whose resolution, with its generation
/// segment removed, gives back `declared` itself. This is exactly when
/// post-ingest normalization leaves the target unchanged. A plain target that
/// resolves to a node of a different path is not stored.
/// A row with exact edge targets never binds the resolved generation node, so
/// its plain target is never stored in this sense.
pub fn is_stored_plain_target(
    namespace: &str,
    exact_row: bool,
    declared: &str,
    resolved: &str,
) -> bool {
    if exact_row || resolved.is_empty() || !is_unpinned_own_target(namespace, declared) {
        return false;
    }
    unpinned_target(resolved).as_deref().unwrap_or(resolved) == declared
}

/// Spellings an exact-mode target may bind, in order: the declared id first,
/// then its own-namespace-stripped alias. Verbatim must win because an exported
/// note's own id can itself begin with the namespace (`ns::7::path`); stripping
/// before checking would resolve that note to a different or nonexistent row.
pub fn exact_target_spellings<'a>(
    namespace: &str,
    declared: &'a str,
) -> impl Iterator<Item = &'a str> + use<'a> {
    let stripped = declared
        .strip_prefix(namespace)
        .and_then(|rest| rest.strip_prefix(NAMESPACE_SEPARATOR))
        .filter(|rest| !rest.is_empty());
    std::iter::once(declared).chain(stripped)
}

/// The first [`exact_target_spellings`] candidate that `exists` accepts.
///
/// Every caller resolving an exact target must use this one ordering. A caller
/// holding more than one id source (vault-known ids and stored ids) must fold
/// both into the predicate, so neither source can outrank the other by kind:
/// a stored verbatim id always beats a vault-known alias, and vice versa.
pub fn exact_target_match<'a>(
    namespace: &str,
    declared: &'a str,
    mut exists: impl FnMut(&str) -> bool,
) -> Option<&'a str> {
    exact_target_spellings(namespace, declared).find(|candidate| exists(candidate))
}

/// Fallible [`exact_target_match`] for callers whose existence check can fail.
pub fn exact_target_match_fallible<'a, E>(
    namespace: &str,
    declared: &'a str,
    mut exists: impl FnMut(&str) -> Result<bool, E>,
) -> Result<Option<&'a str>, E> {
    for candidate in exact_target_spellings(namespace, declared) {
        if exists(candidate)? {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

/// The lowercase hex SHA-256 of `bytes`, used for `file_sha256` and
/// `span_sha256` capture.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The parser logic version. Bump it whenever extraction changes in a way that
/// must re-parse already-ingested nodes even though the schema is unchanged.
pub const PARSER_LOGIC_VERSION: u32 = 3;

/// The stamp stored beside ingested rows: which logic version and which schema
/// fingerprint produced them. A change to either invalidates the stamp.
pub fn ingest_version(schema_fingerprint: &str) -> String {
    sha256_hex(format!("v{}:{}", PARSER_LOGIC_VERSION, schema_fingerprint).as_bytes())
}

/// Whether a stored stamp means the row must be re-parsed. A missing stamp is
/// a pre-migration row written before this guarantee existed, so it also
/// re-parses rather than being trusted.
pub fn version_gate_tripped(prev: Option<&str>, current: &str) -> bool {
    prev != Some(current)
}

/// Stable identity for one symbol.
///
/// The last segment is the SHA-256 of the symbol's full (untruncated)
/// definition text, not its start line. A definition that moves down the file
/// by twenty lines is still the same symbol, so re-ingesting unchanged code
/// upserts instead of accumulating a second copy — while a real edit changes
/// the hash and is a new symbol.
pub fn symbol_id(path: &str, kind: &str, name: &str, span_sha256: &str) -> String {
    format!("{}#{}:{}@{}", path, kind, name, span_sha256)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_lease_id_keeps_lookalike_namespaces_distinct() {
        // The separator is legal inside a namespace, so these two owner pairs
        // share a generation_key. Their stage leases must still differ or a
        // recovery could hand one owner's pending relink to the other.
        let owner = ("probe", "sub::src");
        let lookalike = ("probe::sub", "src");
        assert_eq!(
            generation_key(owner.0, owner.1),
            generation_key(lookalike.0, lookalike.1)
        );
        assert_ne!(
            stage_lease_id(owner.0, owner.1, 7),
            stage_lease_id(lookalike.0, lookalike.1, 7)
        );
        assert_eq!(
            stage_lease_id(owner.0, owner.1, 7),
            stage_lease_id(owner.0, owner.1, 7)
        );
    }

    #[test]
    fn a_generation_scoped_id_round_trips() {
        let id = generation_scoped_id("NeuroStrata", 7, "src/lib.rs");
        assert_eq!(id, "NeuroStrata::7::src/lib.rs");
        assert_eq!(
            split_scoped_id(&id),
            Some(("NeuroStrata".to_string(), 7, "src/lib.rs".to_string()))
        );
        assert_eq!(logical_path_of(&id), "src/lib.rs");
    }

    #[test]
    fn a_symbol_id_keeps_its_three_segments_when_scoped() {
        let id = generation_scoped_id("ns", 3, &symbol_id("a.rs", "functions", "main", "deadbeef"));
        let (ns, generation_no, path) = split_scoped_id(&id).expect("scoped");
        assert_eq!(ns, "ns");
        assert_eq!(generation_no, 3);
        assert_eq!(path, "a.rs#functions:main@deadbeef");
    }

    #[test]
    fn exact_target_spellings_put_the_verbatim_id_first() {
        assert_eq!(
            exact_target_spellings("ns", "ns::7::path").collect::<Vec<_>>(),
            vec!["ns::7::path", "7::path"]
        );
        assert_eq!(
            exact_target_spellings("ns", "ns::z").collect::<Vec<_>>(),
            vec!["ns::z", "z"]
        );
        assert_eq!(
            exact_target_spellings("ns", "z").collect::<Vec<_>>(),
            vec!["z"]
        );
        assert_eq!(
            exact_target_spellings("ns", "other::z").collect::<Vec<_>>(),
            vec!["other::z"]
        );
    }

    #[test]
    fn exact_target_match_prefers_a_stored_verbatim_id_over_a_vault_alias() {
        // The two sources are folded into one predicate so neither can win by
        // kind: `<ns>::z` is stored and `z` is only vault-known.
        let stored = ["ns::z"];
        let vault = ["z"];
        assert_eq!(
            exact_target_match("ns", "ns::z", |candidate| {
                stored.contains(&candidate) || vault.contains(&candidate)
            }),
            Some("ns::z")
        );
        // The alias still resolves when the verbatim spelling is absent.
        assert_eq!(
            exact_target_match("ns", "ns::z", |candidate| vault.contains(&candidate)),
            Some("z")
        );
        assert_eq!(exact_target_match("ns", "ns::missing", |_| false), None);
    }

    #[test]
    fn a_legacy_qualified_id_is_not_generation_scoped() {
        assert_eq!(split_scoped_id("ns::src/lib.rs"), None);
        assert_eq!(logical_path_of("ns::src/lib.rs"), "src/lib.rs");
    }

    #[test]
    fn a_bare_path_is_returned_unchanged() {
        assert_eq!(split_scoped_id("src/lib.rs"), None);
        assert_eq!(logical_path_of("src/lib.rs"), "src/lib.rs");
    }

    #[test]
    fn only_an_own_namespace_target_without_a_generation_is_unpinned() {
        assert!(is_unpinned_own_target("ns", "ns::src/lib.rs"));
        assert!(!is_unpinned_own_target("ns", "ns::3::src/lib.rs"));
        assert!(!is_unpinned_own_target("ns", "other::src/lib.rs"));
        assert!(!is_unpinned_own_target("ns", "src/lib.rs"));
    }

    #[test]
    fn a_plain_target_is_stored_only_when_it_resolves_to_its_own_path() {
        assert!(is_stored_plain_target(
            "ns",
            false,
            "ns::src/x.rs",
            "ns::3::src/x.rs"
        ));
        assert!(!is_stored_plain_target(
            "ns",
            false,
            "ns::missing/src/x.rs",
            "ns::3::src/x.rs"
        ));
        assert!(!is_stored_plain_target("ns", false, "ns::src/x.rs", ""));
        assert!(!is_stored_plain_target(
            "ns",
            false,
            "ns::3::src/x.rs",
            "ns::3::src/x.rs"
        ));
        assert!(!is_stored_plain_target(
            "ns",
            true,
            "ns::src/x.rs",
            "ns::3::src/x.rs"
        ));
    }

    #[test]
    fn a_numeric_path_is_not_a_generation_without_a_third_segment() {
        assert_eq!(split_scoped_id("ns::42"), None);
        assert_eq!(logical_path_of("ns::42"), "42");
    }

    #[test]
    fn two_worktrees_never_share_a_physical_id() {
        assert_ne!(
            generation_scoped_id("ns", 1, "src/lib.rs"),
            generation_scoped_id("ns", 2, "src/lib.rs"),
            "two generations of one namespace must not confluate on one id"
        );
    }

    #[test]
    fn two_sources_get_distinct_pointer_keys() {
        assert_ne!(
            generation_key("ns", "/a/worktree"),
            generation_key("ns", "/b/worktree"),
            "the active pointer is keyed by source, so worktree B cannot overwrite A"
        );
        assert_eq!(generation_key("ns", "/a/worktree"), "ns::/a/worktree");
    }

    #[test]
    fn a_symbol_id_does_not_change_when_the_start_line_moves() {
        let hash = sha256_hex("fn main() {}".as_bytes());
        // Same body hash: stable regardless of the line the definition moved to.
        assert_eq!(
            symbol_id("a.rs", "functions", "main", &hash),
            symbol_id("a.rs", "functions", "main", &hash)
        );
        // A different body hash is a different symbol, even at the same spot.
        assert_ne!(
            symbol_id("a.rs", "functions", "main", &hash),
            symbol_id("a.rs", "functions", "main", "0".repeat(64).as_str())
        );
    }

    #[test]
    fn hashes_are_lowercase_hex() {
        let hash = sha256_hex(b"");
        assert_eq!(
            hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert!(
            hash.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }
}
