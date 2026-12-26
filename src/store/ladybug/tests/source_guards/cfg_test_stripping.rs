use super::cfg_attributes::{
    is_cfg_attribute_start, is_non_executable_attribute, parse_cfg_attribute_end,
};
use super::cfg_scan_state::{CfgDeclContext, CfgDelimFrame, CfgDelimKind, CfgPendingDecl};
use super::cfg_test_operand_skip::is_union_item_header;
use super::cfg_test_statement::{
    cfg_test_macro_invocation_end, cfg_test_statement_start, find_cfg_test_statement_end,
};
use super::macro_paths::{
    is_validated_macro_path, production_macro_invocation_end,
    skip_production_macro_rules_definition,
};
use super::rust_items::{find_item_block_or_semi_end, find_item_semi_end};
use super::rust_lexemes::{
    inline_mod_keyword_at, keyword_at, matching_delim_end, normalized_raw_ident,
    previous_non_ws_byte, rust_ident_end, rust_literal_end, skip_rust_trivia, skip_rust_ws,
};
use super::test_subtree_modules::{
    collect_test_subtree_external_modules, resolve_test_only_external_modules,
};
use super::*;

pub(in crate::store::ladybug::tests) fn parse_cfg_test_item(
    bytes: &[u8],
    attr_end: usize,
    decl_context: CfgDeclContext,
) -> Result<Option<(usize, Vec<String>)>, String> {
    let mut j = skip_rust_ws(bytes, attr_end);
    loop {
        j = skip_rust_trivia(bytes, j)?;
        if !is_cfg_attribute_start(bytes, j)? {
            break;
        }
        let (end, _, _) = parse_cfg_attribute_end(bytes, j)?
            .ok_or_else(|| format!("malformed #[cfg(test)] attribute at byte {j}"))?;
        j = end;
    }
    if j >= bytes.len() {
        return Err("malformed #[cfg(test)] item: unexpected end of input".to_string());
    }
    let mut saw_item_qualifier = false;
    loop {
        j = skip_rust_ws(bytes, j);
        if keyword_at(bytes, j, b"pub") {
            saw_item_qualifier = true;
            j = skip_rust_ws(bytes, j + 3);
            if bytes.get(j) == Some(&b'(') {
                j = matching_delim_end(bytes, j, b'(', b')')?
                    .ok_or_else(|| "malformed #[cfg(test)] visibility".to_string())?;
            }
            continue;
        }
        break;
    }
    loop {
        j = skip_rust_ws(bytes, j);
        if keyword_at(bytes, j, b"unsafe") {
            saw_item_qualifier = true;
            j += 6;
            continue;
        }
        if keyword_at(bytes, j, b"async") {
            let after = skip_rust_trivia(bytes, j + 5)?;
            if !saw_item_qualifier && keyword_at(bytes, after, b"move") {
                let after_move = skip_rust_trivia(bytes, after + 4)?;
                if bytes.get(after_move) == Some(&b'{') {
                    j = after_move;
                    break;
                }
            }
            saw_item_qualifier = true;
            j = after;
            continue;
        }
        if keyword_at(bytes, j, b"default") {
            saw_item_qualifier = true;
            j += 7;
            continue;
        }
        if keyword_at(bytes, j, b"extern") {
            let after = skip_rust_ws(bytes, j + 6);
            if keyword_at(bytes, after, b"crate") {
                break;
            }
            saw_item_qualifier = true;
            j = after;
            if bytes.get(j) == Some(&b'"') {
                j = rust_literal_end(bytes, j)?
                    .ok_or_else(|| "unclosed #[cfg(test)] extern ABI".to_string())?;
            }
            continue;
        }
        if keyword_at(bytes, j, b"const") {
            let after = skip_rust_trivia(bytes, j + 5)?;
            let is_const_extern_item = keyword_at(bytes, after, b"extern")
                && !keyword_at(bytes, skip_rust_trivia(bytes, after + 6)?, b"crate");
            if keyword_at(bytes, after, b"fn")
                || keyword_at(bytes, after, b"unsafe")
                || keyword_at(bytes, after, b"async")
                || is_const_extern_item
            {
                saw_item_qualifier = true;
                j = after;
                continue;
            }
            if !saw_item_qualifier && bytes.get(after) == Some(&b'{') {
                j = after;
                break;
            }
            if !saw_item_qualifier && decl_context == CfgDeclContext::GenericParams {
                let end = find_cfg_test_statement_end(bytes, after, bytes.len(), decl_context)?
                    .ok_or_else(|| {
                        format!(
                            "malformed attributed #[cfg(test)] const generic parameter at byte {j}"
                        )
                    })?;
                return Ok(Some((end, Vec::new())));
            }
            break;
        }
        break;
    }
    j = skip_rust_ws(bytes, j);
    if j >= bytes.len() {
        return Err("malformed #[cfg(test)] item: unexpected end of input".to_string());
    }
    for keyword in [
        b"let".as_slice(),
        b"if",
        b"match",
        b"for",
        b"while",
        b"loop",
        b"return",
        b"break",
        b"continue",
        b"move",
        b"true",
        b"false",
    ] {
        if keyword_at(bytes, j, keyword) {
            let end = find_cfg_test_statement_end(bytes, j, bytes.len(), decl_context)?
                .ok_or_else(|| {
                    format!("malformed attributed #[cfg(test)] statement at byte {j}")
                })?;
            return Ok(Some((end, Vec::new())));
        }
    }
    for keyword in [b"else".as_slice(), b"in", b"as", b"where", b"await"] {
        if keyword_at(bytes, j, keyword) {
            return Err(format!(
                "unsupported attributed #[cfg(test)] keyword at byte {j}: {}",
                String::from_utf8_lossy(keyword)
            ));
        }
    }
    if keyword_at(bytes, j, b"mod") {
        j = skip_rust_ws(bytes, j + 3);
        let name_start = j;
        let name_end = rust_ident_end(bytes, j)
            .ok_or_else(|| format!("malformed #[cfg(test)] mod item at byte {name_start}"))?;
        let name = normalized_raw_ident(&bytes[name_start..name_end]);
        j = skip_rust_ws(bytes, name_end);
        if bytes.get(j) == Some(&b';') {
            return Ok(Some((j + 1, vec![name])));
        }
        if bytes.get(j) == Some(&b'{') {
            let close = matching_delim_end(bytes, j, b'{', b'}')?
                .ok_or_else(|| "unclosed #[cfg(test)] mod item".to_string())?;
            let mut nested = Vec::new();
            let prefix = vec![name];
            collect_test_subtree_external_modules(bytes, j + 1, close - 1, &prefix, &mut nested)?;
            return Ok(Some((close, nested)));
        }
        return Err(format!("malformed #[cfg(test)] mod item at byte {j}"));
    }
    let block_items: &[&[u8]] = &[
        b"impl",
        b"fn",
        b"struct",
        b"enum",
        b"union",
        b"trait",
        b"macro_rules",
    ];
    for keyword in block_items {
        if keyword_at(bytes, j, keyword) {
            let end = find_item_block_or_semi_end(bytes, j + keyword.len())?.ok_or_else(|| {
                format!(
                    "malformed #[cfg(test)] {} item at byte {j}",
                    String::from_utf8_lossy(keyword)
                )
            })?;
            return Ok(Some((end, Vec::new())));
        }
    }
    let semi_items: &[&[u8]] = &[b"const", b"static", b"type", b"use", b"extern"];
    for keyword in semi_items {
        if keyword_at(bytes, j, keyword) {
            let end = find_item_semi_end(bytes, j + keyword.len())?.ok_or_else(|| {
                format!(
                    "malformed #[cfg(test)] {} item at byte {j}",
                    String::from_utf8_lossy(keyword)
                )
            })?;
            return Ok(Some((end, Vec::new())));
        }
    }
    if keyword_at(bytes, j, b"macro") {
        return Err(format!("unsupported #[cfg(test)] item 'macro' at byte {j}"));
    }
    if let Some(end) = cfg_test_macro_invocation_end(bytes, j)? {
        return Ok(Some((end, Vec::new())));
    }
    if cfg_test_statement_start(bytes, j)? {
        let end = find_cfg_test_statement_end(bytes, j, bytes.len(), decl_context)?
            .ok_or_else(|| format!("malformed attributed #[cfg(test)] statement at byte {j}"))?;
        return Ok(Some((end, Vec::new())));
    }
    Err(format!("unsupported #[cfg(test)] item at byte {j}"))
}

#[allow(clippy::too_many_arguments)]
pub(in crate::store::ladybug::tests) fn strip_cfg_test_range(
    bytes: &[u8],
    start: usize,
    end: usize,
    module_path: &mut Vec<String>,
    out: &mut Vec<u8>,
    external: &mut Vec<String>,
    prod_external: &mut Vec<String>,
    prod_inline: &mut Vec<String>,
    strip_opaque_macros: bool,
) -> Result<(), String> {
    let mut delim_stack = vec![CfgDelimFrame::new(CfgDelimKind::Other)];
    // A module declaration belongs to this module file unless a brace block
    // encloses it. Balanced delimiters would make the root-frame test
    // equivalent, but the scan also sees text whose delimiters do not
    // balance (test fixtures, partially stripped items), and a missed
    // declaration would hand the child module to the test-only declaration.
    let mut brace_depth = 0usize;
    let mut i = start;
    while i < end {
        if let Some(lit_end) = rust_literal_end(bytes, i)? {
            let capped = lit_end.min(end);
            out.extend_from_slice(&bytes[i..capped]);
            i = capped;
            continue;
        }
        let attr_start = is_cfg_attribute_start(bytes, i)?;
        if attr_start {
            let chain_start = i;
            let mut cursor = i;
            let mut saw_cfg_test = false;
            let mut executable_before_cfg_test: Vec<(usize, usize)> = Vec::new();
            let mut executable_all: Vec<(usize, usize)> = Vec::new();
            while let Some((attr_end, is_cfg_test, is_inner)) =
                parse_cfg_attribute_end(bytes, cursor)?
            {
                if attr_end > end {
                    return Err(format!(
                        "attribute at byte {cursor} escapes its module range"
                    ));
                }
                if is_cfg_test {
                    if is_inner {
                        return Err(format!(
                            "unsupported inner #[cfg(test)] attribute at byte {cursor}"
                        ));
                    }
                    saw_cfg_test = true;
                } else if !strip_opaque_macros
                    && !is_non_executable_attribute(bytes, cursor, attr_end)?
                {
                    executable_all.push((cursor, attr_end));
                    if !saw_cfg_test {
                        executable_before_cfg_test.push((cursor, attr_end));
                    }
                }
                cursor = attr_end;
                let next = skip_rust_trivia(bytes, cursor)?;
                if is_cfg_attribute_start(bytes, next)? {
                    cursor = next;
                    continue;
                }
                break;
            }
            if cursor > chain_start {
                if saw_cfg_test {
                    for (a_start, a_end) in executable_before_cfg_test {
                        out.extend_from_slice(&bytes[a_start..a_end]);
                        out.push(b'\n');
                    }
                    let decl_context = match delim_stack.last() {
                        Some(frame) if frame.header_angle_depth > 0 => {
                            CfgDeclContext::GenericParams
                        }
                        Some(frame)
                            if matches!(
                                frame.kind,
                                CfgDelimKind::StructBody | CfgDelimKind::FnParams
                            ) =>
                        {
                            CfgDeclContext::TypeDecl
                        }
                        _ => CfgDeclContext::Expr,
                    };
                    let (item_end, external_modules) =
                        parse_cfg_test_item(bytes, cursor, decl_context)?.ok_or_else(|| {
                            format!(
                                "malformed #[cfg(test)] item after attributes at byte {chain_start}"
                            )
                        })?;
                    if item_end > end {
                        return Err(format!(
                            "cfg(test) item at byte {chain_start} escapes its module range"
                        ));
                    }
                    for name in external_modules {
                        let mut parts = module_path.clone();
                        parts.push(name);
                        external.push(parts.join("/"));
                    }
                    i = item_end;
                    continue;
                }
                for (a_start, a_end) in executable_all {
                    out.extend_from_slice(&bytes[a_start..a_end]);
                    out.push(b'\n');
                }
                i = cursor;
                continue;
            }
        }
        if brace_depth == 0 && inline_mod_keyword_at(bytes, i) {
            let after_mod = skip_rust_ws(bytes, i + 3);
            if let Some(name_end) = rust_ident_end(bytes, after_mod) {
                let name = normalized_raw_ident(&bytes[after_mod..name_end]);
                let after_name = skip_rust_ws(bytes, name_end);
                if bytes.get(after_name) == Some(&b';') {
                    let mut parts = module_path.clone();
                    parts.push(name);
                    prod_external.push(parts.join("/"));
                    out.extend_from_slice(&bytes[i..after_name + 1]);
                    i = after_name + 1;
                    continue;
                }
                if bytes.get(after_name) == Some(&b'{') {
                    let close = matching_delim_end(bytes, after_name, b'{', b'}')?
                        .ok_or_else(|| format!("unclosed inline mod at byte {i}"))?;
                    if close > end {
                        return Err(format!("inline mod at byte {i} escapes its module range"));
                    }
                    let mut parts = module_path.clone();
                    parts.push(name.clone());
                    prod_inline.push(parts.join("/"));
                    out.extend_from_slice(&bytes[i..after_name + 1]);
                    module_path.push(name);
                    strip_cfg_test_range(
                        bytes,
                        after_name + 1,
                        close - 1,
                        module_path,
                        out,
                        external,
                        prod_external,
                        prod_inline,
                        strip_opaque_macros,
                    )?;
                    module_path.pop();
                    out.push(b'}');
                    i = close;
                    continue;
                }
            }
        }
        if let Some(def_end) = skip_production_macro_rules_definition(bytes, i)? {
            if !strip_opaque_macros {
                out.extend_from_slice(&bytes[i..def_end]);
            }
            i = def_end;
            continue;
        }
        if let Some((macro_end, segments)) = production_macro_invocation_end(bytes, i)? {
            if !is_validated_macro_path(&segments) {
                if !strip_opaque_macros {
                    out.extend_from_slice(&bytes[i..macro_end]);
                }
            } else {
                // Allowlisted macro invocation: preserve invocation bytes verbatim in both
                // projections instead of descending into argument tokens that may contain
                // #[cfg(test)] misinterpreted as real cfg attributes.
                out.extend_from_slice(&bytes[i..macro_end]);
            }
            i = macro_end;
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            if let Some(ident_end) = rust_ident_end(bytes, i) {
                let raw_ident = &bytes[i..ident_end];
                let is_raw = raw_ident.starts_with(b"r#");
                let is_union =
                    !is_raw && raw_ident == b"union" && is_union_item_header(bytes, ident_end)?;
                let top = delim_stack.last_mut().expect("root frame");
                if !is_raw {
                    match raw_ident {
                        b"struct" => {
                            if top.header_angle_depth == 0 && !top.in_where {
                                top.pending_decl = CfgPendingDecl::StructOrUnion;
                                top.in_where = false;
                            }
                        }
                        b"enum" => {
                            if top.header_angle_depth == 0 && !top.in_where {
                                top.pending_decl = CfgPendingDecl::Enum;
                                top.in_where = false;
                            }
                        }
                        b"union" if is_union => {
                            if top.header_angle_depth == 0 && !top.in_where {
                                top.pending_decl = CfgPendingDecl::StructOrUnion;
                                top.in_where = false;
                            }
                        }
                        b"fn" => {
                            if top.header_angle_depth == 0 && !top.in_where {
                                top.pending_decl = CfgPendingDecl::FnParams;
                                top.in_where = false;
                            }
                        }
                        b"impl" | b"trait" | b"type" => {
                            if top.header_angle_depth == 0 && !top.in_where {
                                top.pending_decl = CfgPendingDecl::GenericHeader;
                                top.in_where = false;
                            }
                        }
                        b"where" => {
                            if top.header_angle_depth == 0
                                && top.pending_decl != CfgPendingDecl::None
                            {
                                top.in_where = true;
                            }
                        }
                        _ => {
                            if top.kind == CfgDelimKind::EnumBody && !top.enum_in_discriminant {
                                top.enum_expect_variant_brace = true;
                            }
                        }
                    }
                } else if top.kind == CfgDelimKind::EnumBody && !top.enum_in_discriminant {
                    top.enum_expect_variant_brace = true;
                }
                out.extend_from_slice(raw_ident);
                i = ident_end;
                continue;
            }
        }
        let byte = bytes[i];
        out.push(byte);
        match byte {
            b'<' => {
                let top = delim_stack.last_mut().expect("root frame");
                if top.pending_decl != CfgPendingDecl::None {
                    top.header_angle_depth += 1;
                }
            }
            b'>' => {
                let prev_arrow_or_fat = matches!(
                    previous_non_ws_byte(bytes, i),
                    Some((_, b'-')) | Some((_, b'='))
                );
                let top = delim_stack.last_mut().expect("root frame");
                if top.pending_decl != CfgPendingDecl::None
                    && top.header_angle_depth > 0
                    && !prev_arrow_or_fat
                {
                    top.header_angle_depth -= 1;
                }
            }
            b';' => {
                let top = delim_stack.last_mut().expect("root frame");
                top.pending_decl = CfgPendingDecl::None;
                top.in_where = false;
                top.header_angle_depth = 0;
            }
            b',' => {
                let top = delim_stack.last_mut().expect("root frame");
                if top.kind == CfgDelimKind::EnumBody {
                    top.enum_expect_variant_brace = false;
                    top.enum_in_discriminant = false;
                }
            }
            b'=' => {
                let top = delim_stack.last_mut().expect("root frame");
                if top.kind == CfgDelimKind::EnumBody {
                    top.enum_expect_variant_brace = false;
                    top.enum_in_discriminant = true;
                }
                if top.pending_decl == CfgPendingDecl::GenericHeader && top.header_angle_depth == 0
                {
                    top.pending_decl = CfgPendingDecl::None;
                    top.in_where = false;
                }
            }
            b'(' => {
                let top = delim_stack.last_mut().expect("root frame");
                let child_kind = if top.header_angle_depth == 0
                    && top.pending_decl == CfgPendingDecl::FnParams
                {
                    top.pending_decl = CfgPendingDecl::None;
                    top.in_where = false;
                    CfgDelimKind::FnParams
                } else if top.header_angle_depth == 0
                    && top.pending_decl == CfgPendingDecl::StructOrUnion
                    && !top.in_where
                {
                    top.pending_decl = CfgPendingDecl::None;
                    CfgDelimKind::Other
                } else {
                    CfgDelimKind::Other
                };
                if top.kind == CfgDelimKind::EnumBody {
                    top.enum_expect_variant_brace = false;
                }
                delim_stack.push(CfgDelimFrame::new(child_kind));
            }
            b'[' => {
                let top = delim_stack.last_mut().expect("root frame");
                if top.kind == CfgDelimKind::EnumBody {
                    top.enum_expect_variant_brace = false;
                }
                delim_stack.push(CfgDelimFrame::new(CfgDelimKind::Other));
            }
            b'{' => {
                brace_depth += 1;
                let top = delim_stack.last_mut().expect("root frame");
                let child_kind = if top.header_angle_depth == 0
                    && top.pending_decl == CfgPendingDecl::StructOrUnion
                {
                    top.pending_decl = CfgPendingDecl::None;
                    top.in_where = false;
                    CfgDelimKind::StructBody
                } else if top.header_angle_depth == 0 && top.pending_decl == CfgPendingDecl::Enum {
                    top.pending_decl = CfgPendingDecl::None;
                    top.in_where = false;
                    CfgDelimKind::EnumBody
                } else if top.kind == CfgDelimKind::EnumBody
                    && top.enum_expect_variant_brace
                    && !top.enum_in_discriminant
                {
                    top.enum_expect_variant_brace = false;
                    CfgDelimKind::StructBody
                } else {
                    if top.header_angle_depth == 0 {
                        top.pending_decl = CfgPendingDecl::None;
                        top.in_where = false;
                    }
                    CfgDelimKind::Other
                };
                delim_stack.push(CfgDelimFrame::new(child_kind));
            }
            b')' | b']' | b'}' => {
                if byte == b'}' {
                    brace_depth = brace_depth.saturating_sub(1);
                }
                if delim_stack.len() > 1 {
                    delim_stack.pop();
                }
            }
            _ => {}
        }
        i += 1;
    }
    Ok(())
}

/// Removes every `#[cfg(test)]`-annotated item (modules, impls, fns,
/// consts, statics, structs, enums, traits, types, uses, ...) from
/// comment-stripped Rust code, returning the remaining code and the
/// fully qualified externally declared test-module paths relative to the
/// current module file.
#[allow(dead_code)]
pub(in crate::store::ladybug::tests) fn strip_cfg_test_modules_from_code(
    code: &str,
) -> Result<(String, Vec<String>), String> {
    strip_cfg_test_modules_from_code_with_macro_mode(code, true)
}

#[allow(dead_code)]
pub(in crate::store::ladybug::tests) fn strip_cfg_test_modules_from_code_with_macro_mode(
    code: &str,
    strip_opaque_macros: bool,
) -> Result<(String, Vec<String>), String> {
    let (out, external, _prod_external) =
        strip_cfg_test_modules_from_code_with_macro_mode_and_prod(code, strip_opaque_macros)?;
    Ok((out, external))
}

pub(in crate::store::ladybug::tests) fn strip_cfg_test_modules_from_code_with_macro_mode_and_prod(
    code: &str,
    strip_opaque_macros: bool,
) -> Result<(String, Vec<String>, Vec<String>), String> {
    let bytes = code.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut external = Vec::new();
    let mut prod_external = Vec::new();
    let mut prod_inline = Vec::new();
    let mut module_path = Vec::new();
    strip_cfg_test_range(
        bytes,
        0,
        bytes.len(),
        &mut module_path,
        &mut out,
        &mut external,
        &mut prod_external,
        &mut prod_inline,
        strip_opaque_macros,
    )?;
    let external = resolve_test_only_external_modules(external, &prod_external, &prod_inline)?;
    Ok((
        String::from_utf8_lossy(&out).into_owned(),
        external,
        prod_external,
    ))
}
