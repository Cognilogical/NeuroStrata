use crate::store::ladybug::tests::source_guards::{
    check_for_testing_uses_small_max_db_size, check_wal_recovery_source_contract,
    production_ladybug_sources, wal_recovery_source_fixture,
};

#[test]
fn inner_attribute_evidence_does_not_supply_inline_guard_evidence() {
    let inner_for_testing = "#![allow(pub fn for_testing() { let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size); Self::with_system_config(); })]\npub fn other() {}\n";
    match production_ladybug_sources(&[("ladybug.rs".to_string(), inner_for_testing.to_string())]) {
        Err(error) => assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "inner attribute fail-closed error must name cfg(test): {error}"
        ),
        Ok(production) => {
            let text = production
                .iter()
                .map(|(_, code)| code.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                !text.contains("max_db_size")
                    && !text.contains("for_testing")
                    && !text.contains("allow")
                    && text.contains("other"),
                "inner attribute tokens must not leak but production item must remain: {text}"
            );
            let error = check_for_testing_uses_small_max_db_size(&text)
                .expect_err("inner attribute code must not satisfy for_testing guard");
            assert!(
                error.contains("for_testing exists"),
                "error must say production for_testing is missing: {error}"
            );
        }
    }

    let inner_doc = "#![doc = \"SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size)\"]\npub fn other() {}\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), inner_doc.to_string())])
            .expect("inner doc fixture strips cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("max_db_size") && text.contains("other"),
        "inner doc attribute needles leaked into production: {text}"
    );
    let error = check_for_testing_uses_small_max_db_size(&text)
        .expect_err("inner doc needles must not satisfy for_testing guard");
    assert!(
        error.contains("for_testing exists"),
        "error must say production for_testing is missing: {error}"
    );

    let inner_body = "pub fn for_testing() {\n    #![allow(.max_db_size(max_db_size), .buffer_pool_size(buffer_pool_size))]\n    const DOC: i32 = 0;\n    Self::with_system_config();\n}\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), inner_body.to_string())])
            .expect("inner body attribute fixture strips cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains(".max_db_size(max_db_size)")
            && !text.contains(".buffer_pool_size(buffer_pool_size)")
            && text.contains("DOC"),
        "inner body attribute override tokens leaked: {text}"
    );
    let error = check_for_testing_uses_small_max_db_size(&text)
        .expect_err("inner body attribute overrides must not satisfy for_testing guard");
    assert!(
        error.contains("max_db_size"),
        "error must name max_db_size: {error}"
    );

    let valid_wal = wal_recovery_source_fixture();
    let wal_inner_attribute = valid_wal.replace(
        "Ok(Database::new(request.local_path, config)?)",
        "#![allow(Database::new)]\n    const DOC: i32 = 0;\n    Ok(missing_open(request)?)",
    );
    assert_ne!(wal_inner_attribute, valid_wal);
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), wal_inner_attribute)])
        .expect("inner WAL attribute fixture strips cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("Database::new") && !text.contains("allow") && text.contains("DOC"),
        "inner WAL attribute tokens must not leak but production item must remain: {text}"
    );
    let error = check_wal_recovery_source_contract(&text)
        .expect_err("inner attribute WAL opens must not satisfy WAL guard");
    assert!(
        error.contains("every production open") && error.contains("inside open_in_mode"),
        "error must name shared-opener invariant: {error}"
    );

    let wal_inner_doc = format!(
        "#![doc = \"FORBIDDEN_WAL_INNER Database::new\"]\n{}",
        valid_wal
    );
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), wal_inner_doc)])
        .expect("inner WAL doc attribute fixture strips cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("FORBIDDEN_WAL_INNER")
            && !text.contains("#![")
            && text.contains("open_in_mode"),
        "inner WAL doc attribute leaked into production: {text}"
    );
    check_wal_recovery_source_contract(&text)
        .expect("production WAL after inner doc attribute must pass");

    for (label, source) in [
            (
                "inner cfg(test) attribute",
                "#![cfg(test)]\npub fn for_testing() { let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size); Self::with_system_config(); }\n",
            ),
            (
                "inner cfg_attr test attribute",
                "#![cfg_attr(test, doc = \"FORBIDDEN_INNER\")]\npub fn other() {}\n",
            ),
        ] {
            match production_ladybug_sources(&[("ladybug.rs".to_string(), source.to_string())]) {
                Err(error) => assert!(
                    error.to_ascii_lowercase().contains("cfg"),
                    "{label}: error must name cfg: {error}"
                ),
                Ok(production) => {
                    let text = production
                        .iter()
                        .map(|(_, code)| code.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    assert!(
                        !text.contains("FORBIDDEN_INNER")
                            && !text.contains("#![cfg")
                            && !text.contains("for_testing"),
                        "{label}: inner test cfg attribute leaked into production: {text}"
                    );
                    check_for_testing_uses_small_max_db_size(&text)
                        .expect_err("inner cfg(test) attribute must not supply production");
                }
            }
        }

    let positive_for_testing = "#![doc = \"kept inner attr\"]\n#![allow(dead_code)]\npub fn for_testing() {\n    let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n    Self::with_system_config();\n}\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), positive_for_testing.to_string())])
            .expect("inner positive for_testing fixture strips cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("kept inner attr") && !text.contains("allow") && !text.contains("dead_code"),
        "inner non-test attributes must be stripped from production evidence: {text}"
    );
    assert!(
        text.contains("for_testing") && text.contains("max_db_size(max_db_size)"),
        "production for_testing body after inner attributes must remain evidence: {text}"
    );
    check_for_testing_uses_small_max_db_size(&text)
        .expect("production for_testing after inner attributes must pass");

    let positive_wal = format!(
        "#![doc = \"kept inner wal attr\"]\n#![allow(dead_code)]\n{}",
        valid_wal
    );
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), positive_wal)])
        .expect("inner positive WAL fixture strips cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("kept inner wal attr")
            && !text.contains("allow")
            && !text.contains("dead_code"),
        "inner non-test WAL attributes must be stripped from production evidence: {text}"
    );
    assert!(
        text.contains("open_in_mode"),
        "production WAL body after inner attributes must remain evidence: {text}"
    );
    check_wal_recovery_source_contract(&text)
        .expect("production WAL after inner attributes must pass");
}

#[test]
fn spaced_attribute_syntax_does_not_supply_inline_guard_evidence() {
    let fake_body = "pub fn for_testing() { let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size); Self::with_system_config(); }";
    for (label, source) in [
            (
                "spaced inner fake for_testing",
                format!("# ! [allow({fake_body})]\npub fn other() {{}}\n"),
            ),
            (
                "newline inner fake for_testing",
                format!("#\n! [allow({fake_body})]\npub fn other() {{}}\n"),
            ),
            (
                "spaced outer doc needle",
                "# [doc = \"SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size)\"]\npub fn other() {}\n".to_string(),
            ),
            (
                "newline outer doc needle",
                "#\n[doc = \"SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size)\"]\npub fn other() {}\n".to_string(),
            ),
        ] {
            match production_ladybug_sources(&[("ladybug.rs".to_string(), source)]) {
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
                        !text.contains("max_db_size")
                            && !text.contains("for_testing")
                            && !text.contains("allow")
                            && text.contains("other"),
                        "{label}: spaced attribute evidence leaked or item dropped: {text}"
                    );
                    let error = check_for_testing_uses_small_max_db_size(&text)
                        .expect_err("spaced attribute code must not satisfy for_testing guard");
                    assert!(
                        error.contains("for_testing exists"),
                        "{label}: error must say production for_testing is missing: {error}"
                    );
                }
            }
        }

    for (label, source) in [
        (
            "spaced inner cfg(test)",
            "# ! [cfg(test)]\npub fn other() {}\n",
        ),
        (
            "newline inner cfg(test)",
            "#\n! [cfg(test)]\npub fn other() {}\n",
        ),
        (
            "spaced inner cfg_attr(test)",
            "# ! [cfg_attr(test, doc = \"FORBIDDEN_SPACED_CFG\")]\npub fn other() {}\n",
        ),
        (
            "newline inner cfg_attr(test)",
            "#\n! [cfg_attr(test, doc = \"FORBIDDEN_SPACED_CFG\")]\npub fn other() {}\n",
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
                    !text.contains("FORBIDDEN_SPACED_CFG")
                        && !text.contains("cfg")
                        && text.contains("other"),
                    "{label}: spaced inner test cfg attribute leaked: {text}"
                );
                let error = check_for_testing_uses_small_max_db_size(&text)
                    .expect_err("spaced inner cfg(test) must not supply production");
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
            "spaced inner WAL allow",
            "# ! [allow(Database::new)]\n    const DOC: i32 = 0;\n    Ok(missing_open(request)?)",
        ),
        (
            "newline inner WAL allow",
            "#\n! [allow(Database::new)]\n    const DOC: i32 = 0;\n    Ok(missing_open(request)?)",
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
                        && !text.contains("allow")
                        && text.contains("DOC"),
                    "{label}: spaced inner WAL attribute leaked or item dropped: {text}"
                );
                let error = check_wal_recovery_source_contract(&text)
                    .expect_err("spaced inner WAL attribute opens must not satisfy WAL guard");
                assert!(
                    error.contains("every production open")
                        && error.contains("inside open_in_mode"),
                    "{label}: error must name shared-opener invariant: {error}"
                );
            }
        }
    }

    let spaced_wal_doc = format!(
        "# [doc = \"FORBIDDEN_WAL_SPACED Database::new\"]\n{}",
        valid_wal
    );
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), spaced_wal_doc)])
        .expect("spaced outer WAL doc fixture strips cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("FORBIDDEN_WAL_SPACED")
            && !text.contains("# [")
            && text.contains("open_in_mode"),
        "spaced outer WAL doc attribute leaked into production: {text}"
    );
    check_wal_recovery_source_contract(&text)
        .expect("production WAL after spaced outer doc attribute must pass");

    for (label, source) in [
        (
            "spaced WAL inner cfg(test)",
            "# ! [cfg(test)]\npub fn other() {}\n",
        ),
        (
            "newline WAL inner cfg(test)",
            "#\n! [cfg(test)]\npub fn other() {}\n",
        ),
        (
            "spaced WAL inner cfg_attr(test)",
            "# ! [cfg_attr(test, doc = \"FORBIDDEN_SPACED_CFG\")]\npub fn other() {}\n",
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
                    !text.contains("FORBIDDEN_SPACED_CFG") && !text.contains("cfg"),
                    "{label}: spaced inner test cfg attribute leaked: {text}"
                );
            }
        }
    }

    let positive_for_testing = "# ! [doc = \"kept spaced inner\"]\n# [allow(dead_code)]\npub fn for_testing() {\n    let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n    Self::with_system_config();\n}\n";
    let production =
        production_ladybug_sources(&[("ladybug.rs".to_string(), positive_for_testing.to_string())])
            .expect("spaced positive for_testing fixture strips cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("kept spaced inner")
            && !text.contains("allow")
            && !text.contains("dead_code"),
        "spaced non-test attributes must be stripped from production evidence: {text}"
    );
    assert!(
        text.contains("for_testing") && text.contains("max_db_size(max_db_size)"),
        "production for_testing after spaced attributes must remain evidence: {text}"
    );
    check_for_testing_uses_small_max_db_size(&text)
        .expect("production for_testing after spaced attributes must pass");

    let positive_wal = format!(
        "# ! [doc = \"kept spaced wal\"]\n# [allow(dead_code)]\n{}",
        valid_wal
    );
    let production = production_ladybug_sources(&[("ladybug.rs".to_string(), positive_wal)])
        .expect("spaced positive WAL fixture strips cleanly");
    let text = production
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.contains("kept spaced wal") && !text.contains("allow") && !text.contains("dead_code"),
        "spaced non-test WAL attributes must be stripped from production evidence: {text}"
    );
    assert!(
        text.contains("open_in_mode"),
        "production WAL after spaced attributes must remain evidence: {text}"
    );
    check_wal_recovery_source_contract(&text)
        .expect("production WAL after spaced attributes must pass");
}
