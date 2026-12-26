use crate::store::ladybug::tests::source_guards::{
    check_for_testing_uses_small_max_db_size, check_wal_recovery_source_contract,
    production_ladybug_sources, wal_recovery_source_fixture,
};

#[test]
fn attributed_cfg_test_generic_cast_statements_fail_closed_without_leaking_inline_guard_evidence() {
    let needles = "{ SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size); 1 }";
    for (label, expression) in [
        (
            "parenthesized cast",
            format!("(ptr) as *const Foo<u8, {needles}>;"),
        ),
        (
            "reference cast",
            format!("&ptr as *const Foo<u8, {needles}>;"),
        ),
        (
            "literal cast",
            format!("\"literal\" as *const Foo<u8, {needles}>;"),
        ),
        ("call cast", format!("foo() as *const Foo<u8, {needles}>;")),
        (
            "method cast",
            format!("ptr.method() as *const Foo<u8, {needles}>;"),
        ),
        (
            "closure generic return",
            format!("|x| -> Foo<u8, {needles}> {{ x }};"),
        ),
    ] {
        let source = format!(
                "pub fn for_testing() {{\n    #[cfg(test)]\n    {expression}\n    Self::with_system_config();\n}}\n"
            );
        match production_ladybug_sources(&[("ladybug.rs".to_string(), source.clone())]) {
            Err(error) => assert!(
                error.to_ascii_lowercase().contains("cfg(test)"),
                "{label}: fail-closed error must name cfg(test): {error}"
            ),
            Ok(production) => {
                let text = production
                    .iter()
                    .map(|(_, code)| code.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(
                    !text.contains("max_db_size(max_db_size)")
                        && !text.contains("buffer_pool_size(buffer_pool_size)"),
                    "{label}: generic cast/expression body leaked override tokens: {text}"
                );
                let error = check_for_testing_uses_small_max_db_size(&text)
                    .expect_err("generic cast type must not satisfy for_testing guard");
                assert!(
                    error.contains("max_db_size"),
                    "{label}: error must name max_db_size: {error}"
                );
            }
        }
    }

    let valid_wal = wal_recovery_source_fixture();
    let wal_needles = "{ Database::new(request.local_path, config); 1 }";
    for (label, expression) in [
        (
            "wal parenthesized cast",
            format!("(ptr) as *const Foo<u8, {wal_needles}>;"),
        ),
        (
            "wal reference cast",
            format!("&ptr as *const Foo<u8, {wal_needles}>;"),
        ),
        (
            "wal literal cast",
            format!("\"literal\" as *const Foo<u8, {wal_needles}>;"),
        ),
        (
            "wal call cast",
            format!("foo() as *const Foo<u8, {wal_needles}>;"),
        ),
        (
            "wal method cast",
            format!("ptr.method() as *const Foo<u8, {wal_needles}>;"),
        ),
        (
            "wal closure generic return",
            format!("|x| -> Foo<u8, {wal_needles}> {{ x }};"),
        ),
    ] {
        let attributed_wal = valid_wal.replace(
            "Ok(Database::new(request.local_path, config)?)",
            &format!("#[cfg(test)]\n    {expression}\n    Ok(missing_open(request)?)"),
        );
        assert_ne!(attributed_wal, valid_wal);
        match production_ladybug_sources(&[("ladybug.rs".to_string(), attributed_wal)]) {
            Err(error) => assert!(
                error.to_ascii_lowercase().contains("cfg(test)"),
                "{label}: fail-closed error must name cfg(test): {error}"
            ),
            Ok(production) => {
                let text = production
                    .iter()
                    .map(|(_, code)| code.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(
                    !text.contains("Database::new"),
                    "{label}: generic cast/expression body leaked WAL opens: {text}"
                );
                let error = check_wal_recovery_source_contract(&text)
                    .expect_err("generic cast type must not satisfy WAL guard");
                assert!(
                    error.contains("every production open"),
                    "{label}: error must name the shared-opener invariant: {error}"
                );
            }
        }
    }

    let non_test = format!(
            "pub fn for_testing() {{\n    #[cfg(not(test))]\n    (ptr) as *const Foo<u8, {needles}>;\n    Self::with_system_config();\n}}\n"
        );
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), non_test)])
        .expect("non-test cast must remain readable production");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("max_db_size(max_db_size)") && text.contains("as"),
        "non-test cast expression must remain production: {text}"
    );
    check_for_testing_uses_small_max_db_size(&text)
        .expect("non-test cast expression must not fail the for_testing guard");

    let non_test_wal = valid_wal.replace(
            "Ok(Database::new(request.local_path, config)?)",
            &format!("#[cfg(not(test))]\n    (ptr) as *const Foo<u8, {wal_needles}>;\n    Ok(missing_open(request)?)"),
        );
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), non_test_wal)])
        .expect("non-test WAL cast must remain readable production");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("Database::new") && text.contains("as"),
        "non-test WAL cast expression must remain production: {text}"
    );
    check_wal_recovery_source_contract(&text)
        .expect("non-test WAL cast expression must not fail the WAL guard");
}

#[test]
fn attributed_cfg_test_macro_tail_expressions_do_not_supply_inline_guard_evidence() {
    for (label, statement) in [
            (
                "for_testing brace method chain",
                "mac! {}.max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);",
            ),
            (
                "for_testing brace operator chain",
                "mac! {} + { SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size); 0 };",
            ),
            (
                "for_testing paren method chain",
                "mac!(1).method(SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size));",
            ),
            (
                "for_testing paren operator chain",
                "mac!(1) + SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);",
            ),
            (
                "for_testing bracket method chain",
                "mac![1].method(SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size));",
            ),
            (
                "for_testing bracket operator chain",
                "mac![1] + SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);",
            ),
        ] {
            let source = format!(
                "pub fn for_testing() {{\n    #[cfg(test)]\n    {statement}\n    Self::with_system_config();\n}}\n"
            );
            match production_ladybug_sources(&[("ladybug.rs".to_string(), source)]) {
                Err(error) => assert!(
                    error.to_ascii_lowercase().contains("cfg(test)"),
                    "{label}: fail-closed error must name cfg(test): {error}"
                ),
                Ok(production) => {
                    let text = production
                        .iter()
                        .map(|(_, code)| code.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    assert!(
                        !text.contains("max_db_size(max_db_size)")
                            && !text.contains("buffer_pool_size(buffer_pool_size)"),
                        "{label}: macro tail leaked override tokens: {text}"
                    );
                    let error = check_for_testing_uses_small_max_db_size(&text)
                        .expect_err("macro tail must not satisfy for_testing guard");
                    assert!(
                        error.contains("max_db_size"),
                        "{label}: error must name max_db_size: {error}"
                    );
                }
            }
        }

    let valid_wal = wal_recovery_source_fixture();
    for (label, statement) in [
        (
            "wal brace method chain",
            "mac! {}.open(Database::new(request.local_path, config));",
        ),
        (
            "wal brace operator chain",
            "mac! {} + { Database::new(request.local_path, config); 0 };",
        ),
        (
            "wal paren method chain",
            "mac!(1).method(Database::new(request.local_path, config));",
        ),
        (
            "wal paren operator chain",
            "mac!(1) + Database::new(request.local_path, config);",
        ),
        (
            "wal bracket method chain",
            "mac![1].method(Database::new(request.local_path, config));",
        ),
        (
            "wal bracket operator chain",
            "mac![1] + Database::new(request.local_path, config);",
        ),
    ] {
        let attributed_wal = valid_wal.replace(
            "Ok(Database::new(request.local_path, config)?)",
            &format!("#[cfg(test)]\n    {statement}\n    Ok(missing_open(request)?)"),
        );
        assert_ne!(attributed_wal, valid_wal);
        match production_ladybug_sources(&[("ladybug.rs".to_string(), attributed_wal)]) {
            Err(error) => assert!(
                error.to_ascii_lowercase().contains("cfg(test)"),
                "{label}: fail-closed error must name cfg(test): {error}"
            ),
            Ok(production) => {
                let text = production
                    .iter()
                    .map(|(_, code)| code.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(
                    !text.contains("Database::new"),
                    "{label}: macro tail leaked WAL opens: {text}"
                );
                let error = check_wal_recovery_source_contract(&text)
                    .expect_err("macro tail must not satisfy WAL guard");
                assert!(
                    error.contains("every production open")
                        && error.contains("inside open_in_mode"),
                    "{label}: error must name the shared-opener invariant: {error}"
                );
            }
        }
    }

    for (label, source) in [
            (
                "for_testing brace macro method missing terminator",
                "pub fn for_testing() {\n    #[cfg(test)]\n    mac! {}.method(1) let x = 1;\n    Self::with_system_config();\n}\n",
            ),
            (
                "for_testing brace macro operator missing terminator",
                "pub fn for_testing() {\n    #[cfg(test)]\n    mac! {} + 1 let x = 1;\n    Self::with_system_config();\n}\n",
            ),
        ] {
            let error =
                production_ladybug_sources(&[("ladybug.rs".to_string(), source.to_string())])
                    .expect_err(&format!("{label}: missing terminator must fail closed"));
            assert!(
                error.to_ascii_lowercase().contains("cfg(test)"),
                "{label}: error must name cfg(test): {error}"
            );
        }
    let wal_missing = valid_wal.replace(
        "Ok(Database::new(request.local_path, config)?)",
        "#[cfg(test)]\n    mac! {}.method(1) let x = 1;\n    Ok(missing_open(request)?)",
    );
    let error = production_ladybug_sources(&[("ladybug.rs".to_string(), wal_missing)])
        .expect_err("WAL brace macro missing terminator must fail closed");
    assert!(
        error.to_ascii_lowercase().contains("cfg(test)"),
        "WAL macro missing terminator error must name cfg(test): {error}"
    );

    let positive = "#[cfg(test)]\ntokio::task_local! { static MAC_TAIL_ITEM: i32; }\n#[cfg(test)]\nparen_mac!(MAC_TAIL_PAREN);\n#[cfg(test)]\nbracket_mac![MAC_TAIL_BRACKET];\npub fn for_testing() {\n    let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n    Self::with_system_config();\n}\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), positive.to_string())])
            .expect("valid macro positives must strip");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("MAC_TAIL")
            && !text.contains("paren_mac")
            && !text.contains("bracket_mac")
            && !text.contains("task_local"),
        "valid macro invocations must be stripped: {text}"
    );
    check_for_testing_uses_small_max_db_size(&text)
        .expect("production for_testing must remain after stripping valid macros");

    let wal_positive = format!(
        "#[cfg(test)]\nmacros! {{ static WAL_MACRO_TAIL: i32 = 0; }}\n{}",
        valid_wal
    );
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), wal_positive)])
        .expect("valid WAL macro positive must strip");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("WAL_MACRO_TAIL"),
        "valid WAL macro invocation must be stripped: {text}"
    );
    check_wal_recovery_source_contract(&text)
        .expect("production WAL must remain after stripping valid macro");
}
