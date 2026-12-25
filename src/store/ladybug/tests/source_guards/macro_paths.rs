use crate::store::ladybug::tests::source_guards::{
    check_for_testing_uses_small_max_db_size, check_wal_recovery_source_contract,
    production_ladybug_negative_sources, production_ladybug_source_from_tree,
    production_ladybug_sources, production_macro_invocation_end, wal_recovery_source_fixture,
    write_temp_ladybug_tree,
};

#[test]
fn control_flow_negation_is_not_a_macro_invocation() {
    let valid_wal = wal_recovery_source_fixture();
    let extras = [
        "if !(Database::new(path, config).is_ok()) {}",
        "while !(Database::new(path, config).is_ok()) {}",
        "match !(Database::new(path, config).is_ok()) { _ => {} }",
        "return !(Database::new(path, config).is_ok());",
        "for _ in !(Database::new(path, config).is_ok()) {}",
        "else !{ let _ = Database::new(path, config); }",
        "impl Trait for ! { fn sneaky() { let _ = Database::new(path, config); } }",
    ];
    for extra in extras {
        let source = format!("{valid_wal}\n{extra}\n");
        let production = production_ladybug_sources(&[("ladybug.rs".to_string(), source)])
            .expect("production source readable");
        let text = production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("!(Database::new(path, config).is_ok())")
                || text.contains("let _ = Database::new(path, config);"),
            "control-flow negation must survive production filtering: {extra}"
        );
        let error = check_wal_recovery_source_contract(&text)
            .expect_err("control-flow negation must not hide an open");
        assert!(
            error.contains("every production open"),
            "error must name the single-opener invariant for {extra}: {error}"
        );
    }
    assert!(
        production_macro_invocation_end(b"self!(path, config)", 0)
            .expect("macro scan must not fail")
            .is_none(),
        "self! is not a macro invocation"
    );
}

#[test]
fn control_flow_macro_path_controls() {
    let body = "pub fn for_testing() { let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size); Self::with_system_config(); }";
    for (label, prefix) in [
        ("raw-keyword macro", "r#if!"),
        ("crate-path decoy macro", "crate::decoy!"),
        ("self-path decoy macro", "self::decoy!"),
        ("super-path decoy macro", "super::decoy!"),
    ] {
        let source = format!("pub fn other() {{}}\n{prefix} {{ {body} }}\n");
        let production = production_ladybug_sources(&[("ladybug.rs".to_string(), source)])
            .expect("production source readable");
        let text = production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains("for_testing"),
            "{label}: opaque macro must not supply positive evidence: {text}"
        );
        let error = check_for_testing_uses_small_max_db_size(&text)
            .expect_err("opaque macro must not satisfy for_testing guard");
        assert!(
            error.contains("for_testing exists"),
            "{label}: error must say production for_testing is missing: {error}"
        );
    }
}

#[test]
fn control_flow_macro_path_edge_cases_fail_closed() {
    for (label, source) in [
        ("standalone super", "super!(Database::new(path, config))"),
        ("standalone crate", "crate!(Database::new(path, config))"),
        (
            "non-raw keyword path",
            "foo::if!(Database::new(path, config))",
        ),
    ] {
        assert!(
            production_macro_invocation_end(source.as_bytes(), 0)
                .expect("macro scan must not fail")
                .is_none(),
            "{label}: invalid macro path must not be treated as a macro: {source}"
        );
        let fixture = format!(
            "{}\nfn extra() {{ {source}; }}\n",
            wal_recovery_source_fixture()
        );
        let production = production_ladybug_sources(&[("ladybug.rs".to_string(), fixture)])
            .expect("production source readable");
        let text = production
            .iter()
            .map(|(_, code)| code.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let error = check_wal_recovery_source_contract(&text).expect_err(&format!(
            "{label}: unclassified macro path must stay visible"
        ));
        assert!(
            error.contains("every production open"),
            "{label}: error must name the single-opener invariant: {error}"
        );
    }
    assert!(
        production_macro_invocation_end(b"r#if! { Database::new(path, config) }", 2)
            .expect("mid-raw-ident scan must not fail")
            .is_none(),
        "r#if scanned from the `if` offset must not be treated as a macro"
    );
}

#[test]
fn cfg_test_type_position_macro_braces_are_stripped_with_item_body() {
    let default_for_testing = "pub fn for_testing(local_path: impl Into<PathBuf>, dimensions: usize) -> Result<Self> { Self::with_system_config(local_path, SystemConfig::default(), dimensions) }";
    let spoof_body = "{ let max_db_size = 4; let buffer_pool_size = 4; let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size); let _ = cfg; }";

    // Codex Review 14.2 exact repro: return-type macro brace must be skipped.
    let repro_src = format!(
        "#[cfg(test)] fn helper() -> output_type!{{}} {spoof_body}\n{default_for_testing}\n"
    );
    let repro_tree = write_temp_ladybug_tree("type-pos-macro", &[("ladybug.rs", &repro_src)]);
    let tree_prod = production_ladybug_source_from_tree(&repro_tree.join("ladybug.rs"))
        .expect("tree scan succeeds");
    let _ = std::fs::remove_dir_all(&repro_tree);
    assert!(
        !tree_prod.contains("buffer_pool_size"),
        "tree production projection leaked test body: {tree_prod}"
    );
    assert!(
        check_for_testing_uses_small_max_db_size(&tree_prod).is_err(),
        "check_for_testing_uses_small_max_db_size must reject default for_testing"
    );

    let positive_cases = [
        (
            "exact-repro",
            format!("#[cfg(test)] fn helper() -> output_type!{{}} {spoof_body}\n"),
        ),
        (
            "qualified-spaced",
            format!("#[cfg(test)] fn helper() -> ::foo::bar!  {{ usize }} {spoof_body}\n"),
        ),
        (
            "raw-ident-nested",
            format!("#[cfg(test)] fn helper() -> r#type! {{ nested {{}} }} {spoof_body}\n"),
        ),
        (
            "where-clause-fn",
            format!("#[cfg(test)] fn helper<T>() where T: bound_macro!{{}} {spoof_body}\n"),
        ),
        (
            "struct-where-macro",
            "#[cfg(test)] struct S where T: bound!{} { max_db_size: i32, buffer_pool_size: i32 }\n"
                .to_string(),
        ),
        (
            "impl-trait-and-target-macro",
            format!("#[cfg(test)] impl trait_macro!{{}} for target_macro!{{}} {spoof_body}\n"),
        ),
        (
            "bodyless-semi",
            "#[cfg(test)] fn helper() -> output_type!{};\n".to_string(),
        ),
        (
            "rust2021-gen-macro",
            format!("#[cfg(test)] fn helper() -> gen!{{}} {spoof_body}\n"),
        ),
    ];
    for (label, gated_item) in positive_cases {
        let src = format!("{gated_item}{default_for_testing}\npub fn prod_marker() {{}}\n");
        let mods = [("ladybug.rs".to_string(), src)];
        for negative in [false, true] {
            let projection = if negative { "negative" } else { "positive" };
            let retained = if negative {
                production_ladybug_negative_sources(&mods)
            } else {
                production_ladybug_sources(&mods)
            }
            .unwrap_or_else(|error| panic!("{label} ({projection}): scan failed: {error}"));
            let text = &retained[0].1;
            assert!(
                text.contains("prod_marker"),
                "{label} ({projection}): production marker must survive: {text}"
            );
            assert!(
                !text.contains("buffer_pool_size") && !text.contains("max_db_size"),
                "{label} ({projection}): leaked test-only body: {text}"
            );
            if !negative && label != "bodyless-semi" {
                assert!(
                    check_for_testing_uses_small_max_db_size(text).is_err(),
                    "{label} ({projection}): spoofed guard must fail"
                );
            }
        }
    }

    // Never-type, lifetime, paren/bracket macros, and macro_rules! must stop at real item body.
    let control_cases = [
            ("never-fn", "#[cfg(test)] fn diverger() -> ! { let leaked_tok = 1; panic!() }\n"),
            (
                "ref-never-fn",
                "#[cfg(test)] fn ref_diverger<'a>() -> &'a ! { let leaked_tok = 1; panic!() }\n",
            ),
            (
                "static-ref-never-fn",
                "#[cfg(test)] fn static_ref_diverger() -> &'static ! { let leaked_tok = 1; panic!() }\n",
            ),
            (
                "impl-trait-for-never",
                "#[cfg(test)] impl Trait for ! { fn f() { let leaked_tok = 1; } }\n",
            ),
            (
                "impl-never",
                "#[cfg(test)] impl ! { fn f() { let leaked_tok = 1; } }\n",
            ),
            (
                "paren-macro-ret",
                "#[cfg(test)] fn paren_macro() -> output_type!() { let leaked_tok = 1; }\n",
            ),
            (
                "bracket-macro-ret",
                "#[cfg(test)] fn bracket_macro() -> output_type![] { let leaked_tok = 1; }\n",
            ),
            (
                "macro-rules",
                "#[cfg(test)] macro_rules! m { () => { let leaked_tok = 1; } }\n",
            ),
        ];
    for (label, gated_item) in control_cases {
        let src = format!("{gated_item}pub fn prod_marker() {{}}\n");
        let mods = [("ladybug.rs".to_string(), src)];
        for negative in [false, true] {
            let projection = if negative { "negative" } else { "positive" };
            let retained = if negative {
                production_ladybug_negative_sources(&mods)
            } else {
                production_ladybug_sources(&mods)
            }
            .unwrap_or_else(|error| panic!("{label} ({projection}): scan failed: {error}"));
            let text = &retained[0].1;
            assert!(
                text.contains("prod_marker"),
                "{label} ({projection}): following prod_marker was swallowed: {text}"
            );
            assert!(
                !text.contains("leaked_tok"),
                "{label} ({projection}): leaked test body token: {text}"
            );
        }
    }

    // Bodyless gated fn with type-position macro brace at EOF must fail closed.
    let truncated = [(
        "ladybug.rs".to_string(),
        "pub fn keep() {}\n#[cfg(test)] fn helper() -> output_type!{}".to_string(),
    )];
    let Err(pos_err) = production_ladybug_sources(&truncated) else {
        panic!("positive: bodyless macro-return fn at EOF must fail closed");
    };
    assert!(
        pos_err.contains("malformed"),
        "positive: expected malformed error, got: {pos_err}"
    );
    let Err(neg_err) = production_ladybug_negative_sources(&truncated) else {
        panic!("negative: bodyless macro-return fn at EOF must fail closed");
    };
    assert!(
        neg_err.contains("malformed"),
        "negative: expected malformed error, got: {neg_err}"
    );
}
