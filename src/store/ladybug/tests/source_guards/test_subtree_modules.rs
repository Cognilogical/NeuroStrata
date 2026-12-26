use super::cfg_attributes::{bytes_contain_ident, cfg_attribute_bracket, cfg_path_sep_end};
use super::rust_lexemes::{
    inline_mod_keyword_at, matching_delim_end, normalized_raw_ident, rust_ident_end,
    rust_literal_end, skip_rust_ws,
};
use super::*;

pub(in crate::store::ladybug::tests) fn reject_test_subtree_path_attribute(
    bytes: &[u8],
    start: usize,
    end: usize,
) -> Result<Option<usize>, String> {
    let Some((bracket, _)) = cfg_attribute_bracket(bytes, start)? else {
        return Ok(None);
    };
    let close = matching_delim_end(bytes, bracket, b'[', b']')?
        .ok_or_else(|| format!("unclosed attribute at byte {start}"))?;
    if close > end {
        return Err(format!(
            "attribute at byte {start} escapes its module range"
        ));
    }
    let inner_start = skip_rust_ws(bytes, bracket + 1);
    let Some(ident_end) = rust_ident_end(bytes, inner_start) else {
        return Ok(Some(close));
    };
    let inner_end = close - 1;
    let raw_attr_name = &bytes[inner_start..ident_end];
    let attr_name = raw_attr_name.strip_prefix(b"r#").unwrap_or(raw_attr_name);
    let after_name = skip_rust_ws(bytes, ident_end);
    if attr_name == b"path" && cfg_path_sep_end(bytes, after_name).is_none() {
        return Err("unsupported #[path] module attribute".to_string());
    }
    if attr_name == b"cfg_attr" && bytes_contain_ident(bytes, ident_end, inner_end, b"path")? {
        return Err("unsupported cfg_attr path attribute inside #[cfg(test)] module".to_string());
    }
    Ok(Some(close))
}

pub(in crate::store::ladybug::tests) fn collect_test_subtree_external_modules(
    bytes: &[u8],
    start: usize,
    end: usize,
    prefix: &[String],
    out: &mut Vec<String>,
) -> Result<(), String> {
    let mut i = start;
    while i < end {
        if let Some(lit_end) = rust_literal_end(bytes, i)? {
            i = lit_end.min(end);
            continue;
        }
        if let Some(attr_end) = reject_test_subtree_path_attribute(bytes, i, end)? {
            i = attr_end;
            continue;
        }
        if inline_mod_keyword_at(bytes, i) {
            let after_mod = skip_rust_ws(bytes, i + 3);
            if let Some(name_end) = rust_ident_end(bytes, after_mod) {
                let name = normalized_raw_ident(&bytes[after_mod..name_end]);
                let after_name = skip_rust_ws(bytes, name_end);
                if bytes.get(after_name) == Some(&b';') {
                    let mut parts = prefix.to_vec();
                    parts.push(name);
                    out.push(parts.join("/"));
                    i = after_name + 1;
                    continue;
                }
                if bytes.get(after_name) == Some(&b'{') {
                    let close = matching_delim_end(bytes, after_name, b'{', b'}')?
                        .ok_or_else(|| format!("unclosed inline mod at byte {i}"))?;
                    if close > end {
                        return Err(format!("inline mod at byte {i} escapes its module range"));
                    }
                    let mut child_prefix = prefix.to_vec();
                    child_prefix.push(name);
                    collect_test_subtree_external_modules(
                        bytes,
                        after_name + 1,
                        close - 1,
                        &child_prefix,
                        out,
                    )?;
                    i = close;
                    continue;
                }
            }
        }
        if bytes[i] == b'(' {
            i = matching_delim_end(bytes, i, b'(', b')')?
                .ok_or_else(|| format!("unclosed attributed #[cfg(test)] item at byte {i}"))?;
            continue;
        }
        if bytes[i] == b'[' {
            i = matching_delim_end(bytes, i, b'[', b']')?
                .ok_or_else(|| format!("unclosed attributed #[cfg(test)] item at byte {i}"))?;
            continue;
        }
        if bytes[i] == b'{' {
            i = matching_delim_end(bytes, i, b'{', b'}')?
                .ok_or_else(|| format!("unclosed attributed #[cfg(test)] item at byte {i}"))?;
            continue;
        }
        i += 1;
    }
    Ok(())
}

pub(in crate::store::ladybug::tests) fn resolve_test_only_external_modules(
    test_external: Vec<String>,
    prod_external: &[String],
    prod_inline: &[String],
) -> Result<Vec<String>, String> {
    let mut resolved = Vec::new();
    for test_path in test_external {
        if prod_external.iter().any(|prod| prod == &test_path) {
            continue;
        }
        let test_prefix = format!("{test_path}/");
        if prod_external.iter().any(|prod| {
            let prod_prefix = format!("{prod}/");
            test_path.starts_with(&prod_prefix) || prod.starts_with(&test_prefix)
        }) || prod_inline
            .iter()
            .any(|prod| prod == &test_path || prod.starts_with(&test_prefix))
        {
            return Err(format!(
                "ambiguous production and #[cfg(test)] module subtree for '{test_path}'"
            ));
        }
        resolved.push(test_path);
    }
    Ok(resolved)
}
