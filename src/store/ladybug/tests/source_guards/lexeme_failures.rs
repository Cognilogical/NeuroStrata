use crate::store::ladybug::tests::source_guards::{
    check_for_testing_uses_small_max_db_size, check_wal_recovery_source_contract,
    production_ladybug_sources, wal_recovery_source_fixture, WAL_RECOVERY_NEEDLES,
};

#[test]
fn equivalent_cfg_test_predicates_are_stripped_inline() {
    for predicate in ["cfg(any(test))", "cfg(all(test))", "cfg(all(test, unix))"] {
        let source = format!(
            "#[{predicate}]\n\
                 pub fn for_testing() {{\n\
                     let cfg = SystemConfig::default()\n\
                         .max_db_size(max_db_size)\n\
                         .buffer_pool_size(buffer_pool_size);\n\
                     Self::with_system_config();\n\
                 }}\n\
                 pub fn keep_production() {{}}\n"
        );
        let production = production_ladybug_sources(&[("ladybug.rs".to_string(), source)])
            .unwrap_or_else(|error| panic!("{predicate} should strip cleanly: {error}"));
        let text = production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains("for_testing"),
            "{predicate} test-only item must be stripped: {text}"
        );
        let error = check_for_testing_uses_small_max_db_size(&text)
            .expect_err("test-only cfg predicate must not satisfy for_testing guard");
        assert!(
            error.contains("for_testing exists"),
            "{predicate}: error must say production for_testing is missing: {error}"
        );
    }

    for predicate in ["cfg(not(test))", "cfg(unix)", "cfg(any(test, unix))"] {
        let source = format!(
            "#[{predicate}]\n\
                 pub fn for_testing() {{\n\
                     let cfg = SystemConfig::default()\n\
                         .max_db_size(max_db_size)\n\
                         .buffer_pool_size(buffer_pool_size);\n\
                     Self::with_system_config();\n\
                 }}\n"
        );
        let production = production_ladybug_sources(&[("ladybug.rs".to_string(), source)])
            .unwrap_or_else(|error| panic!("{predicate} must be readable: {error}"));
        let text = production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("for_testing"),
            "{predicate} must remain production code: {text}"
        );
        check_for_testing_uses_small_max_db_size(&text)
            .unwrap_or_else(|error| panic!("{predicate} production item must pass: {error}"));
    }

    for source in [
        "#[cfg(foo(test))]\npub fn other() {}\n",
        "#[cfg(test = \"x\")]\npub fn other() {}\n",
        "#[cfg(foo = test)]\npub fn other() {}\n",
    ] {
        let error = production_ladybug_sources(&[("ladybug.rs".to_string(), source.to_string())])
            .expect_err("unsupported test-containing cfg form must fail closed");
        assert!(
            error.to_ascii_lowercase().contains("cfg"),
            "error must name the cfg failure: {error}"
        );
    }
}

#[test]
fn unterminated_rust_lexemes_are_rejected_inline() {
    let cases = [
        (
            "raw string",
            "pub fn other() { let _ = r#\"unterminated; }\n",
        ),
        (
            "block comment",
            "pub fn other() {}\n/* unterminated comment\n",
        ),
        (
            "normal string",
            "pub fn other() { let _ = \"unterminated; }\n",
        ),
        (
            "byte string",
            "pub fn other() { let _ = b\"unterminated; }\n",
        ),
        ("C string", "pub fn other() { let _ = c\"unterminated; }\n"),
        (
            "raw byte string",
            "pub fn other() { let _ = br#\"unterminated; }\n",
        ),
        (
            "raw C string",
            "pub fn other() { let _ = cr#\"unterminated; }\n",
        ),
        ("char literal", "pub fn other() { let _ = 'x; }\n"),
    ];
    for (label, source) in cases {
        let error = production_ladybug_sources(&[("ladybug.rs".to_string(), source.to_string())])
            .expect_err(&format!("{label} must fail production scanning"));
        assert!(
            error.to_ascii_lowercase().contains("unterminated"),
            "{label}: error must say unterminated: {error}"
        );
        let direct_for_testing = check_for_testing_uses_small_max_db_size(source)
            .expect_err(&format!("{label} must fail for_testing guard lexing"));
        assert!(
            direct_for_testing
                .to_ascii_lowercase()
                .contains("unterminated"),
            "{label}: for_testing guard error must say unterminated: {direct_for_testing}"
        );
        let direct_wal = check_wal_recovery_source_contract(source)
            .expect_err(&format!("{label} must fail WAL guard lexing"));
        assert!(
            direct_wal.to_ascii_lowercase().contains("unterminated"),
            "{label}: WAL guard error must say unterminated: {direct_wal}"
        );
    }
}

#[test]
fn unparseable_cfg_test_items_fail_closed_inline() {
    for (label, source) in [
        (
            "unclosed item macro",
            "pub fn other() {}\n#[cfg(test)]\ntokio::task_local! {\n    static X: i32;\n",
        ),
        (
            "macro missing delimiter",
            "pub fn other() {}\n#[cfg(test)]\ntokio::task_local!\n",
        ),
        (
            "malformed fn item",
            "pub fn other() {}\n#[cfg(test)]\nfn broken(\n",
        ),
        (
            "unknown item-like syntax",
            "pub fn other() {}\n#[cfg(test)]\nunsupported_junk item;\n",
        ),
    ] {
        let error = production_ladybug_sources(&[("ladybug.rs".to_string(), source.to_string())])
            .expect_err(&format!("{label} must fail closed"));
        assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "{label}: error must name the cfg(test) parse failure: {error}"
        );
    }
}

#[test]
fn production_string_literals_do_not_satisfy_inline_guards() {
    let literal_only = "pub fn other() {}\n\
            const FAKE: &str = \"pub fn for_testing() { let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size); Self::with_system_config(); }\";\n";
    let error = check_for_testing_uses_small_max_db_size(literal_only)
        .expect_err("string-literal-only for_testing must not satisfy the guard");
    assert!(
        error.contains("for_testing exists"),
        "error must say production for_testing is missing: {error}"
    );

    let literal_overrides = "pub fn for_testing() {\n\
            let _ = \".max_db_size(max_db_size)\";\n\
            let _ = r#\".buffer_pool_size(buffer_pool_size)\"#;\n\
            Self::with_system_config();\n\
        }\n";
    let error = check_for_testing_uses_small_max_db_size(literal_overrides)
        .expect_err("string-literal overrides must not satisfy the for_testing guard");
    assert!(
        error.contains("max_db_size"),
        "error must name max_db_size: {error}"
    );

    let valid = wal_recovery_source_fixture();
    check_wal_recovery_source_contract(&valid).expect("control fixture must pass");

    let no_db_open = valid.replace(
        "Database::new(request.local_path, config)?",
        "Database::open(request.local_path, config)?",
    );
    assert_ne!(no_db_open, valid);
    let literal_db = format!("{no_db_open}\nconst FAKE_DB: &str = \"Database::new\";\n");
    let error = check_wal_recovery_source_contract(&literal_db)
        .expect_err("string-literal Database::new must not satisfy the WAL census");
    assert!(
        error.contains("every production open"),
        "error must name the single-opener invariant: {error}"
    );

    let no_quarantine_dispatch = valid.replace(
        "RecoveryArmId::QuarantineReopen",
        "RecoveryArmId::VerifiedOpen",
    );
    assert_ne!(no_quarantine_dispatch, valid);
    let literal_arm = format!(
            "{no_quarantine_dispatch}\nconst FAKE_ARM: &str = \"RecoveryArmId::QuarantineReopen RecoveryArmId::QuarantineReopen\";\n"
        );
    let error = check_wal_recovery_source_contract(&literal_arm)
        .expect_err("string-literal arm dispatch must not satisfy the WAL census");
    assert!(
        error.contains("quarantine-reopen"),
        "error must name the arm: {error}"
    );

    for needle in WAL_RECOVERY_NEEDLES {
        let stripped = valid.replacen(needle, "removed_needle", 1);
        assert_ne!(stripped, valid, "fixture must contain needle {needle}");
        let literal_only = format!("{stripped}\nconst FAKE_NEEDLE: &str = r#\"{needle}\"#;\n");
        let error = check_wal_recovery_source_contract(&literal_only).expect_err(&format!(
            "string-literal-only needle {needle} must not satisfy the WAL census"
        ));
        assert!(
            error.contains(needle),
            "error must name the missing needle {needle}: {error}"
        );
    }
}
