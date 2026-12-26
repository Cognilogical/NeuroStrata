use crate::store::ladybug::tests::source_guards::module_discovery::{
    check_module_path_components, read_ladybug_module_tree,
};
use crate::store::ladybug::tests::source_guards::rust_lexemes::char_literal_end;
use crate::store::ladybug::tests::source_guards::source_masking::strip_rust_comments;
use crate::store::ladybug::tests::source_guards::{
    production_ladybug_source_from_tree, wal_recovery_source_fixture, write_temp_ladybug_tree,
};

#[test]
fn orphan_child_module_does_not_supply_inline_guard_evidence() {
    let wal = wal_recovery_source_fixture();
    let tree = write_temp_ladybug_tree(
        "orphan-inline-child",
        &[
            ("ladybug.rs", "pub mod live;\n"),
            ("ladybug/live.rs", "pub fn live() {}\n"),
            ("ladybug/aaa.rs", wal.as_str()),
        ],
    );
    let error = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
        .expect_err("an undeclared orphan child module must be rejected");
    let _ = std::fs::remove_dir_all(&tree);
    assert!(
        error.contains("orphan module file ladybug/aaa.rs"),
        "error must name the orphan module: {error}"
    );
}

#[cfg(unix)]
#[test]
fn module_tree_reader_fails_closed_on_symlinks_and_non_directory_child() {
    use std::os::unix::fs::symlink;

    let root_only = write_temp_ladybug_tree(
        "reader-root-only",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    let root_result = read_ladybug_module_tree(&root_only.join("ladybug.rs"));
    let _ = std::fs::remove_dir_all(&root_only);
    let modules =
        root_result.expect("missing optional child directory is allowed only when NotFound");
    assert_eq!(modules.len(), 1);

    let link_root_tree = write_temp_ladybug_tree(
        "reader-link-root",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    let linked_root = link_root_tree.join("linked.rs");
    symlink("ladybug.rs", &linked_root).expect("symlink root fixture");
    let result = read_ladybug_module_tree(&linked_root);
    let _ = std::fs::remove_dir_all(&link_root_tree);
    let error = result.expect_err("symlinked root must fail");
    assert!(
        error.contains("symlink"),
        "error must name the symlink root: {error}"
    );

    let link_dir_tree = write_temp_ladybug_tree(
        "reader-link-dir",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    let real_dir = write_temp_ladybug_tree(
        "reader-link-dir-target",
        &[("ladybug/child.rs", "fn child() {}\n")],
    );
    symlink(real_dir.join("ladybug"), link_dir_tree.join("ladybug"))
        .expect("symlink module directory fixture");
    let result = read_ladybug_module_tree(&link_dir_tree.join("ladybug.rs"));
    let _ = std::fs::remove_dir_all(&link_dir_tree);
    let _ = std::fs::remove_dir_all(&real_dir);
    let error = result.expect_err("symlinked module directory must fail");
    assert!(
        error.contains("symlink"),
        "error must name the symlink module directory: {error}"
    );

    let link_child_tree = write_temp_ladybug_tree(
        "reader-link-child",
        &[
            ("ladybug.rs", "pub struct LadybugStore;\n"),
            ("ladybug/real.rs", "fn real() {}\n"),
        ],
    );
    symlink("real.rs", link_child_tree.join("ladybug/linked.rs")).expect("symlink child fixture");
    let result = read_ladybug_module_tree(&link_child_tree.join("ladybug.rs"));
    let _ = std::fs::remove_dir_all(&link_child_tree);
    let error = result.expect_err("symlinked child file must fail");
    assert!(
        error.contains("symlink"),
        "error must name the symlink child file: {error}"
    );

    let link_subdir_tree = write_temp_ladybug_tree(
        "reader-link-subdir",
        &[
            ("ladybug.rs", "pub struct LadybugStore;\n"),
            ("ladybug/real.rs", "fn real() {}\n"),
        ],
    );
    let subdir_target = write_temp_ladybug_tree(
        "reader-link-subdir-target",
        &[("ladybug/child.rs", "fn child() {}\n")],
    );
    symlink(
        subdir_target.join("ladybug"),
        link_subdir_tree.join("ladybug/linked"),
    )
    .expect("symlink directory fixture");
    let result = read_ladybug_module_tree(&link_subdir_tree.join("ladybug.rs"));
    let _ = std::fs::remove_dir_all(&link_subdir_tree);
    let _ = std::fs::remove_dir_all(&subdir_target);
    let error = result.expect_err("symlinked child directory must fail");
    assert!(
        error.contains("symlink"),
        "error must name the symlink child directory: {error}"
    );

    let non_dir_tree = write_temp_ladybug_tree(
        "reader-non-dir",
        &[
            ("ladybug.rs", "pub struct LadybugStore;\n"),
            ("ladybug", "not a directory\n"),
        ],
    );
    let result = read_ladybug_module_tree(&non_dir_tree.join("ladybug.rs"));
    let _ = std::fs::remove_dir_all(&non_dir_tree);
    let error = result.expect_err("a non-directory sibling ladybug path must fail closed");
    assert!(
        error.contains("not a directory"),
        "error must explain the non-directory module path: {error}"
    );

    let parent_target = write_temp_ladybug_tree(
        "reader-parent-target",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    let parent_tree = write_temp_ladybug_tree("reader-parent-link", &[("placeholder.txt", "")]);
    symlink(&parent_target, parent_tree.join("linked_parent"))
        .expect("symlink parent directory fixture");
    let result = read_ladybug_module_tree(&parent_tree.join("linked_parent/ladybug.rs"));
    let _ = std::fs::remove_dir_all(&parent_tree);
    let _ = std::fs::remove_dir_all(&parent_target);
    let error = result.expect_err("symlinked parent component must fail");
    assert!(
        error.contains("symlink"),
        "error must name the symlinked parent component: {error}"
    );

    let outside_base = ["/private/var/tmp", "/var/tmp"]
        .into_iter()
        .map(std::path::Path::new)
        .find(|path| path.is_dir())
        .map(|path| {
            path.join(format!(
                "ns-inline-unanchored-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ))
        })
        .expect("outside-anchor temp directory");
    std::fs::create_dir_all(&outside_base).expect("create outside-anchor fixture directory");
    std::fs::write(outside_base.join("real.rs"), "fn real() {}\n")
        .expect("write outside-anchor fixture");
    symlink("real.rs", outside_base.join("linked.rs")).expect("outside-anchor symlink fixture");
    let error = check_module_path_components(&outside_base.join("linked.rs"))
        .expect_err("unanchored absolute symlink path must fail closed");
    let _ = std::fs::remove_dir_all(&outside_base);
    assert!(
        error.to_ascii_lowercase().contains("unanchor")
            || error.to_ascii_lowercase().contains("symlink"),
        "error must name unanchored or symlink rejection: {error}"
    );

    let valid_tree = write_temp_ladybug_tree(
        "reader-valid-anchor",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    check_module_path_components(&valid_tree.join("ladybug.rs"))
        .expect("canonicalized temp anchor path must pass");
    let _ = std::fs::remove_dir_all(&valid_tree);

    let metadata_tree = write_temp_ladybug_tree(
        "reader-missing-meta",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    let error = check_module_path_components(&metadata_tree.join("missing.rs"))
        .expect_err("missing path component metadata must fail closed");
    let _ = std::fs::remove_dir_all(&metadata_tree);
    assert!(
        error.to_ascii_lowercase().contains("unreadable"),
        "error must name metadata failure: {error}"
    );

    let symlink_anchor_tree =
        write_temp_ladybug_tree("reader-symlink-anchor", &[("placeholder.txt", "")]);
    let symlink_anchor_target = write_temp_ladybug_tree(
        "reader-symlink-anchor-target",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    symlink(
        &symlink_anchor_target,
        symlink_anchor_tree.join("linked_anchor"),
    )
    .expect("symlinked anchor fixture");
    let error = check_module_path_components(&symlink_anchor_tree.join("linked_anchor/ladybug.rs"))
        .expect_err("symlinked anchor directory must fail closed");
    let _ = std::fs::remove_dir_all(&symlink_anchor_tree);
    let _ = std::fs::remove_dir_all(&symlink_anchor_target);
    assert!(
        error.contains("symlink"),
        "error must name the symlinked anchor directory: {error}"
    );
}

#[test]
fn char_literal_end_handles_escaped_quote_and_escape_sequences() {
    assert_eq!(char_literal_end(b"'\\''", 0), Ok(Some(4)));
    assert_eq!(char_literal_end(b"'\\\\'", 0), Ok(Some(4)));
    assert_eq!(char_literal_end(b"'\\n'", 0), Ok(Some(4)));
    assert_eq!(char_literal_end(b"'\\x7f'", 0), Ok(Some(6)));
    assert_eq!(char_literal_end(b"'a'", 0), Ok(Some(3)));
    assert_eq!(char_literal_end(b"'a>", 0), Ok(None));
    assert_eq!(
        char_literal_end(b"'a", 0),
        Err("unterminated char literal".to_string())
    );
    let stripped =
        strip_rust_comments("let c = '\\''; // comment\nlet d = 1;").expect("fixture strips");
    assert!(
        stripped.contains("let c = '\\'';"),
        "escaped quote char literal must survive comment stripping: {stripped}"
    );
    assert!(
        !stripped.contains("comment"),
        "trailing comment must be stripped: {stripped}"
    );
}
