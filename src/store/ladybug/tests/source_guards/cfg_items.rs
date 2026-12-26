use crate::store::ladybug::tests::source_guards::{
    check_wal_recovery_modules_contract, production_ladybug_negative_sources,
    production_ladybug_sources, wal_recovery_source_fixture,
};

#[test]
fn cfg_test_item_const_expr_braces_do_not_swallow_production() {
    let exact_source = "#[cfg(test)]\nstruct Marker<const B: bool = { 1 < 2 }>;\nfn production(path: &std::path::Path, cfg: SystemConfig) -> Result<Database> {\n    let _ = Database::new(path, cfg);\n    let _ = 1 > 0;\n}\n";
    let exact_modules = vec![("ladybug.rs".to_string(), exact_source.to_string())];
    for negative in [false, true] {
        let production = if negative {
            production_ladybug_negative_sources(&exact_modules)
        } else {
            production_ladybug_sources(&exact_modules)
        };
        let production = production.expect("const-expr cfg(test) struct must strip cleanly");
        let code = &production[0].1;
        assert!(
            !code.contains("Marker"),
            "cfg(test) marker must be stripped: {code}"
        );
        assert!(
            code.contains("Database::new(path, cfg)"),
            "production open must remain evidence: {code}"
        );
        assert!(
            code.contains("let _ = 1 > 0"),
            "trailing comparison must remain production evidence: {code}"
        );
    }

    let valid_wal = wal_recovery_source_fixture();
    let wal_source = format!(
        "#[cfg(test)]\nstruct Marker<const B: bool = {{ 1 < 2 }}>;\n{valid_wal}let _ = 1 > 0;\n"
    );
    let wal_modules = vec![("ladybug.rs".to_string(), wal_source)];
    check_wal_recovery_modules_contract(&wal_modules)
        .expect("WAL fixture after const-expr cfg(test) struct must remain intact");
    let production =
        production_ladybug_sources(&wal_modules).expect("WAL fixture production scan must succeed");
    assert!(
        production[0]
            .1
            .contains("Database::new(request.local_path, config)")
            && production[0].1.contains("let _ = 1 > 0"),
        "WAL production code must survive const-expr cfg(test) stripping: {}",
        production[0].1
    );

    let wal_attack = format!(
            "{valid_wal}\n#[cfg(test)]\nstruct Marker<const B: bool = {{ 1 < 2 }}>;\nfn sneaky(path: &std::path::Path, cfg: SystemConfig) -> Result<Database> {{\n    let _ = Database::new(path, cfg);\n    let _ = 1 > 0;\n    unreachable!()\n}}\n"
        );
    let wal_attack_modules = vec![("ladybug.rs".to_string(), wal_attack)];
    let error = check_wal_recovery_modules_contract(&wal_attack_modules).expect_err(
        "extra production Database::new after const-expr cfg(test) struct must fail census",
    );
    assert!(
        error.contains("every production open"),
        "error must name the single-opener invariant: {error}"
    );

    let cases = [
        (
            "struct unit",
            "struct MarkerUnit<const B: bool = { 1 < 2 }>;",
            "MarkerUnit",
        ),
        (
            "struct tuple",
            "struct MarkerTuple<const B: bool = { 1 > 2 }>(u8);",
            "MarkerTuple",
        ),
        (
            "struct braced",
            "struct MarkerBraced<const B: bool = { 1 <= 2 }> { field: u8 }",
            "MarkerBraced",
        ),
        (
            "nested braces",
            "struct MarkerNested<const B: bool = { { 1 >= 2 } }>;",
            "MarkerNested",
        ),
        (
            "shifts",
            "struct MarkerShifts<const B: bool = { (1 << 2) > (1 >> 3) }>;",
            "MarkerShifts",
        ),
        (
            "fat arrow",
            "struct MarkerArrow<const B: bool = { match 1 { _ => 2 } == 2 }>;",
            "MarkerArrow",
        ),
        (
            "semicolon",
            "struct MarkerSemi<const B: bool = { let _ = 1; 1 < 2 }>;",
            "MarkerSemi",
        ),
        (
            "fn item",
            "fn marker_fn<const B: bool = { 1 < 2 }>() {}",
            "marker_fn",
        ),
        ("impl item", "impl MarkerImpl<{ 1 < 2 }> {}", "MarkerImpl"),
        (
            "trait item",
            "trait MarkerTrait<const B: bool = { 1 < 2 }> { fn m(); }",
            "MarkerTrait",
        ),
        (
            "enum item",
            "enum MarkerEnum<const B: bool = { 1 < 2 }> { A }",
            "MarkerEnum",
        ),
        (
            "where fn",
            "fn marker_where<T>() where T: Marker<{ 1 < 2 }> {}",
            "marker_where",
        ),
        (
            "where struct",
            "struct MarkerWhere<T> where T: Marker<{ 1 < 2 }> { field: T }",
            "MarkerWhere",
        ),
    ];
    for (label, item, needle) in cases {
        let source =
            format!("#[cfg(test)]\n{item}\npub fn keep_production() {{ let _ = 1 > 0; }}\n");
        let modules = vec![("ladybug.rs".to_string(), source)];
        for negative in [false, true] {
            let projection = if negative { "negative" } else { "positive" };
            let production = if negative {
                production_ladybug_negative_sources(&modules)
            } else {
                production_ladybug_sources(&modules)
            };
            let production = production.unwrap_or_else(|error| {
                panic!(
                    "{label} ({projection}): const-expr cfg(test) item must strip cleanly: {error}"
                )
            });
            let code = &production[0].1;
            assert!(
                !code.contains(needle),
                "{label} ({projection}): cfg(test) item must be stripped: {code}"
            );
            assert!(
                code.contains("keep_production"),
                "{label} ({projection}): production item must remain: {code}"
            );
            assert!(
                code.contains("let _ = 1 > 0"),
                "{label} ({projection}): production comparison must remain: {code}"
            );
        }
    }

    for (label, statement) in [
        (
            "turbofish const brace",
            "#[cfg(test)]\nif Foo::<{ 1 < 2 }>::ok() {}\npub fn keep_production() {}\n",
        ),
        (
            "nested turbofish const brace",
            "#[cfg(test)]\nif Foo::<{ { 1 < 2 } }>::ok() {}\npub fn keep_production() {}\n",
        ),
    ] {
        let modules = vec![("ladybug.rs".to_string(), statement.to_string())];
        let production = production_ladybug_sources(&modules).unwrap_or_else(|error| {
            panic!("{label}: attributed if statement must strip cleanly: {error}")
        });
        let code = &production[0].1;
        assert!(
            !code.contains("Foo") && !code.contains("::ok"),
            "{label}: cfg(test) turbofish statement must be stripped: {code}"
        );
        assert!(
            code.contains("keep_production"),
            "{label}: production item must remain: {code}"
        );
    }
}

#[test]
fn cfg_test_item_const_expr_braces_fail_closed() {
    for (label, item) in [
        (
            "unclosed const-expr brace",
            "struct Bad<const B: bool = { 1 < 2>;",
        ),
        (
            "extra closing angle",
            "struct Bad<const B: bool = { 1 < 2 }>>;",
        ),
        ("unmatched close paren", "struct Bad);"),
        ("unmatched close bracket", "struct Bad];"),
        ("unmatched close angle", "struct Bad>;"),
        ("unmatched close brace", "struct Bad};"),
    ] {
        let source = format!("#[cfg(test)]\n{item}\npub fn keep() {{}}\n");
        let modules = vec![("ladybug.rs".to_string(), source)];
        let Err(error) = production_ladybug_sources(&modules) else {
            panic!("{label} must fail closed");
        };
        assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "{label}: error must name the cfg(test) parse failure: {error}"
        );
    }
}

#[test]
fn negative_projection_preserves_executable_attribute_arguments() {
    let valid_wal = wal_recovery_source_fixture();
    let exact_repro = format!(
            "{valid_wal}\n#[tracing::instrument(skip_all, fields(opened = Database::new(path, cfg).is_ok()))]\nfn traced() {{}}\n"
        );
    let modules = vec![("ladybug.rs".to_string(), exact_repro)];
    let positive = production_ladybug_sources(&modules)
        .expect("positive projection must strip tracing::instrument");
    assert!(
        !positive[0].1.contains("tracing::instrument"),
        "positive projection must strip attribute: {}",
        positive[0].1
    );
    let negative = production_ladybug_negative_sources(&modules)
        .expect("negative projection must keep executable attribute");
    assert!(
        negative[0].1.contains("Database::new(path, cfg)"),
        "negative projection must preserve executable attribute argument: {}",
        negative[0].1
    );
    let Err(error) = check_wal_recovery_modules_contract(&modules) else {
        panic!("exact tracing::instrument repro must fail WAL census");
    };
    assert!(
        error.contains("every production open"),
        "error must name the single-opener invariant: {error}"
    );

    for (label, snippet) in [
            (
                "single-segment proc macro",
                "#[instrument(fields(opened = Database::new(path, cfg).is_ok()))]\nfn traced() {}\n",
            ),
            (
                "cfg_attr wrapping executable attribute",
                "#[cfg_attr(not(test), tracing::instrument(fields(opened = Database::new(path, cfg).is_ok())))]\nfn traced() {}\n",
            ),
            (
                "executable attribute before cfg(test)",
                "#[tracing::instrument(fields(opened = Database::new(path, cfg).is_ok()))]\n#[cfg(test)]\nfn sneaky() {}\n",
            ),
            (
                "doc macro expression",
                "#[doc = my_macro!(Database::new(path, cfg))]\nfn documented() {}\n",
            ),
        ] {
            let source = format!("{valid_wal}\n{snippet}");
            let case_modules = vec![("ladybug.rs".to_string(), source)];
            let Err(error) = check_wal_recovery_modules_contract(&case_modules) else {
                panic!("{label} must fail WAL census");
            };
            assert!(
                error.contains("every production open"),
                "{label}: error must name single-opener invariant: {error}"
            );
        }

    for (label, snippet) in [
            (
                "cfg(test) before executable attribute",
                "#[cfg(test)]\n#[tracing::instrument(fields(opened = Database::new(path, cfg).is_ok()))]\nfn real_test() {}\n",
            ),
            (
                "plain doc literal",
                "#[doc = \"Database::new(path, cfg)\"]\nconst DOC: &str = \"\";\n",
            ),
        ] {
            let source = format!("{valid_wal}\n{snippet}");
            let case_modules = vec![("ladybug.rs".to_string(), source)];
            check_wal_recovery_modules_contract(&case_modules)
                .unwrap_or_else(|error| panic!("{label} must pass WAL census: {error}"));
        }
}

#[test]
fn cfg_test_inline_const_and_async_move_blocks_preserve_following_statements() {
    let valid_wal = wal_recovery_source_fixture();
    let needle = "    Ok(Database::new(request.local_path, config)?)";
    assert!(
        valid_wal.contains(needle),
        "fixture must contain shared opener line"
    );

    for (label, snippet) in [
        (
            "inline const block without semicolon",
            "#[cfg(test)] const { () } Database::new(request.local_path, config);",
        ),
        (
            "inline const block with semicolon",
            "#[cfg(test)] const { () }; Database::new(request.local_path, config);",
        ),
        (
            "inline const block before parenthesized statement",
            "#[cfg(test)] const { () } (Database::new(request.local_path, config));",
        ),
        (
            "inline async move block without semicolon",
            "#[cfg(test)] async move { () } Database::new(request.local_path, config);",
        ),
        (
            "inline async/**/move block without semicolon",
            "#[cfg(test)] async/**/move/**/{ () } Database::new(request.local_path, config);",
        ),
        (
            "inline const/**/block without semicolon",
            "#[cfg(test)] const/**/{ () } Database::new(request.local_path, config);",
        ),
    ] {
        let source = valid_wal.replace(needle, &format!("    {snippet}\n{needle}"));
        let modules = vec![("ladybug.rs".to_string(), source)];
        for negative in [false, true] {
            let projection = if negative { "negative" } else { "positive" };
            let scanned = if negative {
                production_ladybug_negative_sources(&modules)
            } else {
                production_ladybug_sources(&modules)
            };
            let scanned = scanned
                .unwrap_or_else(|error| panic!("{label} ({projection}): scan failed: {error}"));
            let open_count = scanned[0].1.matches("Database::new(").count();
            assert_eq!(
                open_count, 2,
                "{label} ({projection}): expected both opens preserved, got: {}",
                scanned[0].1
            );
        }
        let Err(error) = check_wal_recovery_modules_contract(&modules) else {
            panic!("{label}: WAL census must reject added production open");
        };
        assert!(
            error.contains("every production open"),
            "{label}: error must name single-opener invariant: {error}"
        );
    }

    for (label, snippet, expected_kept, expected_dropped) in [
            (
                "inline const block method tail",
                "fn f() {\n    #[cfg(test)] const { 1 }.to_string(); pub fn keep() {}\n}\n",
                "keep",
                "to_string",
            ),
            (
                "inline const block internal open stripped",
                "fn f() {\n    #[cfg(test)] const { Database::new(request.local_path, config); } pub fn keep() {}\n}\n",
                "keep",
                "Database::new(",
            ),
            (
                "const item with brace initializer",
                "#[cfg(test)] const X: usize = { 1 + 2 }; pub fn keep() {}\n",
                "keep",
                "usize",
            ),
            (
                "const underscore item",
                "#[cfg(test)] const _: () = { () }; pub fn keep() {}\n",
                "keep",
                "const",
            ),
            (
                "const fn item",
                "#[cfg(test)] const fn helper() { let _ = Database::new(request.local_path, config); } pub fn keep() {}\n",
                "keep",
                "Database::new(",
            ),
            (
                "const/**/fn item",
                "#[cfg(test)] const/**/fn helper() { let _ = Database::new(request.local_path, config); } pub fn keep() {}\n",
                "keep",
                "Database::new(",
            ),
            (
                "const unsafe fn item",
                "#[cfg(test)] const unsafe fn helper() { let _ = Database::new(request.local_path, config); } pub fn keep() {}\n",
                "keep",
                "Database::new(",
            ),
            (
                "const async fn item",
                "#[cfg(test)] const async fn helper() { let _ = Database::new(request.local_path, config); } pub fn keep() {}\n",
                "keep",
                "Database::new(",
            ),
            (
                "const extern fn item",
                "#[cfg(test)] const extern \"C\" fn helper() { let _ = Database::new(request.local_path, config); } pub fn keep() {}\n",
                "keep",
                "Database::new(",
            ),
        ] {
            let modules = vec![("ladybug.rs".to_string(), snippet.to_string())];
            for negative in [false, true] {
                let projection = if negative { "negative" } else { "positive" };
                let scanned = if negative {
                    production_ladybug_negative_sources(&modules)
                } else {
                    production_ladybug_sources(&modules)
                };
                let scanned = scanned
                    .unwrap_or_else(|error| panic!("{label} ({projection}): scan failed: {error}"));
                assert!(
                    scanned[0].1.contains(expected_kept),
                    "{label} ({projection}): expected {expected_kept:?} preserved, got: {}",
                    scanned[0].1
                );
                assert!(
                    !scanned[0].1.contains(expected_dropped),
                    "{label} ({projection}): expected {expected_dropped:?} stripped, got: {}",
                    scanned[0].1
                );
            }
        }
}
