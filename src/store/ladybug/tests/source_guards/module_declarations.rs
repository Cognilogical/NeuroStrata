use crate::store::ladybug::tests::source_guards::{
    check_wal_recovery_modules_contract, production_ladybug_negative_sources,
    production_ladybug_sources, wal_recovery_source_fixture,
};

#[test]
fn production_scan_cfg_gated_test_modules_exclude_without_parse_errors() {
    let valid_wal = wal_recovery_source_fixture();
    let hidden = "#![cfg(test)]\n#[cfg_attr(test, allow(unused))]\nfn hidden() { let _ = Database::new(\"hidden\", cfg); }\n";
    let helper_production = format!("{valid_wal}\n#[cfg(test)]\nmod tests;\n");
    let mod_production =
        format!("{valid_wal}\n#[cfg(test)]\nmod tests;\n#[cfg(test)]\nmod alpha;\n");
    let cases = [
        (
            "helper.rs gated tests module",
            vec![
                ("ladybug.rs".to_string(), "pub mod helper;\n".to_string()),
                (
                    "ladybug/helper/tests/alpha.rs".to_string(),
                    hidden.to_string(),
                ),
                ("ladybug/helper/tests.rs".to_string(), hidden.to_string()),
                ("ladybug/helper.rs".to_string(), helper_production),
            ],
        ),
        (
            "helper/mod.rs gated tests and sibling alpha",
            vec![
                ("ladybug.rs".to_string(), "pub mod helper;\n".to_string()),
                ("ladybug/helper/alpha.rs".to_string(), hidden.to_string()),
                (
                    "ladybug/helper/tests/alpha.rs".to_string(),
                    hidden.to_string(),
                ),
                ("ladybug/helper/tests.rs".to_string(), hidden.to_string()),
                ("ladybug/helper/mod.rs".to_string(), mod_production),
            ],
        ),
    ];
    for (label, modules) in cases {
        check_wal_recovery_modules_contract(&modules).unwrap_or_else(|error| {
            panic!("{label}: cfg(test)-gated child modules must be excluded cleanly: {error}")
        });
        for negative in [false, true] {
            let projection = if negative { "negative" } else { "positive" };
            let production = if negative {
                production_ladybug_negative_sources(&modules)
            } else {
                production_ladybug_sources(&modules)
            };
            let production = production.unwrap_or_else(|error| {
                panic!("{label} ({projection}): production scan must succeed: {error}")
            });
            for (rel, code) in &production {
                assert!(
                    !rel.ends_with("tests.rs")
                        && !rel.ends_with("alpha.rs")
                        && !rel.ends_with("test.rs"),
                    "{label} ({projection}): cfg(test) child leaked into production: {rel}"
                );
                assert!(
                    !code.contains("hidden"),
                    "{label} ({projection}): hidden child contents leaked: {code}"
                );
            }
            assert!(
                production.iter().any(|(rel, _)| {
                    rel == "ladybug/helper.rs" || rel == "ladybug/helper/mod.rs"
                }),
                "{label} ({projection}): production parent module must remain"
            );
        }
    }
}

#[test]
fn production_scan_unconditional_tests_modules_remain_production_evidence() {
    let valid_wal = wal_recovery_source_fixture();
    let hidden = "#![cfg(test)]\n#[cfg_attr(test, allow(unused))]\nfn hidden() { let _ = Database::new(\"hidden\", cfg); }\n";

    let tests_rs = vec![
        ("ladybug.rs".to_string(), "pub mod tests;\n".to_string()),
        ("ladybug/tests.rs".to_string(), valid_wal.clone()),
    ];
    check_wal_recovery_modules_contract(&tests_rs)
        .expect("unconditionally declared tests.rs must remain production evidence");
    for negative in [false, true] {
        let projection = if negative { "negative" } else { "positive" };
        let production = if negative {
            production_ladybug_negative_sources(&tests_rs)
        } else {
            production_ladybug_sources(&tests_rs)
        };
        let production = production.expect("unconditional tests.rs");
        assert!(
            production.iter().any(|(rel, _)| rel == "ladybug/tests.rs"),
            "{projection}: unconditional tests.rs must not be excluded by path"
        );
    }

    let nested_tests = vec![
        ("ladybug.rs".to_string(), "pub mod tests;\n".to_string()),
        (
            "ladybug/tests/mod.rs".to_string(),
            "pub mod nested;\n".to_string(),
        ),
        ("ladybug/tests/nested.rs".to_string(), valid_wal.clone()),
    ];
    check_wal_recovery_modules_contract(&nested_tests)
        .expect("unconditional tests/nested.rs must remain production evidence");
    for negative in [false, true] {
        let projection = if negative { "negative" } else { "positive" };
        let production = if negative {
            production_ladybug_negative_sources(&nested_tests)
        } else {
            production_ladybug_sources(&nested_tests)
        };
        let production = production.expect("unconditional nested");
        let rels: Vec<&str> = production.iter().map(|(rel, _)| rel.as_str()).collect();
        assert!(
            rels.contains(&"ladybug/tests/mod.rs") && rels.contains(&"ladybug/tests/nested.rs"),
            "{projection}: unconditional nested test directory must not be excluded: {rels:?}"
        );
    }

    let non_collision = vec![
        (
            "ladybug.rs".to_string(),
            "#[cfg(test)]\nmod test;\npub mod tests;\n".to_string(),
        ),
        ("ladybug/test.rs".to_string(), hidden.to_string()),
        ("ladybug/tests.rs".to_string(), valid_wal.clone()),
    ];
    check_wal_recovery_modules_contract(&non_collision)
        .expect("cfg(test) mod test must not exclude unconditional tests.rs");
    for negative in [false, true] {
        let projection = if negative { "negative" } else { "positive" };
        let production = if negative {
            production_ladybug_negative_sources(&non_collision)
        } else {
            production_ladybug_sources(&non_collision)
        };
        let production = production.expect("non-collision");
        let rels: Vec<&str> = production.iter().map(|(rel, _)| rel.as_str()).collect();
        assert!(
            rels.contains(&"ladybug/tests.rs") && !rels.contains(&"ladybug/test.rs"),
            "{projection}: only cfg(test) mod test.rs may be excluded: {rels:?}"
        );
    }

    let helper_tests = vec![
        (
            "ladybug.rs".to_string(),
            "pub mod helper;\npub mod wal_recovery;\n".to_string(),
        ),
        (
            "ladybug/helper.rs".to_string(),
            "pub mod tests;\n".to_string(),
        ),
        (
            "ladybug/helper/tests.rs".to_string(),
            "fn extra_open() { let _ = Database::new(path, cfg); }\n".to_string(),
        ),
        ("ladybug/wal_recovery.rs".to_string(), valid_wal.clone()),
    ];
    let error = check_wal_recovery_modules_contract(&helper_tests).expect_err(
        "unconditional helper/tests.rs must not be excluded from the single-opener census",
    );
    assert!(
        error.contains("every production open"),
        "error must name the single-opener invariant: {error}"
    );
    for negative in [false, true] {
        let projection = if negative { "negative" } else { "positive" };
        let production = if negative {
            production_ladybug_negative_sources(&helper_tests)
        } else {
            production_ladybug_sources(&helper_tests)
        };
        let production = production.expect("exact repro production scan");
        assert!(
            production
                .iter()
                .any(|(rel, _)| rel == "ladybug/helper/tests.rs"),
            "{projection}: unconditional helper/tests.rs must remain production"
        );
    }

    let helper_with_wal = format!("pub mod tests;\n{valid_wal}");
    let unconditional_inner_attr = vec![
        ("ladybug.rs".to_string(), "pub mod helper;\n".to_string()),
        ("ladybug/helper.rs".to_string(), helper_with_wal),
        ("ladybug/helper/tests.rs".to_string(), hidden.to_string()),
    ];
    let error = production_ladybug_sources(&unconditional_inner_attr)
        .expect_err("unconditional child with test-only inner attrs must fail closed");
    assert!(
        error.to_ascii_lowercase().contains("cfg(test)"),
        "error must name cfg(test): {error}"
    );
}

#[test]
fn cfg_test_path_attribute_modules_fail_closed() {
    let valid_wal = wal_recovery_source_fixture();
    let exact_repro = vec![
        (
            "ladybug.rs".to_string(),
            "#[cfg(test)]\n#[path = \"ladybug/custom.rs\"]\nmod tests;\n".to_string(),
        ),
        ("ladybug/custom.rs".to_string(), valid_wal.clone()),
    ];
    let Err(error) = production_ladybug_sources(&exact_repro) else {
        panic!("exact #[cfg(test)] #[path = ...] repro must fail closed");
    };
    assert!(error.contains("path"), "error must name path: {error}");
    let Err(error) = production_ladybug_negative_sources(&exact_repro) else {
        panic!("negative projection must fail closed on #[path]");
    };
    assert!(error.contains("path"), "error must name path: {error}");
    let Err(error) = check_wal_recovery_modules_contract(&exact_repro) else {
        panic!("WAL census must fail closed on #[path]");
    };
    assert!(error.contains("path"), "error must name path: {error}");

    let cases = [
            (
                "path before cfg(test)",
                "#[path = \"ladybug/custom.rs\"]\n#[cfg(test)]\nmod tests;\n",
                "path",
            ),
            (
                "raw r#path attribute",
                "#[cfg(test)]\n#[r#path = \"ladybug/custom.rs\"]\nmod tests;\n",
                "path",
            ),
            (
                "cfg_attr path",
                "#[cfg(test)]\n#[cfg_attr(all(), path = \"ladybug/custom.rs\")]\nmod tests;\n",
                "cfg_attr",
            ),
            (
                "inline cfg(test) mod with path",
                "#[cfg(test)]\nmod tests {\n    #[path = \"custom.rs\"]\n    mod sub;\n}\n",
                "path",
            ),
            (
                "inline cfg(test) mod with cfg_attr path",
                "#[cfg(test)]\nmod tests {\n    #[cfg_attr(all(), path = \"custom.rs\")]\n    mod sub;\n}\n",
                "path",
            ),
            (
                "parent module with path",
                "#[path = \"other/mod.rs\"]\nmod helper {\n    #[cfg(test)]\n    mod tests;\n}\n",
                "path",
            ),
        ];
    for (label, root_source, expected) in cases {
        let modules = vec![
            ("ladybug.rs".to_string(), root_source.to_string()),
            ("ladybug/custom.rs".to_string(), valid_wal.clone()),
        ];
        let Err(error) = production_ladybug_sources(&modules) else {
            panic!("{label} must fail closed");
        };
        assert!(
            error.contains(expected),
            "{label}: expected error containing {expected:?}, got: {error}"
        );
    }

    let positive = vec![(
        "ladybug.rs".to_string(),
        format!("#[path::custom_attr]\n{valid_wal}"),
    )];
    check_wal_recovery_modules_contract(&positive)
        .expect("namespaced #[path::custom_attr] must not be rejected as #[path]");
}

#[test]
fn cfg_test_mutually_exclusive_module_declarations_retain_production_children() {
    let valid_wal = wal_recovery_source_fixture();
    let extra_open =
        "pub fn extra_open(path: &str, cfg: SystemConfig) { let _ = Database::new(path, cfg); }\n";
    let clean_child = "pub fn ok() {}\n";

    // Exact Codex Review 12 repro + reversed order + raw idents + nested inline module.
    for (label, root_src, child_rel) in [
            (
                "not(test) then test",
                format!("{valid_wal}\n#[cfg(not(test))] mod shared;\n#[cfg(test)] pub mod shared;\n"),
                "ladybug/shared.rs",
            ),
            (
                "test then not(test)",
                format!("{valid_wal}\n#[cfg(test)] pub mod shared;\n#[cfg(not(test))] mod shared;\n"),
                "ladybug/shared.rs",
            ),
            (
                "raw not(test) then plain test",
                format!("{valid_wal}\n#[cfg(not(test))] mod r#shared;\n#[cfg(test)] pub mod shared;\n"),
                "ladybug/shared.rs",
            ),
            (
                "plain not(test) then raw test",
                format!("{valid_wal}\n#[cfg(not(test))] mod shared;\n#[cfg(test)] pub mod r#shared;\n"),
                "ladybug/shared.rs",
            ),
            (
                "nested inline mutually exclusive",
                format!(
                    "{valid_wal}\nmod inner {{\n    #[cfg(not(test))] mod shared;\n    #[cfg(test)] pub mod shared;\n}}\n"
                ),
                "ladybug/inner/shared.rs",
            ),
        ] {
            let bad_modules = vec![
                ("ladybug.rs".to_string(), root_src.clone()),
                (child_rel.to_string(), extra_open.to_string()),
            ];
            let Err(error) = check_wal_recovery_modules_contract(&bad_modules) else {
                panic!("{label}: surviving production declaration must keep {child_rel}");
            };
            assert!(
                error.contains("every production open"),
                "{label}: expected single-opener error, got: {error}"
            );

            let ok_modules = vec![
                ("ladybug.rs".to_string(), root_src),
                (child_rel.to_string(), clean_child.to_string()),
            ];
            check_wal_recovery_modules_contract(&ok_modules)
                .unwrap_or_else(|error| panic!("{label}: clean child must pass: {error}"));
        }

    // Pure test-only declaration remains excluded.
    let test_only = vec![
        (
            "ladybug.rs".to_string(),
            format!("{valid_wal}\n#[cfg(test)] mod shared;\n"),
        ),
        ("ladybug/shared.rs".to_string(), extra_open.to_string()),
    ];
    check_wal_recovery_modules_contract(&test_only).expect("test-only module must remain excluded");

    // Ambiguous inline/external overlap must fail closed in both projections.
    for (label, root_src) in [
            (
                "inline prod vs external test",
                format!("{valid_wal}\n#[cfg(not(test))] mod shared {{ mod leaf; }}\n#[cfg(test)] mod shared;\n"),
            ),
            (
                "external prod vs inline test",
                format!("{valid_wal}\n#[cfg(not(test))] mod shared;\n#[cfg(test)] mod shared {{ mod sub; }}\n"),
            ),
        ] {
            let modules = vec![
                ("ladybug.rs".to_string(), root_src),
                ("ladybug/shared.rs".to_string(), clean_child.to_string()),
            ];
            for negative in [false, true] {
                let projection = if negative { "negative" } else { "positive" };
                let result = if negative {
                    production_ladybug_negative_sources(&modules)
                } else {
                    production_ladybug_sources(&modules)
                };
                let Err(error) = result else {
                    panic!("{label} ({projection}): ambiguous module ownership must fail closed");
                };
                assert!(
                    error.contains("ambiguous"),
                    "{label} ({projection}): expected ambiguous error, got: {error}"
                );
            }
        }

    // Disjoint inline children retain prod_leaf and exclude test_leaf.
    let disjoint = vec![
            (
                "ladybug.rs".to_string(),
                format!(
                    "{valid_wal}\n#[cfg(not(test))] mod shared {{ mod prod_leaf; }}\n#[cfg(test)] mod shared {{ mod test_leaf; }}\n"
                ),
            ),
            (
                "ladybug/shared/prod_leaf.rs".to_string(),
                "pub fn prod_marker() {}\n".to_string(),
            ),
            (
                "ladybug/shared/test_leaf.rs".to_string(),
                extra_open.to_string(),
            ),
        ];
    for negative in [false, true] {
        let projection = if negative { "negative" } else { "positive" };
        let retained = if negative {
            production_ladybug_negative_sources(&disjoint)
        } else {
            production_ladybug_sources(&disjoint)
        }
        .unwrap_or_else(|error| panic!("disjoint ({projection}): scan failed: {error}"));
        assert!(
            retained
                .iter()
                .any(|(rel, _)| rel == "ladybug/shared/prod_leaf.rs"),
            "disjoint ({projection}): prod_leaf.rs must be retained"
        );
        assert!(
            retained
                .iter()
                .all(|(rel, _)| rel != "ladybug/shared/test_leaf.rs"),
            "disjoint ({projection}): test_leaf.rs must be excluded"
        );
    }

    // Function-body mod statement must not spoof a module-level production declaration.
    let fn_spoof = vec![
        (
            "ladybug.rs".to_string(),
            format!("{valid_wal}\nfn f() {{ mod shared; }}\n#[cfg(test)] mod shared;\n"),
        ),
        ("ladybug/shared.rs".to_string(), extra_open.to_string()),
    ];
    check_wal_recovery_modules_contract(&fn_spoof)
        .expect("function-body mod must not retain #[cfg(test)] mod shared");
}
