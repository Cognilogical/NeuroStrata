use crate::store::ladybug::tests::source_guards::{
    check_for_testing_uses_small_max_db_size, check_wal_recovery_source_contract,
    production_ladybug_sources, wal_recovery_source_fixture,
};

#[test]
fn attributed_cfg_test_statements_do_not_supply_inline_guards() {
    let attributed_for_testing = "pub fn for_testing() {\n\
            #[cfg(test)]\n\
            let _ = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n\
            Self::with_system_config();\n\
        }\n";
    let production = production_ladybug_sources(&[(
        "ladybug.rs".to_string(),
        attributed_for_testing.to_string(),
    )])
    .expect("attributed cfg(test) statement should strip cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("max_db_size(max_db_size)"),
        "attributed cfg(test) let must not leak override tokens: {text}"
    );
    let error = check_for_testing_uses_small_max_db_size(&text)
        .expect_err("attributed cfg(test) let must not satisfy for_testing guard");
    assert!(
        error.contains("max_db_size"),
        "error must name max_db_size: {error}"
    );

    let valid_wal = wal_recovery_source_fixture();
    let attributed_wal = valid_wal.replace(
            "Ok(Database::new(request.local_path, config)?)",
            "#[cfg(test)]\n    let _ = Database::new(request.local_path, config);\n    Ok(missing_open(request)?)",
        );
    assert_ne!(attributed_wal, valid_wal);
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), attributed_wal)])
        .expect("attributed cfg(test) WAL statement should strip cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("Database::new"),
        "attributed cfg(test) let must not leak WAL opens: {text}"
    );
    let error = check_wal_recovery_source_contract(&text)
        .expect_err("attributed cfg(test) let must not satisfy WAL guard");
    assert!(
        error.contains("every production open"),
        "error must name the shared-opener invariant: {error}"
    );
    assert!(
        error.contains("inside open_in_mode"),
        "error must show the opener has no real open: {error}"
    );

    let production_for_testing =
        attributed_for_testing.replace("#[cfg(test)]", "#[cfg(not(test))]");
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), production_for_testing)])
            .expect("non-test attributed statement should remain readable");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("max_db_size(max_db_size)"),
        "non-test attributed statement must remain production code: {text}"
    );
    check_for_testing_uses_small_max_db_size(&text)
        .expect("non-test attributed statement must satisfy for_testing guard");

    let production_wal = valid_wal.replace(
            "Ok(Database::new(request.local_path, config)?)",
            "#[cfg(not(test))]\n    let _ = Database::new(request.local_path, config);\n    Ok(missing_open(request)?)",
        );
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), production_wal)])
        .expect("non-test attributed WAL statement should remain readable");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("Database::new"),
        "non-test attributed statement must remain production WAL evidence: {text}"
    );
    check_wal_recovery_source_contract(&text)
        .expect("non-test attributed statement must stay production WAL evidence");
}

#[test]
fn attributed_cfg_test_expression_statements_do_not_supply_inline_guards() {
    for (label, statement) in [
            (
                "assignment",
                "x = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);",
            ),
            (
                "punctuation",
                "&SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);",
            ),
        ] {
            let source = format!(
                "pub fn for_testing() {{\n\
                 #[cfg(test)]\n\
                 {statement}\n\
                 Self::with_system_config();\n\
                 }}\n"
            );
            let production = production_ladybug_sources(&[("ladybug.rs".to_string(), source)])
                .unwrap_or_else(|error| {
                    panic!("{label}: attributed cfg(test) statement should strip cleanly: {error}")
                });
            let text = production
                .iter()
                .map(|(_, code)| code.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                !text.contains("max_db_size(max_db_size)"),
                "{label}: attributed cfg(test) statement must not leak override tokens: {text}"
            );
            let error = check_for_testing_uses_small_max_db_size(&text).expect_err(&format!(
                "{label}: attributed cfg(test) statement must not satisfy for_testing guard"
            ));
            assert!(
                error.contains("max_db_size"),
                "{label}: error must name max_db_size: {error}"
            );
        }

    let literal_source = "pub fn keep_production() {}\n#[cfg(test)]\n\"FORBIDDEN_LITERAL max_db_size(max_db_size)\";\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), literal_source.to_string())])
            .expect("literal attributed statement should strip cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("FORBIDDEN_LITERAL"),
        "literal-led attributed cfg(test) statement must be stripped: {text}"
    );

    let balanced_source = "pub fn for_testing() {\n\
            Self::with_system_config();\n\
        }\n\
        #[cfg(test)]\n\
        if flag == \"{\" {\n\
        } else if other == \"{}\" {\n\
            let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n\
        } else {\n\
        }\n\
        pub fn keep_production() {\n\
            let _ = \"MARKER\";\n\
        }\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), balanced_source.to_string())])
            .expect("balanced-brace string condition should strip cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("max_db_size(max_db_size)"),
        "balanced-brace string condition must not leak condition/body: {text}"
    );
    let error = check_for_testing_uses_small_max_db_size(&text)
        .expect_err("balanced-brace string condition must not satisfy for_testing guard");
    assert!(
        error.contains("max_db_size"),
        "error must name max_db_size: {error}"
    );

    let valid_wal = wal_recovery_source_fixture();
    for (label, statement) in [
        (
            "assignment",
            "x = Database::new(request.local_path, config);",
        ),
        ("punctuation", "&Database::new(request.local_path, config);"),
    ] {
        let attributed_wal = valid_wal.replace(
            "Ok(Database::new(request.local_path, config)?)",
            &format!("#[cfg(test)]\n    {statement}\n    Ok(missing_open(request)?)"),
        );
        assert_ne!(attributed_wal, valid_wal);
        let production = production_ladybug_sources(&[("ladybug.rs".to_string(), attributed_wal)])
            .unwrap_or_else(|error| {
                panic!("{label}: attributed cfg(test) WAL statement should strip cleanly: {error}")
            });
        let text = production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains("Database::new"),
            "{label}: attributed cfg(test) statement must not leak WAL opens: {text}"
        );
        let error = check_wal_recovery_source_contract(&text).expect_err(&format!(
            "{label}: attributed cfg(test) statement must not satisfy WAL guard"
        ));
        assert!(
            error.contains("every production open"),
            "{label}: error must name the shared-opener invariant: {error}"
        );
        assert!(
            error.contains("inside open_in_mode"),
            "{label}: error must show the opener has no real open: {error}"
        );
    }

    let balanced_wal = valid_wal.replace(
            "Ok(Database::new(request.local_path, config)?)",
            "#[cfg(test)]\n    if flag == \"{\" {\n    } else if other == \"{}\" {\n        let _ = Database::new(request.local_path, config);\n    } else {\n    }\n    Ok(missing_open(request)?)",
        );
    assert_ne!(balanced_wal, valid_wal);
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), balanced_wal)])
        .expect("balanced-brace string WAL condition should strip cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("Database::new"),
        "balanced-brace string condition must not leak WAL body: {text}"
    );
    let error = check_wal_recovery_source_contract(&text)
        .expect_err("balanced-brace string condition must not satisfy WAL guard");
    assert!(
        error.contains("every production open"),
        "error must name the shared-opener invariant: {error}"
    );
    assert!(
        error.contains("inside open_in_mode"),
        "error must show the opener has no real open: {error}"
    );

    let production_for_testing = "pub fn for_testing() {\n\
            #[cfg(not(test))]\n\
            x = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n\
            Self::with_system_config();\n\
        }\n";
    let production = production_ladybug_sources(&[(
        "ladybug.rs".to_string(),
        production_for_testing.to_string(),
    )])
    .expect("non-test attributed assignment should remain readable");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("max_db_size(max_db_size)"),
        "non-test attributed assignment must remain production code: {text}"
    );
    check_for_testing_uses_small_max_db_size(&text)
        .expect("non-test attributed assignment must satisfy for_testing guard");

    let production_wal = valid_wal.replace(
            "Ok(Database::new(request.local_path, config)?)",
            "#[cfg(not(test))]\n    x = Database::new(request.local_path, config);\n    Ok(missing_open(request)?)",
        );
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), production_wal)])
        .expect("non-test attributed WAL assignment should remain readable");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("Database::new"),
        "non-test attributed assignment must remain production WAL evidence: {text}"
    );
    check_wal_recovery_source_contract(&text)
        .expect("non-test attributed assignment must stay production WAL evidence");
}

#[test]
fn attributed_cfg_test_generics_and_block_expressions_do_not_supply_inline_guards() {
    let generic_fields = "struct Holder {\n\
            #[cfg(test)]\n\
            field: HashMap<String, Vec<(fn forged() -> usize, u16)>>,\n\
            production: HashMap<u8, u16>,\n\
        }\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), generic_fields.to_string())])
            .expect("generic field fixture should strip cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("forged") && !text.contains("String"),
        "generic field remainder leaked into production: {text}"
    );
    assert!(
        text.contains("production") && text.contains("u16"),
        "production generic field after test field must remain: {text}"
    );

    let non_test_field = "struct Holder {\n\
            #[cfg(not(test))]\n\
            field: HashMap<String, usize>,\n\
        }\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), non_test_field.to_string())])
            .expect("non-test generic field fixture should remain readable");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("HashMap") && text.contains("usize"),
        "non-test generic field must remain production: {text}"
    );

    let turbofish_for_testing = "pub fn for_testing() {\n\
            #[cfg(test)]\n\
            x = foo::<Vec<HashMap<u8, u16>>, { SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size); 1 }>();\n\
            Self::with_system_config();\n\
        }\n";
    let production = production_ladybug_sources(&[(
        "ladybug.rs".to_string(),
        turbofish_for_testing.to_string(),
    )])
    .expect("turbofish for_testing statement should strip cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("max_db_size(max_db_size)"),
        "turbofish assignment must not leak override tokens: {text}"
    );
    let error = check_for_testing_uses_small_max_db_size(&text)
        .expect_err("turbofish assignment must not satisfy for_testing guard");
    assert!(
        error.contains("max_db_size"),
        "error must name max_db_size: {error}"
    );

    for (label, statement) in [
            (
                "block method chain",
                "{}.max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);",
            ),
            (
                "block operator chain",
                "{ 0 } + { SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size); 0 };",
            ),
            (
                "block cast chain",
                "{ 0 } as usize + SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);",
            ),
            (
                "control operator chain",
                "if flag { 0 } else { 1 } + { SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size); 0 };",
            ),
            (
                "control cast chain",
                "if flag { 0 } else { 1 } as usize + SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);",
            ),
        ] {
            let source = format!(
                "pub fn for_testing() {{\n    #[cfg(test)]\n    {statement}\n    Self::with_system_config();\n}}\n"
            );
            let production = production_ladybug_sources(&[("ladybug.rs".to_string(), source)])
                .unwrap_or_else(|error| panic!("{label}: statement should strip cleanly: {error}"));
            let text = production
                .iter()
                .map(|(_, code)| code.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                !text.contains("max_db_size(max_db_size)"),
                "{label}: expression must not leak override tokens: {text}"
            );
            let error = check_for_testing_uses_small_max_db_size(&text)
                .expect_err(&format!("{label}: expression must not satisfy for_testing guard"));
            assert!(
                error.contains("max_db_size"),
                "{label}: error must name max_db_size: {error}"
            );
        }

    let valid_wal = wal_recovery_source_fixture();
    let wal_turbofish = valid_wal.replace(
            "Ok(Database::new(request.local_path, config)?)",
            "#[cfg(test)]\n    x = foo::<Vec<HashMap<u8, u16>>, { Database::new(request.local_path, config); 1 }>();\n    Ok(missing_open(request)?)",
        );
    assert_ne!(wal_turbofish, valid_wal);
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), wal_turbofish)])
        .expect("turbofish WAL statement should strip cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("Database::new"),
        "turbofish assignment must not leak WAL opens: {text}"
    );
    let error = check_wal_recovery_source_contract(&text)
        .expect_err("turbofish assignment must not satisfy WAL guard");
    assert!(
        error.contains("every production open") && error.contains("inside open_in_mode"),
        "error must name the shared-opener invariant: {error}"
    );

    for (label, statement) in [
        (
            "wal block method chain",
            "{}.open(Database::new(request.local_path, config));",
        ),
        (
            "wal block operator chain",
            "{ 0 } + { Database::new(request.local_path, config); 0 };",
        ),
        (
            "wal control operator chain",
            "if flag { 0 } else { 1 } as usize + { Database::new(request.local_path, config); 0 };",
        ),
    ] {
        let attributed_wal = valid_wal.replace(
            "Ok(Database::new(request.local_path, config)?)",
            &format!("#[cfg(test)]\n    {statement}\n    Ok(missing_open(request)?)"),
        );
        assert_ne!(attributed_wal, valid_wal);
        let production = production_ladybug_sources(&[("ladybug.rs".to_string(), attributed_wal)])
            .unwrap_or_else(|error| panic!("{label}: statement should strip cleanly: {error}"));
        let text = production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains("Database::new"),
            "{label}: expression must not leak WAL opens: {text}"
        );
        let error = check_wal_recovery_source_contract(&text)
            .expect_err(&format!("{label}: expression must not satisfy WAL guard"));
        assert!(
            error.contains("every production open") && error.contains("inside open_in_mode"),
            "{label}: error must name the shared-opener invariant: {error}"
        );
    }

    for (label, source) in [
            (
                "block-led missing terminator",
                "pub fn for_testing() {\n    #[cfg(test)]\n    {}.method(1) let x = 1;\n    Self::with_system_config();\n}\n",
            ),
            (
                "control missing terminator",
                "pub fn for_testing() {\n    #[cfg(test)]\n    if flag { } + 1 let x = 1;\n    Self::with_system_config();\n}\n",
            ),
            (
                "block-led EOF",
                "pub fn for_testing() {\n    #[cfg(test)]\n    {}.method(1)\n",
            ),
        ] {
            let error = production_ladybug_sources(&[(
                "ladybug.rs".to_string(),
                source.to_string(),
            )])
            .expect_err(&format!("{label}: missing terminator must fail closed"));
            assert!(
                error.to_ascii_lowercase().contains("cfg(test)"),
                "{label}: error must name cfg(test): {error}"
            );
        }
    let wal_missing = valid_wal.replace(
            "Ok(Database::new(request.local_path, config)?)",
            "#[cfg(test)]\n    {}.method(1) let x = 1;\n    Ok(Database::new(request.local_path, config)?)",
        );
    let error = production_ladybug_sources(&[("ladybug.rs".to_string(), wal_missing)])
        .expect_err("WAL block-led missing terminator must fail closed");
    assert!(
        error.to_ascii_lowercase().contains("cfg(test)"),
        "WAL missing terminator error must name cfg(test): {error}"
    );

    let production_turbofish = "pub fn for_testing() {\n\
            #[cfg(not(test))]\n\
            x = foo::<Vec<HashMap<u8, u16>>, { SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size); 1 }>();\n\
            Self::with_system_config();\n\
        }\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), production_turbofish.to_string())])
            .expect("non-test turbofish assignment should remain readable");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("max_db_size(max_db_size)") && text.contains(">"),
        "non-test turbofish assignment must remain production code: {text}"
    );
    check_for_testing_uses_small_max_db_size(&text)
        .expect("non-test turbofish assignment must satisfy for_testing guard");
}
