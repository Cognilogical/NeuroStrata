//! R12: Recall completeness + exact-identifier lane verification.
//!
//! Behavioral contract: the source files, trait definitions, and store
//! implementations that support the exact-identifier lane must exist and carry
//! the named interfaces. This file verifies those sources exist at the
//! declared paths, that the interfaces are *declared* (not merely mentioned in
//! a doc comment), and that `LadybugStore` actually overrides the empty trait
//! defaults (no runtime test execution needed).

use std::path::{Path, PathBuf};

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

/// Reads the active Ladybug module tree: the root `ladybug.rs` plus every
/// regular `.rs` file beneath the sibling `ladybug/` directory recursively.
/// Symlinks are never followed.
fn read_module_tree(root_file: &Path) -> Result<Vec<(String, String)>, String> {
    let root_meta = std::fs::symlink_metadata(root_file).map_err(|e| {
        format!(
            "module root {} is missing or unreadable: {e}",
            root_file.display()
        )
    })?;
    if root_meta.file_type().is_symlink() {
        return Err(format!(
            "module root is a symlink and will not be followed: {}",
            root_file.display()
        ));
    }
    if !root_meta.is_file() {
        return Err(format!(
            "module root is not a regular file: {}",
            root_file.display()
        ));
    }
    let parent = root_file.parent().unwrap_or_else(|| Path::new("."));
    let root_name = root_file
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("module root has no UTF-8 name: {}", root_file.display()))?
        .to_string();
    let root_text = std::fs::read_to_string(root_file)
        .map_err(|e| format!("module root {} is unreadable: {e}", root_file.display()))?;
    let mut out = vec![(root_name, root_text)];
    let module_dir = root_file.with_extension("");
    if let Ok(dir_meta) = std::fs::symlink_metadata(&module_dir) {
        if !dir_meta.file_type().is_symlink() && dir_meta.is_dir() {
            walk_module_dir(&module_dir, parent, &mut out)?;
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn walk_module_dir(
    dir: &Path,
    base_parent: &Path,
    out: &mut Vec<(String, String)>,
) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("module directory {} is unreadable: {e}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("module directory {} is unreadable: {e}", dir.display()))?
        .into_iter()
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for path in entries {
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("module entry {} is unreadable: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk_module_dir(&path, base_parent, out)?;
        } else if meta.is_file() && path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let rel = path
                .strip_prefix(base_parent)
                .map_err(|e| format!("module path {} escapes its tree: {e}", path.display()))?
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("module file {} is unreadable: {e}", path.display()))?;
            out.push((rel, text));
        }
    }
    Ok(())
}

fn repo_ladybug_module_sources() -> Vec<(String, String)> {
    let root_file = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/store/ladybug.rs");
    read_module_tree(&root_file).expect("Ladybug module tree is readable")
}

fn as_sources(modules: &[(String, String)]) -> Vec<(&str, &str)> {
    modules
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect()
}

fn write_temp_tree(label: &str, files: &[(&str, &str)]) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "ns-ladybug-guard-{}-{}-{}",
        label,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    for (rel, text) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture directory");
        }
        std::fs::write(&path, text).expect("write fixture module");
    }
    root
}

/// Return the body of the `impl <trait> for <type>` block across the combined
/// module sources, if any. The block runs from the `impl ... for ...` header
/// to the next top-level `impl ` (column 0), so only the declarations inside
/// *this* impl are returned, never same-named methods from another impl block.
fn impl_block_in_sources(
    sources: &[(&str, &str)],
    trait_name: &str,
    type_name: &str,
) -> Option<String> {
    let header = format!("impl {} for {} ", trait_name, type_name);
    for (_, src) in sources {
        if let Some(start) = src.find(&header) {
            let rest = &src[start..];
            let end = rest.find("\nimpl ").unwrap_or(rest.len());
            return Some(rest[..end].to_string());
        }
    }
    None
}

fn has_fn_declaration(block: &str, name: &str) -> bool {
    let needle = format!("fn {name}");
    let mut from = 0usize;
    while let Some(offset) = block[from..].find(&needle) {
        let after = from + offset + needle.len();
        match block[after..].chars().next() {
            None | Some('(') | Some('<') => return true,
            Some(ch) if ch.is_whitespace() => return true,
            Some(_) => from = after,
        }
    }
    false
}

fn check_contract_overrides(sources: &[(&str, &str)]) -> Result<(), String> {
    let block = impl_block_in_sources(sources, "VectorStore", "LadybugStore").ok_or_else(|| {
        "LadybugStore must implement VectorStore (impl VectorStore for LadybugStore missing from module tree)"
            .to_string()
    })?;
    for name in ["nearest_by_raw_distance", "find_active_exact_content"] {
        if !has_fn_declaration(&block, name) {
            return Err(format!(
                "LadybugStore::impl VectorStore must override: fn {}",
                name
            ));
        }
    }
    Ok(())
}

/// `LadybugStore` must override the empty trait defaults, or the raw-distance
/// and exact-content recall candidates silently disappear while this contract
/// still passes. Assert both overrides live inside its `impl VectorStore`
/// block, wherever that block lives in the module tree.
#[test]
fn ladybug_store_overrides_contract_methods() {
    let modules = repo_ladybug_module_sources();
    let sources = as_sources(&modules);
    check_contract_overrides(&sources).expect("LadybugStore must implement VectorStore");
}

#[test]
fn missing_trait_override_is_rejected() {
    let cases = [
        (
            "nearest_by_raw_distance",
            "impl VectorStore for LadybugStore {\n    async fn find_active_exact_content(&self) {}\n}\n",
        ),
        (
            "find_active_exact_content",
            "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n}\n",
        ),
        (
            "nearest_by_raw_distance",
            "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance_gone(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n",
        ),
        (
            "find_active_exact_content",
            "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content_gone(&self) {}\n}\n",
        ),
    ];
    for (missing, impl_text) in cases {
        let sources = [("src/store/ladybug/vector_store.rs", impl_text)];
        let error = check_contract_overrides(&sources)
            .expect_err("missing trait override must fail the guard");
        assert!(
            error.contains(missing),
            "error must name the missing override {missing}: {error}"
        );
    }
}

#[test]
fn missing_trait_impl_is_rejected() {
    let sources = [("src/store/ladybug.rs", "pub struct LadybugStore;\n")];
    let error = check_contract_overrides(&sources).expect_err("missing impl must fail");
    assert!(
        error.contains("impl VectorStore for LadybugStore"),
        "error must say the impl is missing: {error}"
    );
}

#[test]
fn relocated_module_override_is_found() {
    let tree = write_temp_tree(
        "relocated-overrides",
        &[
            ("ladybug.rs", "pub struct LadybugStore;\n"),
            (
                "ladybug/vector_store.rs",
                "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n",
            ),
        ],
    );
    let modules = read_module_tree(&tree.join("ladybug.rs")).expect("fixture module tree readable");
    assert!(
        modules
            .iter()
            .any(|(path, _)| path == "ladybug/vector_store.rs"),
        "reader must include child module files: {:?}",
        modules
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>()
    );
    let sources = as_sources(&modules);
    check_contract_overrides(&sources)
        .expect("trait overrides must be found when the impl lives in a child module");
    let _ = std::fs::remove_dir_all(&tree);
}

#[test]
fn missing_module_root_is_rejected() {
    let missing = std::env::temp_dir().join(format!(
        "ns-ladybug-missing-root-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let error = read_module_tree(&missing).expect_err("missing module root must fail");
    assert!(
        error.contains("missing or unreadable"),
        "error should explain the missing root: {error}"
    );
}
