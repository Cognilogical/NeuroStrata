use super::*;

#[test]
fn known_ids_resolve_a_namespace_path_in_any_generation() {
    let known = KnownIds::new(["ns::4::src/hello.rs", "ns::4::src/other.rs"]);
    assert_eq!(
        known.resolve("ns::src/hello.rs").as_deref(),
        Some("ns::4::src/hello.rs")
    );
    // A superseded generation-scoped declaration (`ns::3::path`) remaps
    // onto the active generation's row for the same logical path (#556);
    // an unknown namespace never strips.
    assert_eq!(
        known.resolve("ns::3::src/hello.rs").as_deref(),
        Some("ns::4::src/hello.rs")
    );
    assert_eq!(known.resolve("elsewhere::src/hello.rs"), None);
    assert_eq!(
        known.resolve("ns::4::src/hello.rs").as_deref(),
        Some("ns::4::src/hello.rs")
    );

    // Two generations hold the path (two worktrees): F0181 keeps a
    // deterministic candidate instead of collapsing the collision to None,
    // so a pointer-less plain target still resolves (Declared, not
    // Orphaned).
    let both = KnownIds::new(["ns::4::src/hello.rs", "ns::5::src/hello.rs"]);
    assert_eq!(
        both.resolve("ns::src/hello.rs").as_deref(),
        Some("ns::4::src/hello.rs")
    );
    assert_eq!(
        both.resolve("src/hello.rs").as_deref(),
        Some("ns::4::src/hello.rs")
    );
    // A superseded declaration remaps onto the same deterministic candidate
    // (#556 + F0181). The pinned scope still refuses that remap (see
    // `known_ids_pinned_scopes_generations_and_settled_empty_filters_all`).
    assert_eq!(
        both.resolve("ns::3::src/hello.rs").as_deref(),
        Some("ns::4::src/hello.rs")
    );

    // `ns::path` never leaves its namespace.
    let two_ns = KnownIds::new(["a::1::x.rs", "b::1::y.rs", "b::1::x.rs"]);
    assert_eq!(two_ns.resolve("a::y.rs"), None);
    assert_eq!(two_ns.resolve("a::x.rs").as_deref(), Some("a::1::x.rs"));
    assert_eq!(two_ns.resolve("b::x.rs").as_deref(), Some("b::1::x.rs"));
    let two_gens = KnownIds::new(["a::1::x.rs", "a::2::x.rs", "b::1::x.rs"]);
    assert_eq!(two_gens.resolve("a::x.rs").as_deref(), Some("a::1::x.rs"));

    // The deterministic candidate is independent of row-return order: the
    // lowest generation wins however the store lists the rows.
    let reversed = KnownIds::new(["ns::5::src/hello.rs", "ns::4::src/hello.rs"]);
    assert_eq!(
        reversed.resolve("ns::src/hello.rs").as_deref(),
        Some("ns::4::src/hello.rs")
    );
    assert_eq!(
        reversed.resolve("src/hello.rs").as_deref(),
        Some("ns::4::src/hello.rs")
    );
    // Cross-namespace ambiguity stays ambiguous in either order.
    let cross_a = KnownIds::new(["ProjectA::src/main.rs", "ProjectB::src/main.rs"]);
    let cross_b = KnownIds::new(["ProjectB::src/main.rs", "ProjectA::src/main.rs"]);
    assert_eq!(cross_a.resolve("src/main.rs"), None);
    assert_eq!(cross_b.resolve("src/main.rs"), None);
    // Two generations of one namespace plus a foreign holder stays
    // ambiguous for the bare path, while the namespace-scoped target still
    // resolves deterministically to its lowest generation.
    let mixed = KnownIds::new([
        "ProjectA::5::src/main.rs",
        "ProjectA::4::src/main.rs",
        "ProjectB::4::src/main.rs",
    ]);
    assert_eq!(mixed.resolve("src/main.rs"), None);
    assert_eq!(
        mixed.resolve("ProjectA::src/main.rs").as_deref(),
        Some("ProjectA::4::src/main.rs")
    );
    assert_eq!(
        mixed.resolve("ProjectB::src/main.rs").as_deref(),
        Some("ProjectB::4::src/main.rs")
    );
}

/// A pinned set drops superseded generation rows; the settled form also
/// drops them when the set is empty, while the legacy form keeps its
/// no-filter behavior.
#[test]
fn known_ids_pinned_scopes_generations_and_settled_empty_filters_all() {
    let ids = ["ns::2::src/a.rs", "ns::3::src/b.rs", "rule-1"];
    let live = std::collections::HashSet::from([3u64]);
    let pinned = KnownIds::pinned_settled(ids, &live);
    assert!(pinned.contains("ns::3::src/b.rs"));
    assert!(
        !pinned.contains("ns::2::src/a.rs"),
        "a superseded row is history"
    );
    assert!(pinned.contains("rule-1"), "unscoped ids stay reachable");
    // A declaration of another generation is never rebound onto a live row
    // of a different source generation (#632).
    assert_eq!(pinned.resolve("ns::2::src/a.rs"), None);

    let empty = std::collections::HashSet::new();
    let legacy = KnownIds::new(ids);
    assert!(
        legacy.contains("ns::2::src/a.rs"),
        "no pin given keeps the legacy no-filter behavior"
    );

    let settled = KnownIds::pinned_settled(ids, &empty);
    assert!(
        !settled.contains("ns::2::src/a.rs"),
        "a settled empty set means no generation is active"
    );
    assert!(!settled.contains("ns::3::src/b.rs"));
    assert!(settled.contains("rule-1"));
}
