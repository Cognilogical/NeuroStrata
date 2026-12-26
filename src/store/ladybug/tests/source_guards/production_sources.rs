use super::cfg_test_stripping::strip_cfg_test_modules_from_code_with_macro_mode_and_prod;
use super::module_discovery::read_ladybug_module_tree;
use super::source_masking::strip_rust_comments;
use super::*;

pub(in crate::store::ladybug::tests) fn module_logical_path(rel: &str) -> &str {
    rel.strip_suffix("/mod.rs")
        .or_else(|| rel.strip_suffix(".rs"))
        .unwrap_or(rel)
}

pub(in crate::store::ladybug::tests) fn module_logical_depth(rel: &str) -> usize {
    module_logical_path(rel).split('/').count()
}

pub(in crate::store::ladybug::tests) fn is_excluded_module_path(
    rel: &str,
    excluded: &[String],
) -> bool {
    excluded.iter().any(|prefix| {
        if prefix.ends_with('/') {
            rel.starts_with(prefix.as_str())
        } else {
            rel == prefix.as_str()
        }
    })
}

pub(in crate::store::ladybug::tests) fn module_child_base(rel: &str) -> String {
    if let Some(dir) = rel.strip_suffix("/mod.rs") {
        format!("{dir}/")
    } else if let Some(stem) = rel.strip_suffix(".rs") {
        format!("{stem}/")
    } else {
        format!("{rel}/")
    }
}

/// Filters a Ladybug module tree down to comment-stripped production
/// sources: every `#[cfg(test)]`-annotated item (modules, impls, fns,
/// consts, statics, structs, ...) and every externally declared
/// `#[cfg(test)]` module subtree are excluded.
pub(in crate::store::ladybug::tests) fn production_ladybug_sources(
    modules: &[(String, String)],
) -> Result<Vec<(String, String)>, String> {
    production_ladybug_sources_with_macro_mode(modules, true)
}

pub(in crate::store::ladybug::tests) fn production_ladybug_negative_sources(
    modules: &[(String, String)],
) -> Result<Vec<(String, String)>, String> {
    production_ladybug_sources_with_macro_mode(modules, false)
}

pub(in crate::store::ladybug::tests) fn production_ladybug_sources_with_macro_mode(
    modules: &[(String, String)],
    strip_opaque_macros: bool,
) -> Result<Vec<(String, String)>, String> {
    if modules.is_empty() {
        return Err("no Ladybug module sources found".to_string());
    }
    let mut order: Vec<usize> = (0..modules.len()).collect();
    order.sort_by(|&a, &b| {
        module_logical_depth(&modules[a].0)
            .cmp(&module_logical_depth(&modules[b].0))
            .then_with(|| modules[a].0.cmp(&modules[b].0))
    });
    let mut retained: Vec<(usize, String, String)> = Vec::new();
    let mut excluded: Vec<String> = Vec::new();
    let mut allowed: Vec<String> = Vec::new();
    if let Some(&root_idx) = order.first() {
        allowed.push(modules[root_idx].0.clone());
    }
    for idx in order {
        let (rel, src) = &modules[idx];
        if is_excluded_module_path(rel, &excluded) {
            continue;
        }
        if !allowed.iter().any(|allowed_rel| allowed_rel == rel) {
            return Err(format!(
                "orphan module file {rel}: not declared by any reachable module"
            ));
        }
        let commented = strip_rust_comments(src).map_err(|error| format!("{rel}: {error}"))?;
        let (code, external, prod_external) =
            strip_cfg_test_modules_from_code_with_macro_mode_and_prod(
                &commented,
                strip_opaque_macros,
            )
            .map_err(|error| format!("{rel}: {error}"))?;
        let base = module_child_base(rel);
        for external_path in &prod_external {
            for candidate in [
                format!("{base}{external_path}.rs"),
                format!("{base}{external_path}/mod.rs"),
            ] {
                if !allowed.iter().any(|allowed_rel| allowed_rel == &candidate) {
                    allowed.push(candidate);
                }
            }
        }
        for external_path in external {
            excluded.push(format!("{base}{external_path}.rs"));
            excluded.push(format!("{base}{external_path}/"));
        }
        if !code.trim().is_empty() {
            retained.push((idx, rel.clone(), code));
        }
    }
    if retained.is_empty() {
        return Err("no production Ladybug module sources found".to_string());
    }
    retained.sort_by_key(|(idx, _, _)| *idx);
    Ok(retained
        .into_iter()
        .map(|(_, rel, code)| (rel, code))
        .collect())
}

pub(in crate::store::ladybug::tests) fn production_ladybug_source_from_tree(
    root_file: &std::path::Path,
) -> Result<String, String> {
    let modules = read_ladybug_module_tree(root_file)?;
    let production = production_ladybug_sources(&modules)?;
    Ok(production
        .into_iter()
        .map(|(_, code)| code)
        .collect::<Vec<_>>()
        .join("\n"))
}

pub(in crate::store::ladybug::tests) fn production_ladybug_negative_source_from_tree(
    root_file: &std::path::Path,
) -> Result<String, String> {
    let modules = read_ladybug_module_tree(root_file)?;
    let production = production_ladybug_negative_sources(&modules)?;
    Ok(production
        .into_iter()
        .map(|(_, code)| code)
        .collect::<Vec<_>>()
        .join("\n"))
}
