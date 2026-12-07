//! R12: Recall completeness + exact-identifier lane verification.
//!
//! Behavioral contract: the source files, trait definitions, and store
//! implementations that support the exact-identifier lane must exist and carry
//! the named interfaces. This file verifies those sources exist at the
//! declared paths, that the interfaces are *declared* (not merely mentioned in
//! a doc comment), and that `LadybugStore` actually overrides the empty trait
//! defaults (no runtime test execution needed).

use std::path::Path;

/// The LadybugStore source must exist and contain the contract names.
#[test]
fn exact_identifier_source_paths_exist() {
    let paths = [
        "src/store/ladybug.rs",
        "src/traits.rs",
        "tests/raw_distance_contract.rs",
    ];
    for p in paths {
        let path = Path::new(p);
        assert!(path.exists(), "Source file must exist: {}", p);
    }
}

/// The trait source must *declare* the contract interfaces. A doc-comment
/// mention is not enough: the declaration itself (`fn <name>` / `pub struct
/// <name>`) must be present, so a removed or renamed method cannot pass by
/// leaving its name behind in a comment.
#[test]
fn trait_source_declares_contract_names() {
    let traits_text = std::fs::read_to_string("src/traits.rs").expect("traits.rs readable");

    // Method declarations. The `fn` prefix rules out doc-comment mentions.
    let methods = ["fn nearest_by_raw_distance", "fn find_active_exact_content"];
    for decl in methods {
        assert!(
            traits_text.contains(decl),
            "traits.rs must declare: {}",
            decl
        );
    }

    // Type declarations. The `pub struct` prefix rules out bare-name mentions.
    let types = [
        "pub struct RawDistanceQuery",
        "pub struct RawDistanceCandidate",
        "pub struct ExactContentCandidate",
    ];
    for decl in types {
        assert!(
            traits_text.contains(decl),
            "traits.rs must declare: {}",
            decl
        );
    }
}

/// Return the body of the `impl <trait> for <type>` block in `file`, if any.
/// The block runs from the `impl ... for ...` header to the next top-level
/// `impl ` (column 0), so only the declarations inside *this* impl are
/// returned, never same-named methods from another impl block.
fn impl_block(file: &str, trait_name: &str, type_name: &str) -> Option<String> {
    let src = std::fs::read_to_string(file).ok()?;
    let header = format!("impl {} for {} ", trait_name, type_name);
    let start = src.find(&header)?;
    let rest = &src[start..];
    let end = rest.find("\nimpl ").unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

/// `LadybugStore` must override the empty trait defaults, or the raw-distance
/// and exact-content recall candidates silently disappear while this contract
/// still passes. Assert both overrides live inside its `impl VectorStore`
/// block.
#[test]
fn ladybug_store_overrides_contract_methods() {
    let block = impl_block("src/store/ladybug.rs", "VectorStore", "LadybugStore")
        .expect("LadybugStore must implement VectorStore");
    let methods = ["fn nearest_by_raw_distance", "fn find_active_exact_content"];
    for decl in methods {
        assert!(
            block.contains(decl),
            "LadybugStore::impl VectorStore must override: {}",
            decl
        );
    }
}
