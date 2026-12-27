use crate::store::ladybug::tests::source_guards::{
    check_for_testing_uses_small_max_db_size, check_wal_recovery_source_contract,
    production_ladybug_source_from_tree, production_ladybug_sources, wal_recovery_source_fixture,
    write_temp_ladybug_tree,
};

#[test]
fn raw_module_identifiers_are_normalized_for_inline_guard_exclusion() {
    let for_testing_child = "pub fn for_testing() {\n    let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n    Self::with_system_config();\n}\n";
    let wal_child = wal_recovery_source_fixture();
    for (label, child_rel) in [
        ("file", "ladybug/type/fake.rs"),
        ("directory", "ladybug/type/fake/deeper.rs"),
    ] {
        let tree = write_temp_ladybug_tree(
            "raw-ident-for-testing",
            &[
                (
                    "ladybug.rs",
                    "mod r#type {\n    #[cfg(test)]\n    mod fake;\n}\npub fn other() {}\n",
                ),
                (child_rel, for_testing_child),
            ],
        );
        let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
            .expect("production module tree readable");
        let result = check_for_testing_uses_small_max_db_size(&production);
        let _ = std::fs::remove_dir_all(&tree);
        assert!(
            !production.contains("max_db_size(max_db_size)"),
            "{label}: raw-ident cfg(test) child must be excluded: {production}"
        );
        let error =
            result.expect_err("raw-ident cfg(test) child must not satisfy for_testing guard");
        assert!(
            error.contains("for_testing exists"),
            "{label}: error must say production for_testing is missing: {error}"
        );

        let tree = write_temp_ladybug_tree(
            "raw-ident-wal",
            &[
                (
                    "ladybug.rs",
                    "mod r#type {\n    #[cfg(test)]\n    mod fake;\n}\npub fn other() {}\n",
                ),
                (child_rel, wal_child.as_str()),
            ],
        );
        let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
            .expect("production module tree readable");
        let result = check_wal_recovery_source_contract(&production);
        let _ = std::fs::remove_dir_all(&tree);
        assert!(
            !production.contains("Database::new"),
            "{label}: raw-ident cfg(test) WAL child must be excluded: {production}"
        );
        let error = result.expect_err("raw-ident cfg(test) child must not satisfy WAL guard");
        assert!(
            error.contains("the shared opener is defined"),
            "{label}: error must say production opener is missing: {error}"
        );
    }

    let nested_root = "mod r#type {\n    mod inner {\n        #[cfg(test)]\n        mod fake;\n    }\n}\npub fn other() {}\n";
    let nested_tree = write_temp_ladybug_tree(
        "raw-ident-nested",
        &[
            ("ladybug.rs", nested_root),
            ("ladybug/type/inner/fake.rs", for_testing_child),
        ],
    );
    let production = production_ladybug_source_from_tree(&nested_tree.join("ladybug.rs"))
        .expect("production module tree readable");
    let result = check_for_testing_uses_small_max_db_size(&production);
    let _ = std::fs::remove_dir_all(&nested_tree);
    assert!(
        !production.contains("max_db_size(max_db_size)"),
        "nested raw-ident cfg(test) child must be excluded: {production}"
    );
    let error = result.expect_err("nested raw-ident cfg(test) child must not satisfy guard");
    assert!(
        error.contains("for_testing exists"),
        "nested: error must say production for_testing is missing: {error}"
    );

    let production_root = "mod r#type {\n    pub mod real;\n}\npub fn other() {}\n";
    let positive_tree = write_temp_ladybug_tree(
        "raw-ident-positive",
        &[
            ("ladybug.rs", production_root),
            ("ladybug/type/real.rs", for_testing_child),
        ],
    );
    let production = production_ladybug_source_from_tree(&positive_tree.join("ladybug.rs"))
        .expect("production module tree readable");
    let _ = std::fs::remove_dir_all(&positive_tree);
    assert!(
        production.contains("max_db_size(max_db_size)"),
        "production child under raw-ident module must remain evidence: {production}"
    );
    check_for_testing_uses_small_max_db_size(&production)
        .expect("production child under raw-ident module must satisfy guard");

    let positive_wal_tree = write_temp_ladybug_tree(
        "raw-ident-positive-wal",
        &[
            ("ladybug.rs", production_root),
            ("ladybug/type/real.rs", wal_child.as_str()),
        ],
    );
    let production = production_ladybug_source_from_tree(&positive_wal_tree.join("ladybug.rs"))
        .expect("production module tree readable");
    let _ = std::fs::remove_dir_all(&positive_wal_tree);
    assert!(
        production.contains("Database::new"),
        "production WAL child under raw-ident module must remain evidence: {production}"
    );
    check_wal_recovery_source_contract(&production)
        .expect("production WAL child under raw-ident module must satisfy guard");
}

#[test]
fn macro_bodies_and_invocations_do_not_supply_inline_guard_evidence() {
    let for_testing_body = "pub fn for_testing() { let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size); Self::with_system_config(); }";
    for (label, source) in [
        (
            "for_testing macro_rules decoy",
            format!(
                "macro_rules! decoy {{ () => {{ {for_testing_body} }}; }}\npub fn other() {{}}\n"
            ),
        ),
        (
            "for_testing macro invocation decoy",
            format!("decoy! {{ {for_testing_body} }}\npub fn other() {{}}\n"),
        ),
    ] {
        let production = production_ladybug_sources(&[("ladybug.rs".to_string(), source)])
            .expect("macro decoy fixture strips to other production item");
        let text = production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains("for_testing") && !text.contains("max_db_size"),
            "{label}: macro decoy leaked into production: {text}"
        );
        let error = check_for_testing_uses_small_max_db_size(&text)
            .expect_err("macro decoy must not satisfy for_testing guard");
        assert!(
            error.contains("for_testing exists"),
            "{label}: error must say production for_testing is missing: {error}"
        );
    }

    let valid_wal = wal_recovery_source_fixture();
    for (label, source) in [
        (
            "WAL macro_rules decoy",
            format!("macro_rules! decoy {{ () => {{ {valid_wal} }}; }}\npub fn other() {{}}\n"),
        ),
        (
            "WAL macro invocation decoy",
            format!("decoy! {{ {valid_wal} }}\npub fn other() {{}}\n"),
        ),
    ] {
        let production = production_ladybug_sources(&[("ladybug.rs".to_string(), source)])
            .expect("WAL macro decoy fixture strips to other production item");
        let text = production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains("Database::new") && !text.contains("open_in_mode"),
            "{label}: WAL macro decoy leaked into production: {text}"
        );
        let error = check_wal_recovery_source_contract(&text)
            .expect_err("macro decoy must not satisfy WAL guard");
        assert!(
            error.contains("the shared opener is defined"),
            "{label}: error must say production opener is missing: {error}"
        );
    }

    let positive_for_testing = "pub fn other() {}\npub fn for_testing() {\n    let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n    Self::with_system_config();\n}\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), positive_for_testing.to_string())])
            .expect("normal for_testing code must remain production");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    check_for_testing_uses_small_max_db_size(&text)
        .expect("normal for_testing code must satisfy the guard");

    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), valid_wal.clone())])
        .expect("normal WAL code must remain production");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    check_wal_recovery_source_contract(&text).expect("normal WAL code must satisfy the guard");
}

#[test]
fn cfg_test_non_module_items_do_not_satisfy_inline_guards() {
    let all_kinds = "pub fn keep_production() {}\n\
            #[cfg(test)] impl GoneImpl { fn gone_method() {} }\n\
            #[cfg(test)] fn gone_fn() {}\n\
            #[cfg(test)] const GONE_CONST: &str = \"gone\";\n\
            #[cfg(test)] static GONE_STATIC: usize = 0;\n\
            #[cfg(test)] struct GoneStruct;\n\
            #[cfg(test)] enum GoneEnum { A }\n\
            #[cfg(test)] type GoneType = usize;\n\
            #[cfg(test)] trait GoneTrait { fn gone_trait_fn(); }\n\
            #[cfg(test)] use std::fmt::Debug as GoneUse;\n\
            #[cfg(test)] mod gone_module;\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), all_kinds.to_string())])
            .expect("production item remains after stripping every cfg(test) item kind");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("keep_production"),
        "production item must remain"
    );
    for removed in [
        "GoneImpl",
        "gone_method",
        "gone_fn",
        "GONE_CONST",
        "GONE_STATIC",
        "GoneStruct",
        "GoneEnum",
        "GoneType",
        "GoneTrait",
        "gone_trait_fn",
        "GoneUse",
        "gone_module",
    ] {
        assert!(
            !text.contains(removed),
            "cfg(test) item {removed} must be stripped: {text}"
        );
    }

    let tree = write_temp_ladybug_tree(
            "cfg-test-fn-for-testing",
            &[(
                "ladybug.rs",
                "pub fn other() {}\n#[cfg(test)]\nfn for_testing() {\n    Self::with_system_config().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n}\n",
            )],
        );
    let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
        .expect("production module tree readable");
    let result = check_for_testing_uses_small_max_db_size(&production);
    let _ = std::fs::remove_dir_all(&tree);
    assert!(
        !production.contains("for_testing"),
        "cfg(test) fn must be removed from production source: {production}"
    );
    let error = result.expect_err("cfg(test) fn for_testing must not satisfy the guard");
    assert!(
        error.contains("for_testing exists"),
        "error must say production for_testing is missing: {error}"
    );

    let tree = write_temp_ladybug_tree(
            "cfg-test-const-for-testing",
            &[(
                "ladybug.rs",
                "pub fn other() {}\n#[cfg(test)]\nconst FOR_TESTING: &str = \"pub fn for_testing() { Self::with_system_config().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size); }\";\n",
            )],
        );
    let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
        .expect("production module tree readable");
    let result = check_for_testing_uses_small_max_db_size(&production);
    let _ = std::fs::remove_dir_all(&tree);
    let error = result.expect_err("cfg(test) const must not satisfy the for_testing guard");
    assert!(
        error.contains("for_testing exists"),
        "error must say production for_testing is missing: {error}"
    );

    let fake_wal = format!(
            "pub fn other() {{}}\n#[cfg(test)]\nfn fake_wal_contract() {{\n{}\n}}\n#[cfg(test)]\nconst RENAME: &str = \"std::fs::rename\";\n",
            wal_recovery_source_fixture()
        );
    let tree = write_temp_ladybug_tree("cfg-test-fn-wal", &[("ladybug.rs", &fake_wal)]);
    let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
        .expect("production module tree readable");
    let result = check_wal_recovery_source_contract(&production);
    let _ = std::fs::remove_dir_all(&tree);
    assert!(
        !production.contains("Database::new"),
        "cfg(test) fn must not leak WAL opens into production source: {production}"
    );
    assert!(
        !production.contains("std::fs::rename"),
        "cfg(test) const must not leak WAL needles into production source: {production}"
    );
    let error = result.expect_err("cfg(test) fn/const must not satisfy the WAL census");
    assert!(
        error.contains("the shared opener is defined"),
        "error must say the production opener is missing: {error}"
    );
}

#[test]
fn cfg_test_macro_items_do_not_satisfy_inline_guards() {
    let macro_items = "pub fn keep_production() {}\n\
            #[cfg(test)] tokio::task_local! { static SEARCH: i32; }\n\
            #[cfg(test)] thread_local! { static THREAD: i32 = const { 0 }; }\n\
            #[cfg(test)] std::thread_local! { static PATH_THREAD: i32 = const { 0 }; }\n\
            #[cfg(test)] some::item_mac! { fn gone_macro_fn() {} }\n\
            #[cfg(test)] spaced :: path :: mac ! { fn gone_spaced_macro_fn() {} }\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), macro_items.to_string())])
            .expect("production item remains after stripping cfg(test) macro invocations");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("keep_production"),
        "production item must remain"
    );
    for removed in [
        "SEARCH",
        "THREAD",
        "PATH_THREAD",
        "gone_macro_fn",
        "gone_spaced_macro_fn",
    ] {
        assert!(
            !text.contains(removed),
            "cfg(test) macro item {removed} must be stripped: {text}"
        );
    }

    let for_testing_macro = "pub fn other() {}\n\
            #[cfg(test)]\n\
            tokio::task_local! {\n\
                static FOR_TESTING_MAC: () = pub fn for_testing() {\n\
                    let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n\
                    Self::with_system_config();\n\
                };\n\
            }\n";
    let tree = write_temp_ladybug_tree(
        "cfg-test-macro-for-testing",
        &[("ladybug.rs", for_testing_macro)],
    );
    let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
        .expect("production module tree readable");
    let result = check_for_testing_uses_small_max_db_size(&production);
    let _ = std::fs::remove_dir_all(&tree);
    assert!(
        !production.contains("for_testing"),
        "cfg(test) macro item must be removed from production source: {production}"
    );
    let error = result.expect_err("cfg(test) macro item must not satisfy the for_testing guard");
    assert!(
        error.contains("for_testing exists"),
        "error must say production for_testing is missing: {error}"
    );

    let fake_wal = format!(
            "pub fn other() {{}}\n#[cfg(test)]\ntokio::task_local! {{\n    static FAKE_WAL: () = {{ {} }};\n}}\n",
            wal_recovery_source_fixture()
        );
    let tree = write_temp_ladybug_tree("cfg-test-macro-wal", &[("ladybug.rs", &fake_wal)]);
    let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
        .expect("production module tree readable");
    let result = check_wal_recovery_source_contract(&production);
    let _ = std::fs::remove_dir_all(&tree);
    assert!(
        !production.contains("Database::new"),
        "cfg(test) macro item must not leak WAL opens into production source: {production}"
    );
    let error = result.expect_err("cfg(test) macro item must not satisfy the WAL census");
    assert!(
        error.contains("the shared opener is defined"),
        "error must say the production opener is missing: {error}"
    );
}
