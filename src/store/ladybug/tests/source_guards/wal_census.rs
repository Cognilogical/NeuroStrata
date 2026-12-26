use super::*;
use crate::store::ladybug::tests::source_guards::module_discovery::read_ladybug_module_tree;
use crate::store::ladybug::tests::source_guards::{
    check_wal_recovery_modules_contract, check_wal_recovery_source_contract,
    production_ladybug_negative_source_from_tree, production_ladybug_negative_sources,
    production_ladybug_source_from_tree, wal_recovery_source_fixture, write_temp_ladybug_tree,
    WAL_RECOVERY_NEEDLES,
};

/// #86/#207/#228 C2 — the recovery-arm census.
///
/// The census must not be satisfiable by a comment. The old one scanned
/// the funnel's *text* for substrings, so a comment that merely
/// mentioned an arm was enough — the `.corrupted.` arm, for one, was
/// "found" in a doc comment while the rename itself lives in another
/// function. This census reads the **comment-stripped** production code
/// across the module tree and the dispatch table itself:
///
/// * every production `Database::new` lives in the one shared opener, so
///   no arm opens the database behind the table's back;
/// * every arm of the table is dispatched in the funnel;
/// * the table is the only arm list, its names and order are pinned, and
///   each arm has its own opener;
/// * every opener really opens a database (the runtime probe).
#[test]
fn wal_recovery_arms_census_and_corrupted_rename() {
    let root_file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/store/ladybug.rs");
    let modules = read_ladybug_module_tree(&root_file).expect("production module tree readable");
    check_wal_recovery_modules_contract(&modules).unwrap_or_else(|error| panic!("{error}"));

    // 3. The table is the arm list: pinned names, in order, one row per id.
    let names: Vec<&str> = RECOVERY_ARMS.iter().map(|arm| arm.name).collect();
    assert_eq!(
        names,
        vec![
            "verified-open",
            "checksum-mismatch-replay",
            "lenient-replay",
            "verified-reopen",
            "quarantine-reopen",
        ],
        "the recovery arms changed; the census pins the list"
    );
    for (index, arm) in RECOVERY_ARMS.iter().enumerate() {
        assert_eq!(
            arm.id,
            recovery_arm(arm.id).id,
            "every arm id resolves to its own row"
        );
        assert!(
            RECOVERY_ARMS[..index]
                .iter()
                .all(|other| other.id != arm.id),
            "an arm id must appear exactly once in the table"
        );
    }

    // 4. The runtime probe: every opener really opens a database, and each
    //    arm has its own opener — two rows sharing one function would
    //    report the first arm's id for the second arm's probe.
    for arm in RECOVERY_ARMS.iter() {
        let root = std::env::temp_dir().join(format!(
            "lbug-arm-probe-{}-{}",
            arm.name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create the probe directory");
        let db_path = root.join("probe.lbug");
        let request = ArmRequest {
            local_path: &db_path,
            initial_config: None,
        };
        let db = (arm.opener)(&request)
            .unwrap_or_else(|e| panic!("the arm {} must open a database: {e}", arm.name));
        assert!(
            db_path.exists(),
            "the arm {} must really create the database",
            arm.name
        );
        assert_eq!(
            LAST_RECOVERY_ARM.with(|slot| slot.get()),
            Some(arm.id),
            "the arm {} must have its own opener",
            arm.name
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn wal_recovery_census_rejects_mutations() {
    let valid = wal_recovery_source_fixture();
    check_wal_recovery_source_contract(&valid).expect("control fixture must pass");

    let second_open =
        format!("{valid}\nfn second_open() -> Result<Database> {{ Database::new(path, cfg) }}\n");
    let error = check_wal_recovery_source_contract(&second_open)
        .expect_err("a second Database::new must fail");
    assert!(
        error.contains("every production open"),
        "error must name the single-opener invariant: {error}"
    );

    let raw_ident_second_open =
        format!("{valid}\nfn second_open() -> Result<Database> {{ r#Database::new(path, cfg) }}\n");
    let error = check_wal_recovery_source_contract(&raw_ident_second_open)
        .expect_err("a raw-identifier second Database::new must fail");
    assert!(
        error.contains("every production open"),
        "raw-identifier open must name the single-opener invariant: {error}"
    );

    let moved_sole_open = format!(
        "{}\nfn later_open() -> Result<Database> {{ Ok(Database::new(path, cfg)?) }}\n",
        valid.replace(
            "Ok(Database::new(request.local_path, config)?)",
            "Ok(missing_open(request)?)"
        )
    );
    assert_ne!(moved_sole_open, valid);
    let error = check_wal_recovery_source_contract(&moved_sole_open)
        .expect_err("a sole Database::new moved outside open_in_mode must fail");
    assert!(
        error.contains("every production open"),
        "error must name the shared-opener invariant: {error}"
    );
    assert!(
        error.contains("inside open_in_mode"),
        "error must name the containment failure: {error}"
    );

    let missing_dispatch = valid.replace(
        "RecoveryArmId::QuarantineReopen",
        "RecoveryArmId::VerifiedOpen",
    );
    let error = check_wal_recovery_source_contract(&missing_dispatch)
        .expect_err("an undispached arm must fail");
    assert!(
        error.contains("quarantine-reopen"),
        "error must name the arm: {error}"
    );

    let both_sides = format!("{valid}\nlet _ = SideSet::BOTH;\n");
    let error =
        check_wal_recovery_source_contract(&both_sides).expect_err("SideSet::BOTH must fail");
    assert!(
        error.contains("both sides"),
        "error must name SideSet::BOTH: {error}"
    );
}

#[test]
fn wal_recovery_census_rejects_malformed_opener_shapes() {
    let declaration_only =
        "fn open_in_mode(mode: ArmMode, request: &ArmRequest) -> Result<Database>;\n";
    let error = check_wal_recovery_source_contract(declaration_only)
        .expect_err("declaration-only shared opener must fail");
    assert!(
        error.contains("declaration only"),
        "error must identify the declaration-only opener: {error}"
    );

    let missing_body = "fn open_in_mode(mode: ArmMode, request: &ArmRequest) -> Result<Database>\n";
    let error = check_wal_recovery_source_contract(missing_body)
        .expect_err("shared opener without a body must fail");
    assert!(
        error.contains("body is missing"),
        "error must identify the missing body: {error}"
    );

    let unclosed_body = "fn open_in_mode(mode: ArmMode, request: &ArmRequest) -> Result<Database> {\n    Ok(Database::new(request.local_path, config)?)\n";
    let error = check_wal_recovery_source_contract(unclosed_body)
        .expect_err("unclosed shared opener body must fail");
    assert!(
        error.contains("unclosed"),
        "error must identify the unclosed body: {error}"
    );
}

#[test]
fn wal_recovery_census_rejects_each_missing_needle() {
    let valid = wal_recovery_source_fixture();
    for needle in WAL_RECOVERY_NEEDLES {
        let mutated = valid.replacen(needle, "removed_needle", 1);
        assert_ne!(mutated, valid, "fixture must contain needle {needle}");
        let result = check_wal_recovery_source_contract(&mutated);
        assert!(
            result.is_err(),
            "removing needle {needle} must fail the census"
        );
    }
}

#[test]
fn wal_recovery_census_finds_relocated_child_and_excludes_test_modules() {
    let tree = write_temp_ladybug_tree(
            "relocated-wal",
            &[
                (
                    "ladybug.rs",
                    "pub mod wal_recovery;\n#[cfg(test)]\nmod tests {\n    mod injected;\n    fn test_only_open() { let _ = Database::new(\"test\", cfg); }\n}\n",
                ),
                ("ladybug/wal_recovery.rs", &wal_recovery_source_fixture()),
                (
                    "ladybug/tests/injected.rs",
                    "fn open_in_mode() { let _ = Database::new(\"test\", cfg); }\n",
                ),
            ],
        );
    let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
        .expect("production module tree readable");
    check_wal_recovery_source_contract(&production)
        .expect("relocated production census must pass while test modules are excluded");
    assert!(
        !production.contains("injected"),
        "test-only modules must not appear in production source"
    );
    let child = tree.join("ladybug/wal_recovery.rs");
    let extra = format!(
        "{}\nfn second_open() -> Result<Database> {{ Database::new(path, cfg) }}\n",
        wal_recovery_source_fixture()
    );
    std::fs::write(&child, extra).expect("append second open to child module");
    let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
        .expect("production module tree readable");
    let error = check_wal_recovery_source_contract(&production)
        .expect_err("second Database::new in another module must fail");
    assert!(
        error.contains("every production open"),
        "error must name the single-opener invariant: {error}"
    );
    let _ = std::fs::remove_dir_all(&tree);
}

#[test]
fn wal_recovery_census_strips_comments_before_checks() {
    let tree = write_temp_ladybug_tree(
        "comment-evasion",
        &[
            ("ladybug.rs", "pub mod wal_recovery;\n"),
            (
                "ladybug/wal_recovery.rs",
                &wal_recovery_source_fixture().replace(
                    "let _ = std::fs::rename;",
                    "// std::fs::rename only in a comment\nlet _ = placeholder;",
                ),
            ),
        ],
    );
    let production = production_ladybug_source_from_tree(&tree.join("ladybug.rs"))
        .expect("production module tree readable");
    assert!(!production.contains("std::fs::rename"));
    let error =
        check_wal_recovery_source_contract(&production).expect_err("comment-only needle must fail");
    assert!(
        error.contains("std::fs::rename"),
        "error must name the missing needle: {error}"
    );
    let _ = std::fs::remove_dir_all(&tree);
}

#[test]
fn wal_recovery_negative_census_preserves_macro_arguments() {
    let valid_wal = wal_recovery_source_fixture();
    let modules = |source: &str| vec![("ladybug.rs".to_string(), source.to_string())];

    let external_debug_open = format!(
            "{valid_wal}\nfn extra() {{ tracing::debug!(opened = Database::new(path, config).is_ok()); }}\n"
        );
    let error = check_wal_recovery_modules_contract(&modules(&external_debug_open))
        .expect_err("Database::new inside a macro argument must fail the negative census");
    assert!(error.contains("every production open"), "{error}");

    let both_sides =
        format!("{valid_wal}\nfn extra() {{ tracing::info!(side = ?SideSet::BOTH); }}\n");
    let error = check_wal_recovery_modules_contract(&modules(&both_sides))
        .expect_err("SideSet::BOTH inside a macro argument must fail");
    assert!(error.contains("both sides"), "{error}");

    let custom_open =
        format!("{valid_wal}\nfn extra() {{ custom_macro!(Database::new(path, config)); }}\n");
    let error = check_wal_recovery_modules_contract(&modules(&custom_open))
        .expect_err("Database::new inside an opaque macro must fail the negative census");
    assert!(error.contains("every production open"), "{error}");

    let opened_inside_opener = valid_wal.replace(
            "Ok(Database::new(request.local_path, config)?)",
            "tracing::debug!(opened = Database::new(request.local_path, config).is_ok());\n    Ok(Database::new(request.local_path, config)?)",
        );
    assert_ne!(opened_inside_opener, valid_wal);
    let error = check_wal_recovery_modules_contract(&modules(&opened_inside_opener))
        .expect_err("extra open hidden inside a macro in open_in_mode must fail");
    assert!(error.contains("every production open"), "{error}");
    assert!(error.contains("found 2"), "{error}");
    assert!(
        error.contains("2 inside open_in_mode, 0 outside"),
        "{error}"
    );

    let macro_only_opener = valid_wal.replace(
        "Ok(Database::new(request.local_path, config)?)",
        "custom_macro!(Database::new(request.local_path, config))",
    );
    assert_ne!(macro_only_opener, valid_wal);
    let error = check_wal_recovery_modules_contract(&modules(&macro_only_opener))
        .expect_err("an opaque macro must not satisfy positive evidence");
    assert!(error.contains("0 inside open_in_mode"), "{error}");

    let decoy = format!("decoy! {{ {valid_wal} }}\npub fn other() {{}}\n");
    let error = check_wal_recovery_modules_contract(&modules(&decoy))
        .expect_err("a decoy macro must not satisfy the positive WAL evidence");
    assert!(error.contains("the shared opener is defined"), "{error}");

    let literal_in_macro = format!(
        "{valid_wal}\nfn extra() {{ tracing::debug!(\"Database::new SideSet::BOTH\"); }}\n"
    );
    check_wal_recovery_modules_contract(&modules(&literal_in_macro))
        .expect("a string literal inside a macro is not executable code evidence");

    let cfg_test_macro = format!(
            "{valid_wal}\n#[cfg(test)] fn t() {{ tracing::debug!(opened = Database::new(path, config).is_ok()); }}\n"
        );
    check_wal_recovery_modules_contract(&modules(&cfg_test_macro))
        .expect("cfg(test) macro arguments are excluded from both projections");

    let macro_rules_decoy = format!(
            "{valid_wal}\nmacro_rules! decoy {{ () => {{ Database::new(path, config); SideSet::BOTH }}; }}\n"
        );
    let error = check_wal_recovery_modules_contract(&modules(&macro_rules_decoy))
        .expect_err("production macro_rules bodies remain in the negative census");
    assert!(error.contains("every production open"), "{error}");

    let tree = write_temp_ladybug_tree(
        "negative-macro-open",
        &[("ladybug.rs", external_debug_open.as_str())],
    );
    let negative = production_ladybug_negative_source_from_tree(&tree.join("ladybug.rs"))
        .expect("negative module tree readable");
    assert_eq!(
        negative.matches("Database::new").count(),
        2,
        "negative projection must preserve executable macro arguments: {negative}"
    );
    let tree_modules =
        read_ladybug_module_tree(&tree.join("ladybug.rs")).expect("fixture module tree readable");
    let tree_error = check_wal_recovery_modules_contract(&tree_modules)
        .expect_err("module-tree negative census must fail on macro-hidden open");
    let _ = std::fs::remove_dir_all(&tree);
    assert!(tree_error.contains("every production open"), "{tree_error}");
}

#[test]
fn local_macro_pattern_allowlisted_vec_preserves_open() {
    let valid_wal = wal_recovery_source_fixture();
    let modules = vec![(
        "ladybug.rs".to_string(),
        format!("{valid_wal}\nfn extra() {{ vec!(#[cfg(test)] Database::new(path, config)); }}\n"),
    )];
    let error = check_wal_recovery_modules_contract(&modules)
        .expect_err("allowlisted macro arguments must stay visible in the negative census");
    assert!(error.contains("every production open"), "{error}");
}

#[test]
fn wal_recovery_negative_census_retains_production_macro_rules_bodies() {
    let valid_wal = wal_recovery_source_fixture();
    let modules = |source: &str| vec![("ladybug.rs".to_string(), source.to_string())];

    let second_open = format!(
            "{valid_wal}\nmacro_rules! second_open {{ ($path:expr, $config:expr) => {{ Database::new($path, $config) }}; }}\nfn extra() {{ let _ = second_open!(path, config); }}\n"
        );
    let error = check_wal_recovery_modules_contract(&modules(&second_open))
        .expect_err("invoked macro_rules expanding to Database::new must fail");
    assert!(error.contains("every production open"), "{error}");

    let hide_both = format!(
            "{valid_wal}\nmacro_rules! hide_both {{ () => {{ SideSet::BOTH }}; }}\nfn extra() {{ let _ = hide_both!(); }}\n"
        );
    let error = check_wal_recovery_modules_contract(&modules(&hide_both))
        .expect_err("macro_rules expanding to SideSet::BOTH must fail");
    assert!(error.contains("both sides"), "{error}");

    let inner_cfg_open = format!(
            "{valid_wal}\nmacro_rules! inner_cfg_open {{ () => {{ #[cfg(test)] let _ = Database::new(path, config); }}; }}\n"
        );
    let error = check_wal_recovery_modules_contract(&modules(&inner_cfg_open))
        .expect_err("cfg(test) inside a production macro_rules body must stay negative");
    assert!(error.contains("every production open"), "{error}");

    let unclosed = "macro_rules! broken { () => { Database::new(path, config)".to_string();
    let error = production_ladybug_negative_sources(&[("ladybug.rs".to_string(), unclosed)])
        .expect_err("unclosed production macro_rules must fail closed");
    assert!(error.contains("unclosed"), "{error}");

    let cfg_test_only = format!(
            "{valid_wal}\n#[cfg(test)] macro_rules! test_only {{ () => {{ Database::new(path, config); SideSet::BOTH }}; }}\n"
        );
    check_wal_recovery_modules_contract(&modules(&cfg_test_only))
        .expect("cfg(test) macro_rules definitions are excluded from both projections");

    let harmless = format!("{valid_wal}\nmacro_rules! helper {{ () => {{ 1 + 1 }}; }}\n");
    check_wal_recovery_modules_contract(&modules(&harmless))
        .expect("harmless production macro_rules bodies pass the negative census");

    let positive_decoy =
        format!("macro_rules! decoy {{ () => {{ {valid_wal} }}; }}\npub fn other() {{}}\n");
    let error = check_wal_recovery_modules_contract(&modules(&positive_decoy))
        .expect_err("production macro_rules bodies must not satisfy positive WAL evidence");
    assert!(error.contains("the shared opener is defined"), "{error}");
}

#[test]
fn wal_recovery_negative_census_preserves_opaque_macro_tokens() {
    let valid_wal = wal_recovery_source_fixture();
    let modules = |source: &str| vec![("ladybug.rs".to_string(), source.to_string())];

    let cfg_test_statement_open = format!(
            "{valid_wal}\nfn extra() {{\n    erase_cfg! {{\n        #[cfg(test)]\n        let _ = Database::new(path, config);\n    }}\n}}\n"
        );
    let error = check_wal_recovery_modules_contract(&modules(&cfg_test_statement_open))
        .expect_err("an opaque macro must preserve cfg(test) statement tokens in negative census");
    assert!(error.contains("every production open"), "{error}");

    let cfg_test_statement_both = format!(
            "{valid_wal}\nfn extra() {{\n    erase_cfg! {{\n        #[cfg(test)]\n        let _ = SideSet::BOTH;\n    }}\n}}\n"
        );
    let error = check_wal_recovery_modules_contract(&modules(&cfg_test_statement_both))
        .expect_err("an opaque macro must preserve cfg(test) SideSet tokens in negative census");
    assert!(error.contains("both sides"), "{error}");

    let macro_rules_open = format!(
            "{valid_wal}\nfn extra() {{\n    erase_cfg! {{\n        macro_rules! inner {{ () => {{ Database::new(path, config) }}; }}\n    }}\n}}\n"
        );
    let error = check_wal_recovery_modules_contract(&modules(&macro_rules_open))
        .expect_err("an opaque macro must preserve nested macro_rules tokens in negative census");
    assert!(error.contains("every production open"), "{error}");

    let hidden_root = format!(
            "{valid_wal}\npub mod hidden;\nfn extra() {{\n    erase_cfg! {{\n        #[cfg(test)]\n        mod hidden;\n    }}\n}}\n"
        );
    let hidden_tree = write_temp_ladybug_tree(
        "negative-opaque-macro-hidden-mod",
        &[
            ("ladybug.rs", hidden_root.as_str()),
            (
                "ladybug/hidden.rs",
                "fn extra() { tracing::debug!(opened = Database::new(path, config).is_ok()); }\n",
            ),
        ],
    );
    let hidden_modules = read_ladybug_module_tree(&hidden_tree.join("ladybug.rs"))
        .expect("fixture module tree readable");
    let error = check_wal_recovery_modules_contract(&hidden_modules)
        .expect_err("opaque macro cfg(test) mod must not exclude hidden.rs from negative census");
    let _ = std::fs::remove_dir_all(&hidden_tree);
    assert!(error.contains("every production open"), "{error}");

    let unclosed = "erase_cfg! { Database::new(path, config)";
    let error = production_ladybug_negative_sources(&modules(unclosed))
        .expect_err("unclosed opaque macro must fail negative projection");
    assert!(
        error.contains("unclosed") && error.contains("macro"),
        "error must name the unclosed macro: {error}"
    );
}
