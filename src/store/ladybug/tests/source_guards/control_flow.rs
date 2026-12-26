use crate::store::ladybug::tests::source_guards::source_masking::strip_rust_comments;
use crate::store::ladybug::tests::source_guards::{
    check_for_testing_uses_small_max_db_size, check_wal_recovery_modules_contract,
    production_ladybug_negative_sources, production_ladybug_sources, wal_recovery_source_fixture,
};

#[test]
fn cfg_test_control_flow_condition_blocks_fail_closed() {
    assert_eq!(
        strip_rust_comments("async/**/move/**/{ () }").expect("strips"),
        "async move { () }"
    );
    assert_eq!(
        strip_rust_comments("else/**/if").expect("strips"),
        "else if"
    );
    assert_eq!(
        strip_rust_comments("else/*\n*/if").expect("strips"),
        "else\nif"
    );

    let else_comment_repro = "pub fn for_testing() {\n    #[cfg(test)]\n    if false {} else/**/if true {\n        let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n        Self::with_system_config();\n    }\n}\n";
    let else_comment_prod =
        production_ladybug_sources(&[("ladybug.rs".to_string(), else_comment_repro.to_string())])
            .expect("else/**/if control must parse");
    let Err(error) = check_for_testing_uses_small_max_db_size(&else_comment_prod[0].1) else {
        panic!("else/**/if control must fail for_testing guard");
    };
    assert!(
        error.contains("max_db_size"),
        "else/**/if control error must name max_db_size: {error}"
    );

    let exact_repro = "pub fn for_testing() {\n    #[cfg(test)]\n    if { true } {\n        let cfg = SystemConfig::default().max_db_size(max_db_size).buffer_pool_size(buffer_pool_size);\n        Self::with_system_config();\n    }\n}\n";
    let repro_modules = vec![("ladybug.rs".to_string(), exact_repro.to_string())];
    let Err(error) = production_ladybug_sources(&repro_modules) else {
        panic!("exact if {{ true }} repro must fail closed");
    };
    assert!(
        error.to_ascii_lowercase().contains("cfg(test)"),
        "error must name cfg(test): {error}"
    );

    let if_true_control = exact_repro.replace("if { true }", "if true");
    let control_prod = production_ladybug_sources(&[("ladybug.rs".to_string(), if_true_control)])
        .expect("if true control must parse");
    let Err(error) = check_for_testing_uses_small_max_db_size(&control_prod[0].1) else {
        panic!("if true control must fail for_testing guard");
    };
    assert!(
        error.contains("max_db_size"),
        "if true control error must name max_db_size: {error}"
    );

    for (label, snippet) in [
        ("if block condition", "#[cfg(test)] if { true } { () }"),
        (
            "if negated block condition",
            "#[cfg(test)] if !{ false } { () }",
        ),
        (
            "if rhs block condition",
            "#[cfg(test)] if a && { true } { () }",
        ),
        (
            "if const block condition",
            "#[cfg(test)] if const { true } { () }",
        ),
        (
            "if unsafe block condition",
            "#[cfg(test)] if unsafe { true } { () }",
        ),
        (
            "if labeled block condition",
            "#[cfg(test)] if 'a: { true } { () }",
        ),
        (
            "if attr block condition",
            "#[cfg(test)] if #[allow(unused)] { true } { () }",
        ),
        (
            "if let struct pattern",
            "#[cfg(test)] if let Foo { a } = x { () }",
        ),
        (
            "if let block rhs",
            "#[cfg(test)] if let Some(x) = { opt } { () }",
        ),
        (
            "while block condition",
            "#[cfg(test)] while { true } { () }",
        ),
        (
            "match block scrutinee",
            "#[cfg(test)] match { x } { _ => () }",
        ),
        (
            "match closure return arrow",
            "#[cfg(test)] match |x: i32| -> i32 { x } { _ => () }",
        ),
        (
            "for block iterator",
            "#[cfg(test)] for x in { items } { () }",
        ),
        (
            "for struct pattern",
            "#[cfg(test)] for Foo { a } in items { () }",
        ),
        (
            "else if block condition",
            "#[cfg(test)] if false {} else if { true } { () }",
        ),
        (
            "else/**/if block condition",
            "#[cfg(test)] if false {} else/**/if { true } { () }",
        ),
    ] {
        let source = format!("fn f() {{\n    {snippet}\n}}\n");
        let modules = vec![("ladybug.rs".to_string(), source)];
        for negative in [false, true] {
            let projection = if negative { "negative" } else { "positive" };
            let scanned = if negative {
                production_ladybug_negative_sources(&modules)
            } else {
                production_ladybug_sources(&modules)
            };
            let Err(error) = scanned else {
                panic!("{label} ({projection}): must fail closed");
            };
            assert!(
                error.to_ascii_lowercase().contains("cfg(test)"),
                "{label} ({projection}): error must name cfg(test): {error}"
            );
        }
    }

    let valid_wal = wal_recovery_source_fixture();
    let needle = "    Ok(Database::new(request.local_path, config)?)";
    let following_block = valid_wal.replace(
            needle,
            &format!(
                "    #[cfg(test)] if true {{ () }} {{ Database::new(request.local_path, config); }}\n{needle}"
            ),
        );
    let Err(error) =
        check_wal_recovery_modules_contract(&[("ladybug.rs".to_string(), following_block)])
    else {
        panic!("following production block after if true must be preserved and rejected");
    };
    assert!(
        error.contains("every production open"),
        "error must name single-opener invariant: {error}"
    );

    for (label, snippet) in [
            (
                "if let range pattern and turbofish const block",
                "fn f() {\n    #[cfg(test)] if let 1..=3 = x { () } else if foo::<{ 1 }>() { () } else { () } pub fn keep() {}\n}\n",
            ),
            (
                "if cast with static lifetime",
                "fn f() {\n    #[cfg(test)] if x as &'static str == \"\" { () } pub fn keep() {}\n}\n",
            ),
            (
                "if raw match identifier",
                "fn f() {\n    #[cfg(test)] if r#match { () } pub fn keep() {}\n}\n",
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
                    .unwrap_or_else(|error| panic!("{label} ({projection}): must parse: {error}"));
                assert!(
                    scanned[0].1.contains("keep"),
                    "{label} ({projection}): expected keep preserved, got: {}",
                    scanned[0].1
                );
            }
        }
}

#[test]
fn cfg_test_match_arm_boundaries_fail_closed() {
    let valid_wal = wal_recovery_source_fixture();
    for (label, snippet) in [
            (
                "exact block-bodied match arm repro",
                "match value { #[cfg(test)] None => {} _ => { Database::new(path, cfg); } }",
            ),
            (
                "guarded match arm",
                "match value { #[cfg(test)] Some(x) if x > 0 => {} _ => { Database::new(path, cfg); } }",
            ),
            (
                "leading or-pattern match arm",
                "match value { #[cfg(test)] | None | Some(_) => {} _ => { Database::new(path, cfg); } }",
            ),
            (
                "inline const block pattern arm",
                "match value { #[cfg(test)] const { 1 } => {} _ => { Database::new(path, cfg); } }",
            ),
            (
                "inline const block or-pattern arm",
                "match value { #[cfg(test)] const { 1 } | const { 2 } => {} _ => { Database::new(path, cfg); } }",
            ),
            (
                "inline const block guarded arm",
                "match value { #[cfg(test)] const { 1 } if flag => {} _ => { Database::new(path, cfg); } }",
            ),
            (
                "inline const block range arm",
                "match value { #[cfg(test)] const { 1 }..=const { 2 } => {} _ => { Database::new(path, cfg); } }",
            ),
            (
                "brace macro pattern arm",
                "match value { #[cfg(test)] pat_mac! {} => {} _ => { Database::new(path, cfg); } }",
            ),
            (
                "brace macro guarded turbofish arm",
                "match value { #[cfg(test)] pat_mac! {} if foo::<u8, u16>() => { Database::new(path, cfg); } _ => {} }",
            ),
            (
                "inline const block guarded turbofish arm",
                "match value { #[cfg(test)] const { 1 } if foo::<u8, u16>() => { Database::new(path, cfg); } _ => {} }",
            ),
            (
                "brace macro guarded qualified path arm",
                "match value { #[cfg(test)] pat_mac! {} if <A<B, C> as Trait>::check() => { Database::new(path, cfg); } _ => {} }",
            ),
            (
                "comma-terminated match arm",
                "match value { #[cfg(test)] None => 1, _ => { Database::new(path, cfg); } }",
            ),
        ] {
            let source = format!("{valid_wal}\nfn production_extra() {{\n    {snippet}\n}}\n");
            let modules = vec![("ladybug.rs".to_string(), source)];
            for negative in [false, true] {
                let projection = if negative { "negative" } else { "positive" };
                let scanned = if negative {
                    production_ladybug_negative_sources(&modules)
                } else {
                    production_ladybug_sources(&modules)
                };
                let Err(error) = scanned else {
                    panic!("{label} ({projection}): match arm must fail closed");
                };
                assert!(
                    error.to_ascii_lowercase().contains("cfg(test)"),
                    "{label} ({projection}): error must name cfg(test): {error}"
                );
            }
        }

    for (label, snippet) in [
        (
            "non-test match arm control",
            "match value { #[cfg(not(test))] None => {} _ => { Database::new(path, cfg); } }",
        ),
        (
            "direct open control",
            "match value { None => {} _ => { Database::new(path, cfg); } }",
        ),
    ] {
        let source = format!("{valid_wal}\nfn production_extra() {{\n    {snippet}\n}}\n");
        let modules = vec![("ladybug.rs".to_string(), source)];
        let Err(error) = check_wal_recovery_modules_contract(&modules) else {
            panic!("{label}: WAL census must reject extra production open");
        };
        assert!(
            error.contains("every production open"),
            "{label}: error must name single-opener invariant: {error}"
        );
    }

    let nested_control = format!(
            "{valid_wal}\nfn production_extra() {{\n    match value {{ None => {{ #[cfg(test)] if true {{}} Database::new(path, cfg); }} _ => {{}} }}\n}}\n"
        );
    let nested_modules = vec![("ladybug.rs".to_string(), nested_control)];
    for negative in [false, true] {
        let projection = if negative { "negative" } else { "positive" };
        let scanned = if negative {
            production_ladybug_negative_sources(&nested_modules)
        } else {
            production_ladybug_sources(&nested_modules)
        }
        .unwrap_or_else(|error| panic!("nested block control ({projection}): {error}"));
        assert_eq!(
            scanned[0].1.matches("Database::new(").count(),
            2,
            "nested block control ({projection}) must preserve production open: {}",
            scanned[0].1
        );
    }
    let Err(error) = check_wal_recovery_modules_contract(&nested_modules) else {
        panic!("nested block control must reject extra production open");
    };
    assert!(
        error.contains("every production open"),
        "nested block control error must name single-opener invariant: {error}"
    );

    for (label, snippet) in [
            (
                "sequential if turbofish control",
                "fn production_extra() {\n    #[cfg(test)] if true {} if foo::<u8, u16>() { Database::new(path, cfg); }\n}\n",
            ),
            (
                "sequential if comparison control",
                "fn production_extra() {\n    #[cfg(test)] if true {} if a < b { Database::new(path, cfg); }\n}\n",
            ),
        ] {
            let source = format!("{valid_wal}\n{snippet}");
            let modules = vec![("ladybug.rs".to_string(), source)];
            for negative in [false, true] {
                let projection = if negative { "negative" } else { "positive" };
                let scanned = if negative {
                    production_ladybug_negative_sources(&modules)
                } else {
                    production_ladybug_sources(&modules)
                }
                .unwrap_or_else(|error| panic!("{label} ({projection}): {error}"));
                assert_eq!(
                    scanned[0].1.matches("Database::new(").count(),
                    2,
                    "{label} ({projection}) must preserve following if block open: {}",
                    scanned[0].1
                );
            }
            let Err(error) = check_wal_recovery_modules_contract(&modules) else {
                panic!("{label}: WAL census must reject extra production open");
            };
            assert!(
                error.contains("every production open"),
                "{label}: error must name single-opener invariant: {error}"
            );
        }
}

#[test]
fn cfg_test_struct_field_comparisons_preserve_following_fields() {
    let valid_wal = wal_recovery_source_fixture();
    for (label, snippet) in [
            (
                "exact struct-field comparison repro",
                "fn production_extra() {\n    let _ = State { #[cfg(test)] test: 1 < 2, db: Database::new(path, cfg), active: 2 > 1 };\n}\n",
            ),
            (
                "identifier struct-field comparison",
                "fn production_extra() {\n    let _ = State { #[cfg(test)] test: a < b, db: Database::new(path, cfg), active: c > d };\n}\n",
            ),
            (
                "true literal control",
                "fn production_extra() {\n    let _ = State { #[cfg(test)] test: true, db: Database::new(path, cfg), active: 2 > 1 };\n}\n",
            ),
            (
                "turbofish inside struct literal",
                "fn production_extra() {\n    let _ = State { #[cfg(test)] test: foo::<HashMap<u8, u16>>(), db: Database::new(path, cfg) };\n}\n",
            ),
            (
                "contextual union expression guard",
                "fn production_extra() {\n    if union { let _ = State { #[cfg(test)] test: 1 < 2, db: Database::new(path, cfg), active: 2 > 1 }; }\n}\n",
            ),
            (
                "nested struct const array literal",
                "struct Outer {\n    arr: [u8; { let _ = State { #[cfg(test)] test: 1 < 2, db: Database::new(path, cfg), active: 2 > 1 }; 1 }],\n}\n",
            ),
            (
                "enum discriminant struct literal",
                "enum Outer {\n    Disc = { let _ = State { #[cfg(test)] test: 1 < 2, db: Database::new(path, cfg), active: 2 > 1 }; 1 }\n}\n",
            ),
        ] {
            let source = format!("{valid_wal}\n{snippet}");
            let modules = vec![("ladybug.rs".to_string(), source)];
            for negative in [false, true] {
                let projection = if negative { "negative" } else { "positive" };
                let scanned = if negative {
                    production_ladybug_negative_sources(&modules)
                } else {
                    production_ladybug_sources(&modules)
                }
                .unwrap_or_else(|error| panic!("{label} ({projection}): scan failed: {error}"));
                let text = &scanned[0].1;
                assert!(
                    text.contains("db: Database::new(")
                        && !text.contains("1 < 2")
                        && !text.contains("a < b")
                        && !text.contains("HashMap"),
                    "{label} ({projection}): expected test field stripped and db preserved, got: {text}"
                );
            }
            let Err(error) = check_wal_recovery_modules_contract(&modules) else {
                panic!("{label}: WAL census must reject extra production open in db field");
            };
            assert!(
                error.contains("every production open"),
                "{label}: error must name single-opener invariant: {error}"
            );
        }

    for (label, snippet) in [
            (
                "qualified path in struct field",
                "fn extra() { let _ = State { #[cfg(test)] test: <HashMap<u8, u16> as Trait>::VALUE, db: Database::new(path, cfg) }; }",
            ),
            (
                "multi-arg closure in struct field",
                "fn extra() { let _ = State { #[cfg(test)] test: |x, y| x + y, db: Database::new(path, cfg) }; }",
            ),
            (
                "closure return type in struct field",
                "fn extra() { let _ = State { #[cfg(test)] test: |x| -> HashMap<u8, u16> { x }, db: Database::new(path, cfg) }; }",
            ),
            (
                "bit-shift in struct field",
                "fn extra() { let _ = State { #[cfg(test)] test: a << 1, db: Database::new(path, cfg), active: b >> 1 }; }",
            ),
        ] {
            let source = format!("{valid_wal}\n{snippet}\n");
            let modules = vec![("ladybug.rs".to_string(), source)];
            for negative in [false, true] {
                let projection = if negative { "negative" } else { "positive" };
                let scanned = if negative {
                    production_ladybug_negative_sources(&modules)
                } else {
                    production_ladybug_sources(&modules)
                };
                let Err(error) = scanned else {
                    panic!("{label} ({projection}): ambiguous struct field must fail closed");
                };
                assert!(
                    error.to_ascii_lowercase().contains("cfg(test)"),
                    "{label} ({projection}): error must name cfg(test): {error}"
                );
            }
        }

    for (label, snippet, expected_preserved, forbidden) in [
            (
                "generic struct with where clause",
                "struct Holder<F> where F: Fn(u8) -> u8 { #[cfg(test)] field: HashMap<String, usize>, production: HashMap<u8, u16>, }",
                "production",
                &["String", "usize"][..],
            ),
            (
                "struct-like enum variant",
                "enum Holder { Variant { #[cfg(test)] field: HashMap<String, usize>, production: u8 } }",
                "production",
                &["HashMap", "String", "usize"][..],
            ),
            (
                "union declaration",
                "union Holder { #[cfg(test)] field: std::mem::ManuallyDrop<HashMap<String, usize>>, production: u8 }",
                "production",
                &["ManuallyDrop", "HashMap", "String", "usize"][..],
            ),
            (
                "fn parameter list",
                "fn helper(#[cfg(test)] field: HashMap<String, usize>, production: u8) {}",
                "production",
                &["HashMap", "String", "usize"][..],
            ),
            (
                "generic param with trait bound commas",
                "struct Holder<#[cfg(test)] T: Trait<AlphaArg, BetaArg>, U> { production: u8 }",
                "production",
                &["Trait", "AlphaArg", "BetaArg"][..],
            ),
            (
                "final generic param before closing angle",
                "struct Holder<U, #[cfg(test)] T: Trait<AlphaArg, BetaArg>> { production: u8 }",
                "production",
                &["Trait", "AlphaArg", "BetaArg"][..],
            ),
            (
                "generic param default type",
                "struct Holder<#[cfg(test)] T = DefaultType<AlphaArg, BetaArg>, U> { production: u8 }",
                "production",
                &["DefaultType", "AlphaArg", "BetaArg"][..],
            ),
            (
                "const generic param",
                "struct Holder<#[cfg(test)] const N: usize, U> { production: u8 }",
                "production",
                &["const", "usize"][..],
            ),
            (
                "impl header generic param",
                "impl<#[cfg(test)] T: Trait<AlphaArg, BetaArg>, U> Holder<U> { fn production(&self) {} }",
                "production",
                &["Trait", "AlphaArg", "BetaArg"][..],
            ),
            (
                "trait header generic param",
                "trait Bound<#[cfg(test)] T: Trait<AlphaArg, BetaArg>, U> { fn production(&self); }",
                "production",
                &["Trait", "AlphaArg", "BetaArg"][..],
            ),
            (
                "type alias generic param",
                "type Alias<#[cfg(test)] T: Trait<AlphaArg, BetaArg>, U> = Production<U>;",
                "Production",
                &["Trait", "AlphaArg", "BetaArg"][..],
            ),
        ] {
            let modules = vec![("ladybug.rs".to_string(), snippet.to_string())];
            for negative in [false, true] {
                let projection = if negative { "negative" } else { "positive" };
                let scanned = if negative {
                    production_ladybug_negative_sources(&modules)
                } else {
                    production_ladybug_sources(&modules)
                }
                .unwrap_or_else(|error| panic!("{label} ({projection}): scan failed: {error}"));
                let text = &scanned[0].1;
                assert!(
                    text.contains(expected_preserved),
                    "{label} ({projection}): expected {expected_preserved:?} preserved, got: {text}"
                );
                for needle in forbidden {
                    assert!(
                        !text.contains(needle),
                        "{label} ({projection}): leaked test token {needle:?}: {text}"
                    );
                }
            }
        }

    let combined = format!(
            "{valid_wal}\nfn helper<#[cfg(test)] T: Trait<AlphaArg, BetaArg>, U>(#[cfg(test)] field: HashMap<String, usize>, production: U) {{\n    let _ = State {{ #[cfg(test)] test: 1 < 2, db: Database::new(path, cfg), active: 2 > 1 }};\n}}\n"
        );
    let combined_modules = vec![("ladybug.rs".to_string(), combined)];
    for negative in [false, true] {
        let projection = if negative { "negative" } else { "positive" };
        let scanned = if negative {
            production_ladybug_negative_sources(&combined_modules)
        } else {
            production_ladybug_sources(&combined_modules)
        }
        .unwrap_or_else(|error| panic!("combined ({projection}): scan failed: {error}"));
        let text = &scanned[0].1;
        assert!(
            text.contains("production")
                && text.contains("db: Database::new(")
                && !text.contains("Trait")
                && !text.contains("AlphaArg")
                && !text.contains("BetaArg")
                && !text.contains("HashMap")
                && !text.contains("1 < 2"),
            "combined ({projection}): unexpected projection: {text}"
        );
    }
    let Err(error) = check_wal_recovery_modules_contract(&combined_modules) else {
        panic!("combined fixture must reject extra production open in db field");
    };
    assert!(
        error.contains("every production open"),
        "combined fixture error must name single-opener invariant: {error}"
    );
}
