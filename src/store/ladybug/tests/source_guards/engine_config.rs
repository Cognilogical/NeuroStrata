use crate::store::ladybug::tests::source_guards::{
    check_for_testing_uses_small_max_db_size, production_ladybug_source_from_tree,
    write_temp_ladybug_tree,
};

/// Drill-independent regression for c8te: even on a dev box that allows
/// 8 TiB mmaps via overcommit, this test verifies the configuration
/// choice directly: `for_testing` MUST keep the `max_db_size` /
/// `buffer_pool_size` overrides in its function body. If someone
/// drops the overrides, the C++ default (8 TiB on Linux x64) returns
/// at the binding level (`lbug_rs.cpp` only forwards the Rust value
/// if `!= -1u`/u32::MAX, but the C++ ctor's `SystemConfig()` sets the
/// 8 TiB default BEFORE the binding overlay -- so leaving the Rust
/// value at `Default::default()` re-enables the 8 TiB).
///
/// Scoped to the production module tree (root plus child modules, with
/// `#[cfg(test)]` items and externally declared `#[cfg(test)]` module
/// subtrees excluded), so the assertion cannot match its own search
/// string or test-only text.
#[test]
fn for_testing_uses_small_max_db_size() {
    let root_file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/store/ladybug.rs");
    let production =
        production_ladybug_source_from_tree(&root_file).expect("production module tree readable");
    check_for_testing_uses_small_max_db_size(&production).unwrap_or_else(|error| panic!("{error}"));
}

#[test]
fn for_testing_guard_rejects_missing_size_overrides() {
    let valid = "pub fn for_testing(local_path: impl Into<PathBuf>, dimensions: usize) -> Result<Self> {\n    let max_db_size = 4;\n    let buffer_pool_size = 4;\n    let cfg = SystemConfig::default()\n        .max_db_size(max_db_size)\n        .buffer_pool_size(buffer_pool_size);\n    Self::with_system_config(local_path, cfg, dimensions)\n}\n";
    check_for_testing_uses_small_max_db_size(valid).expect("control fixture must pass");
    let missing_max = valid.replace(".max_db_size(max_db_size)", "");
    let error = check_for_testing_uses_small_max_db_size(&missing_max)
        .expect_err("missing max_db_size override must fail");
    assert!(
        error.contains("max_db_size"),
        "error must name max_db_size: {error}"
    );
    let missing_pool = valid.replace(".buffer_pool_size(buffer_pool_size)", "");
    let error = check_for_testing_uses_small_max_db_size(&missing_pool)
        .expect_err("missing buffer_pool_size override must fail");
    assert!(
        error.contains("buffer_pool_size"),
        "error must name buffer_pool_size: {error}"
    );
}

#[test]
fn for_testing_guard_rejects_overrides_outside_function_body() {
    let cross_function = "pub fn for_testing() {}\n\
            fn helper() -> Config {\n\
                let cfg = SystemConfig::default()\n\
                    .max_db_size(max_db_size)\n\
                    .buffer_pool_size(buffer_pool_size);\n\
                Self::with_system_config();\n\
                cfg\n\
            }\n";
    let error = check_for_testing_uses_small_max_db_size(cross_function)
        .expect_err("overrides in a helper outside for_testing must not satisfy the guard");
    assert!(
        error.contains("max_db_size"),
        "error must name max_db_size: {error}"
    );

    let nested_block_helper = "pub fn for_testing() {\n    if false {\n        let cfg = SystemConfig::default();\n        cfg\n    } else {\n        Config::default()\n    }\n}\n\
            fn helper() { let _ = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size); Self::with_system_config(); }\n";
    let error = check_for_testing_uses_small_max_db_size(nested_block_helper)
        .expect_err("nested braces must not leak the body past for_testing's closing brace");
    assert!(
        error.contains("max_db_size"),
        "error must name max_db_size: {error}"
    );
}

#[test]
fn for_testing_guard_rejects_missing_system_config_call() {
    let missing_marker = "pub fn for_testing() {\n\
            let cfg = SystemConfig::default()\n\
                .max_db_size(max_db_size)\n\
                .buffer_pool_size(buffer_pool_size);\n\
            cfg\n\
        }\n\
        fn helper() { Self::with_system_config(); }\n";
    let error = check_for_testing_uses_small_max_db_size(missing_marker)
        .expect_err("missing in-body Self::with_system_config call must fail");
    assert!(
        error.contains("end of for_testing call"),
        "error must name the missing for_testing call: {error}"
    );
}

#[test]
fn for_testing_guard_excludes_test_modules_and_finds_moved_production() {
    let tree = write_temp_ladybug_tree(
            "relocated-for-testing",
            &[
                (
                    "ladybug.rs",
                    "pub mod limits;\n#[cfg(test)]\nmod tests {\n    mod fake;\n    pub fn for_testing() {\n        Self::with_system_config().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n    }\n}\n",
                ),
                (
                    "ladybug/limits.rs",
                    "pub fn for_testing(local_path: impl Into<PathBuf>, dimensions: usize) -> Result<Self> {\n    let max_db_size = 4;\n    let buffer_pool_size = 4;\n    let cfg = SystemConfig::default()\n        .max_db_size(max_db_size)\n        .buffer_pool_size(buffer_pool_size);\n    Self::with_system_config(local_path, cfg, dimensions)\n}\n",
                ),
                (
                    "ladybug/tests/fake.rs",
                    "pub fn for_testing() { Self::with_system_config(); }\n",
                ),
            ],
        );
    let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
        .expect("production module tree readable");
    check_for_testing_uses_small_max_db_size(&production)
        .expect("moved production for_testing must be found");
    let _ = std::fs::remove_dir_all(&tree);
}

#[test]
fn for_testing_guard_ignores_test_only_tokens() {
    let tree = write_temp_ladybug_tree(
            "test-only-overrides",
            &[
                (
                    "ladybug.rs",
                    "pub mod limits;\n#[cfg(test)]\nmod inline_tests {\n    pub fn for_testing() {\n        Self::with_system_config().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n    }\n}\n#[cfg(test)]\nmod tests;\n",
                ),
                (
                    "ladybug/limits.rs",
                    "pub fn for_testing() {\n    Self::with_system_config();\n}\n",
                ),
                (
                    "ladybug/tests.rs",
                    "mod nested;\npub fn for_testing() {\n    Self::with_system_config().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n}\n",
                ),
                (
                    "ladybug/tests/nested.rs",
                    "pub fn for_testing() {\n    Self::with_system_config().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n}\n",
                ),
            ],
        );
    let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
        .expect("production module tree readable");
    assert!(
        !production.contains("max_db_size(max_db_size)"),
        "test-only override text must not leak into production source"
    );
    let error = check_for_testing_uses_small_max_db_size(&production)
        .expect_err("production for_testing missing overrides must fail");
    assert!(
        error.contains("max_db_size"),
        "error must name max_db_size: {error}"
    );
    let _ = std::fs::remove_dir_all(&tree);
}

#[test]
fn for_testing_guard_requires_exact_function_identifier() {
    for renamed in ["for_testing_helper", "for_testing2"] {
        let helper_only = format!(
                "pub fn {renamed}() {{\n    let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n    Self::with_system_config();\n}}\n"
            );
        let error = check_for_testing_uses_small_max_db_size(&helper_only)
            .expect_err("renamed helper must not satisfy for_testing guard");
        assert!(
            error.contains("for_testing exists"),
            "{renamed}: error must say production for_testing is missing: {error}"
        );
    }

    let helper_then_real = "pub fn for_testing_helper() {\n    let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n    Self::with_system_config();\n}\npub fn for_testing() {\n    Self::with_system_config();\n}\n";
    let error = check_for_testing_uses_small_max_db_size(helper_then_real)
        .expect_err("helper overrides must not stand in for the exact for_testing body");
    assert!(
        error.contains("max_db_size"),
        "error must name max_db_size from the exact function: {error}"
    );

    let real_positive = "pub fn for_testing() {\n    let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n    Self::with_system_config();\n}\n";
    check_for_testing_uses_small_max_db_size(real_positive)
        .expect("exact for_testing positive must pass");
}

#[test]
fn comment_only_for_testing_body_does_not_satisfy_guard() {
    let tree = write_temp_ladybug_tree(
            "comment-only-for-testing",
            &[(
                "ladybug.rs",
                "pub fn other() {}\n// pub fn for_testing() {\n//     Self::with_system_config().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n// }\n",
            )],
        );
    let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
        .expect("production module tree readable");
    let error = check_for_testing_uses_small_max_db_size(&production)
        .expect_err("comment-only for_testing must not satisfy the guard");
    assert!(
        error.contains("for_testing exists"),
        "error must say production for_testing is missing: {error}"
    );
    let _ = std::fs::remove_dir_all(&tree);
}
