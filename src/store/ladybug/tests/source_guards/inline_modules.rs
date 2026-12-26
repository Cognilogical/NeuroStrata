use crate::store::ladybug::tests::source_guards::{
    check_for_testing_uses_small_max_db_size, check_wal_recovery_source_contract,
    production_ladybug_source_from_tree, production_ladybug_sources, wal_recovery_source_fixture,
    write_temp_ladybug_tree,
};

#[test]
fn production_scan_rejects_empty_comment_only_and_test_only_trees() {
    let error = production_ladybug_sources(&[]).expect_err("empty tree must fail");
    assert!(
        error.contains("no Ladybug"),
        "error must say no sources were found: {error}"
    );

    let comment_only = vec![(
        "ladybug.rs".to_string(),
        "// pub fn for_testing() { Self::with_system_config(); }\n// Database::new\n".to_string(),
    )];
    let error = production_ladybug_sources(&comment_only).expect_err("comment-only tree must fail");
    assert!(
        error.contains("no production"),
        "error must say no production sources were found: {error}"
    );

    let test_only = vec![(
            "ladybug.rs".to_string(),
            "#[cfg(test)]\nmod tests {\n    pub fn for_testing() {\n        Self::with_system_config().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n    }\n}\n"
                .to_string(),
        )];
    let error =
        production_ladybug_sources(&test_only).expect_err("test-module-only tree must fail");
    assert!(
        error.contains("no production"),
        "error must say no production sources were found: {error}"
    );

    let external_test_only = vec![
            (
                "ladybug.rs".to_string(),
                "pub mod limits;\n#[cfg(test)]\nmod store_limits_tests;\npub fn other() {}\n"
                    .to_string(),
            ),
            (
                "ladybug/store_limits_tests.rs".to_string(),
                "pub fn for_testing() {\n    Self::with_system_config().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n}\n"
                    .to_string(),
            ),
        ];
    let production = production_ladybug_sources(&external_test_only)
        .expect("root production code remains after excluding the external test module");
    assert!(
        !production
            .iter()
            .any(|(rel, _)| rel == "ladybug/store_limits_tests.rs"),
        "externally declared #[cfg(test)] module must be excluded"
    );
    let error = check_for_testing_uses_small_max_db_size(
        &production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .expect_err("test-only external module must not satisfy the for_testing guard");
    assert!(
        error.contains("for_testing exists"),
        "error must say production for_testing is missing: {error}"
    );
}

#[test]
fn nested_external_cfg_test_modules_do_not_supply_inline_guards() {
    let for_testing_child = "pub fn for_testing() {\n\
            let cfg = SystemConfig::default()\n\
                .max_db_size(max_db_size)\n\
                .buffer_pool_size(buffer_pool_size);\n\
            Self::with_system_config();\n\
        }\n";
    let cases = [
            (
                "nested-inline-fake",
                "mod inline {\n    #[cfg(test)]\n    mod fake;\n}\npub fn keep_production() {}\n",
                "ladybug/inline/fake.rs",
            ),
            (
                "deeply-nested-inline-fake",
                "mod outer {\n    mod inner {\n        #[cfg(test)]\n        mod fake;\n    }\n}\npub fn keep_production() {}\n",
                "ladybug/outer/inner/fake.rs",
            ),
        ];
    for (label, root_source, child_rel) in cases {
        let tree = write_temp_ladybug_tree(
            label,
            &[("ladybug.rs", root_source), (child_rel, for_testing_child)],
        );
        let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
            .expect("production module tree readable");
        let result = check_for_testing_uses_small_max_db_size(&production);
        let _ = std::fs::remove_dir_all(&tree);
        assert!(
            !production.contains("max_db_size(max_db_size)"),
            "{label}: nested cfg(test) external module must be excluded: {production}"
        );
        let error = result.expect_err(&format!(
            "{label}: test-only nested child must not satisfy for_testing"
        ));
        assert!(
            error.contains("for_testing exists"),
            "{label}: error must say production for_testing is missing: {error}"
        );
    }

    let tree = write_temp_ladybug_tree(
            "nested-cfg-test-dir-fake",
            &[
                (
                    "ladybug.rs",
                    "mod inline {\n    #[cfg(test)]\n    mod fake;\n}\npub fn keep_production() {}\n",
                ),
                (
                    "ladybug/inline/fake/nested.rs",
                    "pub fn for_testing() {\n    let _ = \".max_db_size(max_db_size)\";\n    Self::with_system_config();\n}\n",
                ),
            ],
        );
    let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
        .expect("production module tree readable");
    let result = check_for_testing_uses_small_max_db_size(&production);
    let _ = std::fs::remove_dir_all(&tree);
    assert!(
        !production.contains("max_db_size(max_db_size)"),
        "nested cfg(test) module directory must be excluded: {production}"
    );
    let error = result.expect_err("test-only nested directory must not satisfy for_testing");
    assert!(
        error.contains("for_testing exists"),
        "error must say production for_testing is missing: {error}"
    );

    let tree = write_temp_ladybug_tree(
        "nested-cfg-test-wal-fake",
        &[
            (
                "ladybug.rs",
                "mod inline {\n    #[cfg(test)]\n    mod fake;\n}\npub fn keep_production() {}\n",
            ),
            ("ladybug/inline/fake.rs", &wal_recovery_source_fixture()),
        ],
    );
    let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
        .expect("production module tree readable");
    let result = check_wal_recovery_source_contract(&production);
    let _ = std::fs::remove_dir_all(&tree);
    assert!(
        !production.contains("Database::new"),
        "nested cfg(test) module must not leak WAL needles: {production}"
    );
    let error = result.expect_err("test-only nested module must not satisfy the WAL guard");
    assert!(
        error.contains("the shared opener is defined"),
        "error must say the production opener is missing: {error}"
    );

    let tree = write_temp_ladybug_tree(
        "nested-production-inline-good",
        &[
            (
                "ladybug.rs",
                "mod inline {\n    mod good;\n}\npub fn keep_production() {}\n",
            ),
            ("ladybug/inline/good.rs", for_testing_child),
        ],
    );
    let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
        .expect("production module tree readable");
    assert!(
        production.contains("max_db_size(max_db_size)"),
        "production child under a real nested module must remain: {production}"
    );
    check_for_testing_uses_small_max_db_size(&production)
        .expect("nested production module must satisfy the for_testing guard");
    let _ = std::fs::remove_dir_all(&tree);
}

#[test]
fn cfg_test_inline_parent_subtree_does_not_supply_inline_guards() {
    let for_testing_child = "pub fn for_testing() {\n\
            let cfg = SystemConfig::default()\n\
                .max_db_size(max_db_size)\n\
                .buffer_pool_size(buffer_pool_size);\n\
            Self::with_system_config();\n\
        }\n";
    let cases = [
            (
                "cfg-tests-inline-fake",
                "#[cfg(test)]\nmod cfg_tests {\n    mod fake;\n}\npub fn keep_production() {}\n",
                "ladybug/cfg_tests/fake.rs",
            ),
            (
                "cfg-tests-inline-dir-fake",
                "#[cfg(test)]\nmod cfg_tests {\n    mod fake;\n}\npub fn keep_production() {}\n",
                "ladybug/cfg_tests/fake/deeper.rs",
            ),
            (
                "cfg-tests-deep-inline",
                "#[cfg(test)]\nmod outer {\n    mod inner {\n        mod fake;\n    }\n}\npub fn keep_production() {}\n",
                "ladybug/outer/inner/fake.rs",
            ),
        ];
    for (label, root_source, child_rel) in cases {
        let tree = write_temp_ladybug_tree(
            label,
            &[("ladybug.rs", root_source), (child_rel, for_testing_child)],
        );
        let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
            .expect("production module tree readable");
        let result = check_for_testing_uses_small_max_db_size(&production);
        let _ = std::fs::remove_dir_all(&tree);
        assert!(
            !production.contains("max_db_size(max_db_size)"),
            "{label}: test-only inline-module subtree must be excluded: {production}"
        );
        let error = result.expect_err(&format!(
            "{label}: test-only subtree must not satisfy for_testing guard"
        ));
        assert!(
            error.contains("for_testing exists"),
            "{label}: error must say production for_testing is missing: {error}"
        );
    }

    let tree = write_temp_ladybug_tree(
        "cfg-tests-inline-wal-fake",
        &[
            (
                "ladybug.rs",
                "#[cfg(test)]\nmod cfg_tests {\n    mod fake;\n}\npub fn keep_production() {}\n",
            ),
            ("ladybug/cfg_tests/fake.rs", &wal_recovery_source_fixture()),
        ],
    );
    let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
        .expect("production module tree readable");
    let result = check_wal_recovery_source_contract(&production);
    let _ = std::fs::remove_dir_all(&tree);
    assert!(
        !production.contains("Database::new"),
        "test-only inline-module subtree must not leak WAL opens: {production}"
    );
    let error = result.expect_err("test-only inline subtree must not satisfy WAL guard");
    assert!(
        error.contains("the shared opener is defined"),
        "error must say the production opener is missing: {error}"
    );
}
