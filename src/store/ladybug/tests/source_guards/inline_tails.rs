use crate::store::ladybug::tests::source_guards::{
    check_for_testing_uses_small_max_db_size, check_wal_recovery_modules_contract,
    check_wal_recovery_source_contract, production_ladybug_sources, wal_recovery_source_fixture,
};

#[test]
fn attributed_cfg_test_block_tails_stop_before_statement_starting_tokens() {
    let valid_wal = wal_recovery_source_fixture();
    let mut accepted = Vec::new();
    for (label, statement) in [
        (
            "paren open",
            "#[cfg(test)] if true {} (Database::new(path, config));",
        ),
        (
            "bracket open",
            "#[cfg(test)] if true {} [Database::new(path, config)];",
        ),
        (
            "ref open",
            "#[cfg(test)] if true {} &Database::new(path, config);",
        ),
        (
            "double-ref open",
            "#[cfg(test)] if true {} &&Database::new(path, config);",
        ),
        (
            "deref open",
            "#[cfg(test)] if true {} *ptr(Database::new(path, config));",
        ),
        (
            "neg open",
            "#[cfg(test)] if true {} -val(Database::new(path, config));",
        ),
        (
            "closure open",
            "#[cfg(test)] if true {} || Database::new(path, config);",
        ),
        (
            "closure-arg open",
            "#[cfg(test)] if true {} |_| Database::new(path, config);",
        ),
        (
            "block open",
            "#[cfg(test)] {} (Database::new(path, config));",
        ),
        (
            "brace macro open",
            "#[cfg(test)] decoy! {} (Database::new(path, config));",
        ),
    ] {
        let fixture = format!("{valid_wal}\nfn production_extra() {{\n    {statement}\n}}\n");
        let modules = [("ladybug.rs".to_string(), fixture)];
        match check_wal_recovery_modules_contract(&modules) {
            Ok(()) => accepted.push(format!("{label}: accepted")),
            Err(error) if error.contains("every production open") => {}
            Err(error) => accepted.push(format!("{label}: wrong error: {error}")),
        }
    }
    assert!(
        accepted.is_empty(),
        "statement-starting tails must leave the extra open in production: {accepted:?}"
    );
    for (label, statement) in [
        (
            "test block control",
            "#[cfg(test)] if true { let _ = Database::new(path, config); }",
        ),
        (
            "paren macro control",
            "#[cfg(test)] decoy!()(Database::new(path, config));",
        ),
        (
            "method chain control",
            "#[cfg(test)] {}.open(Database::new(path, config));",
        ),
    ] {
        let fixture = format!("{valid_wal}\nfn production_extra() {{\n    {statement}\n}}\n");
        let modules = [("ladybug.rs".to_string(), fixture)];
        check_wal_recovery_modules_contract(&modules)
            .unwrap_or_else(|error| panic!("{label}: control must strip cleanly: {error}"));
    }
}

#[test]
fn raw_ident_cfg_cfg_attr_and_range_tails_are_normalized_and_tightened() {
    let for_testing_body = "pub fn for_testing() {\n    let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n    Self::with_system_config();\n}\n";
    for (label, attr) in [
        ("raw cfg attribute name", "#[r#cfg(test)]"),
        ("raw test predicate", "#[cfg(r#test)]"),
        ("raw all test predicate", "#[cfg(r#all(r#test))]"),
    ] {
        let wal_source = format!(
            "pub fn other() {{}}\n{attr}\n{}",
            wal_recovery_source_fixture()
        );
        let production = production_ladybug_sources(&[("ladybug.rs".to_string(), wal_source)])
            .unwrap_or_else(|error| panic!("{label}: raw test-only cfg must strip: {error}"));
        let text = production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains("Database::new")
                && !text.contains("open_in_mode")
                && !text.contains("r#cfg")
                && !text.contains("r#test"),
            "{label}: raw test-only cfg leaked into production evidence: {text}"
        );
        let error = check_wal_recovery_source_contract(&text)
            .expect_err("raw test-only cfg must not satisfy the WAL guard");
        assert!(
            error.contains("the shared opener is defined"),
            "{label}: error must say production opener is missing: {error}"
        );

        let source = format!("pub fn other() {{}}\n{attr}\n{for_testing_body}");
        let production = production_ladybug_sources(&[("ladybug.rs".to_string(), source)])
            .unwrap_or_else(|error| {
                panic!("{label}: raw test-only cfg on for_testing must strip: {error}")
            });
        let text = production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains("for_testing") && !text.contains("max_db_size"),
            "{label}: raw test-only cfg let for_testing leak into production evidence: {text}"
        );
        let error = check_for_testing_uses_small_max_db_size(&text)
            .expect_err("raw test-only cfg must not satisfy the for_testing guard");
        assert!(
            error.contains("for_testing exists"),
            "{label}: error must say production for_testing is missing: {error}"
        );
    }

    for (label, attr) in [
        ("raw not test predicate", "#[cfg(r#not(r#test))]"),
        (
            "raw cfg_attr attribute name",
            "#[r#cfg_attr(not(test), allow(dead_code))]",
        ),
    ] {
        let source = format!("{attr}\n{for_testing_body}");
        let production = production_ladybug_sources(&[("ladybug.rs".to_string(), source)])
            .unwrap_or_else(|error| panic!("{label}: non-test raw cfg must strip: {error}"));
        let text = production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains("r#")
                && !text.contains("#[cfg")
                && !text.contains("allow")
                && !text.contains("dead_code")
                && !text.contains("not(test)"),
            "{label}: non-test raw cfg attribute tokens leaked: {text}"
        );
        assert!(
            text.contains("for_testing") && text.contains("max_db_size(max_db_size)"),
            "{label}: production for_testing must remain evidence: {text}"
        );
        check_for_testing_uses_small_max_db_size(&text)
            .unwrap_or_else(|error| panic!("{label}: production guard must pass: {error}"));

        let wal_source = format!("{attr}\n{}", wal_recovery_source_fixture());
        let production = production_ladybug_sources(&[("ladybug.rs".to_string(), wal_source)])
            .unwrap_or_else(|error| panic!("{label}: non-test raw cfg on WAL must strip: {error}"));
        let text = production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains("#[cfg") && !text.contains("allow") && !text.contains("dead_code"),
            "{label}: non-test raw cfg on WAL leaked attribute tokens: {text}"
        );
        assert!(
            text.contains("Database::new"),
            "{label}: production WAL opener must remain evidence: {text}"
        );
        check_wal_recovery_source_contract(&text)
            .unwrap_or_else(|error| panic!("{label}: WAL guard must pass: {error}"));
    }

    for (label, attr) in [
        (
            "raw cfg_attr emitted path",
            "#[r#cfg_attr(not(test), path = \"other.rs\")]\n",
        ),
        (
            "raw test predicate cfg_attr",
            "#[cfg_attr(r#test, allow(dead_code))]\n",
        ),
        (
            "raw test predicate cfg_attr path",
            "#[cfg_attr(r#test, path = \"other.rs\")]\n",
        ),
        (
            "missing comma between emitted meta items",
            "#[cfg_attr(not(test), allow(dead_code) cfg(test))]\n",
        ),
    ] {
        let source = format!("{attr}pub fn keep_production() {{}}\n");
        match production_ladybug_sources(&[("ladybug.rs".to_string(), source)]) {
            Err(error) => assert!(
                error.to_ascii_lowercase().contains("cfg"),
                "{label}: fail-closed error must name cfg/cfg_attr: {error}"
            ),
            Ok(production) => panic!(
                "{label}: dangerous or malformed cfg_attr must fail closed, got: {production:?}"
            ),
        }
    }

    let valid_wal = wal_recovery_source_fixture();
    for (label, statement, needle) in [
        (
            "range tail",
            "#[cfg(test)] if true {} ..Database::new(path, config);",
            "..Database::new(path, config);",
        ),
        (
            "inclusive range tail",
            "#[cfg(test)] if true {} ..=Database::new(path, config);",
            "..=Database::new(path, config);",
        ),
    ] {
        let fixture = format!("{valid_wal}\nfn production_extra() {{\n    {statement}\n}}\n");
        let modules = [("ladybug.rs".to_string(), fixture)];
        let production = production_ladybug_sources(&modules)
            .unwrap_or_else(|error| panic!("{label}: range tail must strip cleanly: {error}"));
        let text = production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains(needle),
            "{label}: range statement must remain production evidence: {text}"
        );
        let error = check_wal_recovery_modules_contract(&modules)
            .expect_err("range tail must leave the extra production open visible");
        assert!(
            error.contains("every production open"),
            "{label}: error must name the shared opener invariant: {error}"
        );
    }
}

#[test]
fn attributed_cfg_test_preceding_attributes_do_not_leak_inline_guard_evidence() {
    for (label, source) in [
            (
                "for_testing doc before cfg(test)",
                "#[doc = \"FORBIDDEN_ATTR_LITERAL\"]\n#[cfg(test)]\nconst FAKE: i32 = 0;\npub fn other() {}\n",
            ),
            (
                "for_testing allow and doc before cfg(test)",
                "#[allow(dead_code)]\n#[doc = \"FORBIDDEN_ATTR_LITERAL\"]\n#[cfg(test)]\nconst FAKE: i32 = 0;\npub fn other() {}\n",
            ),
            (
                "for_testing allow code attr before cfg(test)",
                "#[allow(pub fn for_testing() { let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size); Self::with_system_config(); })]\n#[cfg(test)]\nconst FAKE: i32 = 0;\npub fn other() {}\n",
            ),
            (
                "for_testing mixed non-test cfg before cfg(test)",
                "#[cfg(not(test))]\n#[cfg(test)]\nconst FAKE: i32 = 0;\npub fn other() {}\n",
            ),
            (
                "for_testing cfg_attr test mixed chain",
                "#[cfg_attr(test, doc = \"FORBIDDEN_ATTR_LITERAL\")]\nconst FAKE: i32 = 0;\npub fn other() {}\n",
            ),
        ] {
            match production_ladybug_sources(&[("ladybug.rs".to_string(), source.to_string())]) {
                Err(error) => assert!(
                    error.to_ascii_lowercase().contains("cfg"),
                    "{label}: fail-closed error must name cfg: {error}"
                ),
                Ok(production) => {
                    let text = production
                        .iter()
                        .map(|(_, code)| code.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    assert!(
                        !text.contains("FORBIDDEN_ATTR_LITERAL")
                            && !text.contains("dead_code")
                            && !text.contains("max_db_size(max_db_size)")
                            && !text.contains("FAKE")
                            && !text.contains("allow")
                            && !text.contains("cfg_attr")
                            && !text.contains("not(test)")
                            && !text.contains("#[cfg"),
                        "{label}: preceding or mixed attributes leaked: {text}"
                    );
                    let error = check_for_testing_uses_small_max_db_size(&text)
                        .expect_err("preceding attributes must not satisfy for_testing guard");
                    assert!(
                        error.contains("for_testing exists"),
                        "{label}: error must say production for_testing is missing: {error}"
                    );
                }
            }
        }

    let valid_wal = wal_recovery_source_fixture();
    for (label, replacement) in [
            (
                "wal doc before cfg(test)",
                "#[doc = \"FORBIDDEN_ATTR_LITERAL\"]\n    #[cfg(test)]\n    const FAKE: i32 = 0;\n    Ok(missing_open(request)?)",
            ),
            (
                "wal allow Database before cfg(test)",
                "#[allow(Database::new)]\n    #[doc = \"FORBIDDEN_ATTR_LITERAL\"]\n    #[cfg(test)]\n    const FAKE: i32 = 0;\n    Ok(missing_open(request)?)",
            ),
            (
                "wal mixed non-test cfg before cfg(test)",
                "#[cfg(not(test))]\n    #[cfg(test)]\n    const FAKE: i32 = 0;\n    Ok(missing_open(request)?)",
            ),
            (
                "wal cfg_attr test mixed chain",
                "#[cfg_attr(test, doc = \"Database::new\")]\n    const FAKE: i32 = 0;\n    Ok(missing_open(request)?)",
            ),
        ] {
            let attributed_wal = valid_wal.replace(
                "Ok(Database::new(request.local_path, config)?)",
                replacement,
            );
            assert_ne!(attributed_wal, valid_wal);
            match production_ladybug_sources(&[("ladybug.rs".to_string(), attributed_wal)]) {
                Err(error) => assert!(
                    error.to_ascii_lowercase().contains("cfg"),
                    "{label}: fail-closed error must name cfg: {error}"
                ),
                Ok(production) => {
                    let text = production
                        .iter()
                        .map(|(_, code)| code.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    assert!(
                        !text.contains("Database::new")
                            && !text.contains("FORBIDDEN_ATTR_LITERAL")
                            && !text.contains("FAKE")
                            && !text.contains("dead_code")
                            && !text.contains("allow")
                            && !text.contains("cfg_attr")
                            && !text.contains("not(test)")
                            && !text.contains("#[cfg"),
                        "{label}: preceding or mixed attributes leaked: {text}"
                    );
                    let error = check_wal_recovery_source_contract(&text)
                        .expect_err("preceding attributes must not satisfy WAL guard");
                    assert!(
                        error.contains("every production open")
                            && error.contains("inside open_in_mode"),
                        "{label}: error must name the shared-opener invariant: {error}"
                    );
                }
            }
        }

    let positive_for_testing = "#[doc = \"kept production attr\"]\n#[allow(dead_code)]\npub fn for_testing() {\n    let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n    Self::with_system_config();\n}\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), positive_for_testing.to_string())])
            .expect("non-test preceding attributes must remain readable");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("kept production attr")
            && !text.contains("allow")
            && !text.contains("dead_code"),
        "non-test attributes must be stripped from production evidence: {text}"
    );
    assert!(
        text.contains("for_testing") && text.contains("max_db_size(max_db_size)"),
        "attributed production item body must remain evidence: {text}"
    );
    check_for_testing_uses_small_max_db_size(&text)
        .expect("production for_testing with non-test attributes must pass");

    let mixed_positive = "#[cfg(not(test))]\n#[allow(dead_code)]\n#[doc = \"kept mixed attr\"]\npub fn for_testing() {\n    let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n    Self::with_system_config();\n}\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), mixed_positive.to_string())])
            .expect("non-test mixed cfg attribute chain must remain readable");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("kept mixed attr")
            && !text.contains("allow")
            && !text.contains("dead_code")
            && !text.contains("#["),
        "non-test mixed attribute chain must be stripped from production evidence: {text}"
    );
    assert!(
        text.contains("for_testing") && text.contains("max_db_size(max_db_size)"),
        "attributed production item body must remain evidence: {text}"
    );
    check_for_testing_uses_small_max_db_size(&text)
        .expect("production for_testing with non-test cfg chain must pass");

    let wal_positive = format!(
        "#[doc = \"kept wal attr\"]\n#[allow(dead_code)]\n{}",
        valid_wal
    );
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), wal_positive)])
        .expect("non-test WAL attributes must remain readable");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("kept wal attr") && !text.contains("allow") && !text.contains("dead_code"),
        "non-test WAL attributes must be stripped from production evidence: {text}"
    );
    assert!(
        text.contains("open_in_mode"),
        "attributed WAL production item body must remain evidence: {text}"
    );
    check_wal_recovery_source_contract(&text)
        .expect("production WAL with non-test attributes must pass");
}
