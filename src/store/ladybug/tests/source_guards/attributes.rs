use crate::store::ladybug::tests::source_guards::{
    check_for_testing_uses_small_max_db_size, check_wal_recovery_source_contract,
    production_ladybug_sources, wal_recovery_source_fixture,
};

#[test]
fn benign_non_test_cfg_attr_strips_attribute_and_retains_inline_guard_evidence() {
    let for_testing_body = "pub fn for_testing() {\n    let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n    Self::with_system_config();\n}\n";
    for (label, attr) in [
        ("single allow", "#[cfg_attr(not(test), allow(dead_code))]\n"),
        (
            "multiple benign emitted attributes",
            "#[cfg_attr(not(test), allow(dead_code), must_use)]\n",
        ),
        (
            "all not(test) unix predicate",
            "#[cfg_attr(all(not(test), unix), allow(dead_code))]\n",
        ),
    ] {
        let source = format!("{attr}{for_testing_body}");
        let production = production_ladybug_sources(&[("ladybug.rs".to_string(), source)])
            .unwrap_or_else(|error| {
                panic!("{label}: benign non-test cfg_attr must strip: {error}")
            });
        let text = production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains("cfg_attr")
                && !text.contains("allow")
                && !text.contains("dead_code")
                && !text.contains("must_use")
                && !text.contains("not(test)")
                && !text.contains("unix"),
            "{label}: benign cfg_attr attribute tokens leaked into production evidence: {text}"
        );
        assert!(
            text.contains("for_testing") && text.contains("max_db_size(max_db_size)"),
            "{label}: production item after benign cfg_attr must remain evidence: {text}"
        );
        check_for_testing_uses_small_max_db_size(&text).unwrap_or_else(|error| {
            panic!("{label}: production for_testing after benign cfg_attr must pass: {error}")
        });
    }

    let upstream_pattern = "#[cfg_attr(not(test), allow(dead_code))]\npub fn is_legacy_exact_only_vault_row(metadata: &serde_json::Value) -> bool {\n    metadata.is_null()\n}\n#[cfg_attr(not(test), allow(dead_code))]\npub(crate) const VAULT_IMPORTER_AGENT: &str = \"NeuroStrata-VaultLD\";\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), upstream_pattern.to_string())])
            .expect("upstream benign non-test cfg_attr pattern must strip cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("cfg_attr")
            && !text.contains("allow")
            && !text.contains("dead_code")
            && !text.contains("not(test)"),
        "upstream benign cfg_attr tokens leaked into production evidence: {text}"
    );
    assert!(
        text.contains("is_legacy_exact_only_vault_row")
            && text.contains("VAULT_IMPORTER_AGENT")
            && text.contains("\"NeuroStrata-VaultLD\""),
        "production items after benign cfg_attr must remain evidence: {text}"
    );

    let inner_source = format!("#![cfg_attr(not(test), allow(dead_code))]\n{for_testing_body}");
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), inner_source)])
        .expect("inner benign non-test cfg_attr must strip cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("cfg_attr")
            && !text.contains("dead_code")
            && !text.contains("allow")
            && !text.contains("#!["),
        "inner benign cfg_attr tokens leaked into production evidence: {text}"
    );
    assert!(
        text.contains("for_testing") && text.contains("max_db_size(max_db_size)"),
        "production item after inner benign cfg_attr must remain evidence: {text}"
    );
    check_for_testing_uses_small_max_db_size(&text)
        .expect("production for_testing after inner benign cfg_attr must pass");

    let valid_wal = wal_recovery_source_fixture();
    let wal_positive = format!("#[cfg_attr(not(test), allow(dead_code))]\n{valid_wal}");
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), wal_positive)])
        .expect("benign non-test cfg_attr on WAL opener must strip cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("cfg_attr") && !text.contains("allow") && !text.contains("dead_code"),
        "benign WAL cfg_attr tokens leaked into production evidence: {text}"
    );
    assert!(
        text.contains("open_in_mode"),
        "production WAL opener after benign cfg_attr must remain evidence: {text}"
    );
    check_wal_recovery_source_contract(&text)
        .expect("production WAL with benign cfg_attr must pass");

    let doc_needle_wal = valid_wal.replace(
            "Ok(Database::new(request.local_path, config)?)",
            "#[cfg_attr(not(test), doc = \"Database::new\")]\n    const DOC: i32 = 0;\n    Ok(missing_open(request)?)",
        );
    assert_ne!(doc_needle_wal, valid_wal);
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), doc_needle_wal)])
        .expect("benign doc cfg_attr in WAL fixture must strip cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("Database::new")
            && !text.contains("cfg_attr")
            && !text.contains("doc =")
            && text.contains("DOC"),
        "benign cfg_attr doc needle must not leak evidence but item must remain: {text}"
    );
    let error = check_wal_recovery_source_contract(&text)
        .expect_err("benign cfg_attr doc needle must not satisfy WAL guard");
    assert!(
        error.contains("every production open") && error.contains("inside open_in_mode"),
        "error must name shared-opener invariant: {error}"
    );
}

#[test]
fn dangerous_or_malformed_cfg_attr_containing_test_fails_closed() {
    for (label, attr) in [
        ("test predicate", "#[cfg_attr(test, allow(dead_code))]\n"),
        (
            "all test predicate",
            "#[cfg_attr(all(test, unix), allow(dead_code))]\n",
        ),
        ("emitted cfg", "#[cfg_attr(not(test), cfg(any()))]\n"),
        (
            "second emitted cfg",
            "#[cfg_attr(not(test), allow(dead_code), cfg(test))]\n",
        ),
        (
            "qualified emitted cfg",
            "#[cfg_attr(not(test), core::prelude::v1::cfg(any()))]\n",
        ),
        (
            "nested cfg_attr",
            "#[cfg_attr(not(test), cfg_attr(all(), allow(dead_code)))]\n",
        ),
        (
            "emitted path",
            "#[cfg_attr(not(test), path = \"other.rs\")]\n",
        ),
        (
            "all predicate emitted cfg",
            "#[cfg_attr(all(), cfg(test))]\n",
        ),
        ("missing comma", "#[cfg_attr(not(test))]\n"),
        ("non-ident emitted", "#[cfg_attr(not(test), 123)]\n"),
        ("raw cfg segment", "#[cfg_attr(not(test), r#cfg(any()))]\n"),
        (
            "inner test predicate",
            "#![cfg_attr(test, allow(dead_code))]\n",
        ),
    ] {
        let source = format!("{attr}pub fn keep_production() {{}}\n");
        match production_ladybug_sources(&[("ladybug.rs".to_string(), source)]) {
            Err(error) => {
                let lowered = error.to_ascii_lowercase();
                assert!(
                    lowered.contains("cfg_attr") || lowered.contains("cfg"),
                    "{label}: fail-closed error must name cfg/cfg_attr: {error}"
                );
            }
            Ok(production) => {
                panic!("{label}: dangerous cfg_attr must fail closed, got: {production:?}")
            }
        }
    }
}

#[test]
fn non_test_attribute_evidence_does_not_supply_inline_guard_evidence() {
    let custom_for_testing = "pub fn for_testing() {\n    #[allow(.max_db_size(max_db_size), .buffer_pool_size(buffer_pool_size))]\n    const DOC: i32 = 0;\n    Self::with_system_config();\n}\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), custom_for_testing.to_string())])
            .expect("non-test attribute fixture should strip cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains(".max_db_size(max_db_size)")
            && !text.contains(".buffer_pool_size(buffer_pool_size)")
            && !text.contains("allow")
            && text.contains("DOC"),
        "non-test attribute tokens must not leak but item must remain: {text}"
    );
    let error = check_for_testing_uses_small_max_db_size(&text)
        .expect_err("attribute-only overrides must not satisfy for_testing guard");
    assert!(
        error.contains("max_db_size"),
        "error must name max_db_size: {error}"
    );

    let doc_for_testing = "pub fn for_testing() {\n    #[doc = \"SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size)\"]\n    const DOC: i32 = 0;\n    Self::with_system_config();\n}\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), doc_for_testing.to_string())])
            .expect("non-test doc attribute fixture should strip cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("max_db_size(max_db_size)")
            && !text.contains("buffer_pool_size(buffer_pool_size)")
            && text.contains("DOC"),
        "non-test doc attribute needles must not leak but item must remain: {text}"
    );
    let error = check_for_testing_uses_small_max_db_size(&text)
        .expect_err("attribute-only doc needles must not satisfy for_testing guard");
    assert!(
        error.contains("max_db_size"),
        "error must name max_db_size: {error}"
    );

    let valid_wal = wal_recovery_source_fixture();
    for (label, replacement) in [
        (
            "custom WAL attribute",
            "#[allow(Database::new)]\n    const DOC: i32 = 0;\n    Ok(missing_open(request)?)",
        ),
        (
            "doc WAL attribute",
            "#[doc = \"Database::new\"]\n    const DOC: i32 = 0;\n    Ok(missing_open(request)?)",
        ),
    ] {
        let attributed_wal = valid_wal.replace(
            "Ok(Database::new(request.local_path, config)?)",
            replacement,
        );
        assert_ne!(attributed_wal, valid_wal);
        let production = production_ladybug_sources(&[("ladybug.rs".to_string(), attributed_wal)])
            .unwrap_or_else(|error| panic!("{label}: fixture should strip: {error}"));
        let text = production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains("Database::new") && !text.contains("allow") && text.contains("DOC"),
            "{label}: non-test attribute tokens must not leak but item must remain: {text}"
        );
        let error = check_wal_recovery_source_contract(&text)
            .expect_err("attribute-only WAL opens must not satisfy WAL guard");
        assert!(
            error.contains("every production open") && error.contains("inside open_in_mode"),
            "{label}: error must name shared-opener invariant: {error}"
        );
    }

    let positive_for_testing = "#[doc = \"kept production attr\"]\n#[allow(dead_code)]\npub fn for_testing() {\n    let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n    Self::with_system_config();\n}\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), positive_for_testing.to_string())])
            .expect("positive attributed production fixture should strip cleanly");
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
        .expect("attributed production for_testing item body must pass");

    let wal_positive = format!(
        "#[doc = \"kept wal attr\"]\n#[allow(dead_code)]\n{}",
        valid_wal
    );
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), wal_positive)])
        .expect("positive attributed WAL fixture should strip cleanly");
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
        .expect("attributed production WAL item body must pass");
}
