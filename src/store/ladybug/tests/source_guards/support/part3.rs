use super::*;
use crate::store::ladybug::tests::source_guards::support::part2::{
    cfg_test_simple_comma_terminated, cfg_test_statement_start,
    collect_test_subtree_external_modules, consume_cfg_test_block_tail,
    find_cfg_test_control_body_start, is_union_item_header, previous_non_ws_byte, CfgDeclContext,
    CfgDelimFrame, CfgDelimKind, CfgPendingDecl,
};
use crate::store::ladybug::tests::source_guards::support::part4::production_ladybug_sources_with_macro_mode;
use crate::store::ladybug::tests::source_guards::support::{
    cfg_path_sep_end, cfg_test_macro_invocation_end, find_item_block_or_semi_end,
    find_item_semi_end, is_cfg_attribute_start, is_non_executable_attribute, keyword_at,
    matching_delim_end, parse_cfg_attribute_end, rust_ident_end, rust_literal_end,
    skip_rust_trivia, skip_rust_ws,
};

pub(in crate::store::ladybug::tests) fn find_cfg_test_statement_end(
    bytes: &[u8],
    start: usize,
    end: usize,
    decl_context: CfgDeclContext,
) -> Result<Option<usize>, String> {
    let in_type_decl = decl_context != CfgDeclContext::Expr;
    let in_generic_params = decl_context == CfgDeclContext::GenericParams;
    if !cfg_test_statement_start(bytes, start)? {
        return Ok(None);
    }
    let first_end = rust_ident_end(bytes, start);
    let first: &[u8] = first_end
        .map(|ident_end| &bytes[start..ident_end])
        .unwrap_or(b"");
    let is_if = first == b"if";
    let control =
        is_if || first == b"match" || first == b"for" || first == b"while" || first == b"loop";
    let unclosed = || format!("unclosed attributed #[cfg(test)] statement at byte {start}");
    let malformed = || format!("malformed attributed #[cfg(test)] statement at byte {start}");
    if control {
        let after_first = skip_rust_trivia(bytes, start + first.len())?;
        let mut j = if first == b"loop" {
            if bytes.get(after_first) != Some(&b'{') {
                return Err(malformed());
            }
            matching_delim_end(bytes, after_first, b'{', b'}')?.ok_or_else(unclosed)?
        } else {
            let body_open = find_cfg_test_control_body_start(
                bytes,
                after_first,
                end,
                first == b"for",
                is_if || first == b"while",
                start,
            )?;
            matching_delim_end(bytes, body_open, b'{', b'}')?.ok_or_else(unclosed)?
        };
        if is_if {
            loop {
                let k = skip_rust_trivia(bytes, j)?;
                if !keyword_at(bytes, k, b"else") {
                    break;
                }
                let after_else = skip_rust_trivia(bytes, k + 4)?;
                if keyword_at(bytes, after_else, b"if") {
                    let after_else_if = skip_rust_trivia(bytes, after_else + 2)?;
                    let body_open = find_cfg_test_control_body_start(
                        bytes,
                        after_else_if,
                        end,
                        false,
                        true,
                        start,
                    )?;
                    j = matching_delim_end(bytes, body_open, b'{', b'}')?.ok_or_else(unclosed)?;
                } else if bytes.get(after_else) == Some(&b'{') {
                    j = matching_delim_end(bytes, after_else, b'{', b'}')?.ok_or_else(unclosed)?;
                    break;
                } else {
                    return Err(malformed());
                }
            }
        }
        return consume_cfg_test_block_tail(bytes, j, end, start, false);
    }
    let is_colon_prefixed = matches!(bytes.get(start), Some(b) if b.is_ascii_alphabetic() || *b == b'_')
        && first_end.is_some_and(|ident_end| {
            let colon = skip_rust_ws(bytes, ident_end);
            bytes.get(colon) == Some(&b':')
                && bytes.get(skip_rust_ws(bytes, colon + 1)) != Some(&b':')
        });
    let is_type_decl = in_generic_params || (is_colon_prefixed && in_type_decl);
    let block_led = bytes.get(start) == Some(&b'{');
    let is_assignment = !in_generic_params
        && matches!(bytes.get(start), Some(b) if b.is_ascii_alphabetic() || *b == b'_')
        && first_end.is_some_and(|ident_end| {
            let eq = skip_rust_ws(bytes, ident_end);
            if bytes.get(eq) != Some(&b'=') {
                return false;
            }
            let after = skip_rust_ws(bytes, eq + 1);
            !matches!(bytes.get(after), Some(b'=') | Some(b'>'))
        });
    let allow_comma = !is_assignment
        && !(first == b"let"
            || first == b"return"
            || first == b"break"
            || first == b"continue"
            || first == b"move");
    let mut angle_depth = 0usize;
    let mut can_end_expr = false;
    let mut saw_ambiguous_comma_expr = false;
    let mut j = start;
    while j < end {
        j = skip_rust_trivia(bytes, j)?;
        if j >= end {
            break;
        }
        if let Some(lit_end) = rust_literal_end(bytes, j)? {
            j = lit_end.min(end);
            if angle_depth == 0 {
                can_end_expr = true;
            }
            continue;
        }
        if bytes[j].is_ascii_digit() {
            j += 1;
            while j < end
                && (bytes[j].is_ascii_alphanumeric()
                    || bytes[j] == b'_'
                    || (bytes[j] == b'.' && bytes.get(j + 1).is_some_and(|b| b.is_ascii_digit())))
            {
                j += 1;
            }
            if angle_depth == 0 {
                can_end_expr = true;
            }
            continue;
        }
        if bytes[j].is_ascii_alphabetic() || bytes[j] == b'_' {
            let Some(ident_end) = rust_ident_end(bytes, j) else {
                return Err(malformed());
            };
            let ident = &bytes[j..ident_end];
            let is_raw = ident.starts_with(b"r#");
            if !is_raw && ident == b"as" {
                return Err(format!(
                    "unsupported attributed #[cfg(test)] cast expression at byte {j}"
                ));
            }
            if angle_depth == 0 {
                can_end_expr = is_raw
                    || !matches!(
                        ident,
                        b"return"
                            | b"break"
                            | b"continue"
                            | b"move"
                            | b"let"
                            | b"if"
                            | b"else"
                            | b"match"
                            | b"for"
                            | b"while"
                            | b"loop"
                            | b"in"
                            | b"ref"
                            | b"mut"
                            | b"dyn"
                            | b"const"
                            | b"unsafe"
                            | b"async"
                            | b"try"
                            | b"yield"
                            | b"box"
                            | b"become"
                            | b"do"
                            | b"crate"
                            | b"super"
                    );
            }
            j = ident_end;
            continue;
        }
        match bytes[j] {
            b'=' if bytes.get(j + 1) == Some(&b'>') => {
                return Err(format!(
                    "unsupported attributed #[cfg(test)] match arm at byte {j}"
                ));
            }
            b'-' if angle_depth == 0 && !is_type_decl && bytes.get(j + 1) == Some(&b'>') => {
                saw_ambiguous_comma_expr = true;
                can_end_expr = false;
                j += 2;
                continue;
            }
            b'|' if angle_depth == 0 && !is_type_decl => {
                if !can_end_expr {
                    saw_ambiguous_comma_expr = true;
                }
                can_end_expr = false;
                j += 1;
                continue;
            }
            b'<' => {
                let turbofish = match previous_non_ws_byte(bytes, j) {
                    Some((colon, b':')) => {
                        matches!(previous_non_ws_byte(bytes, colon), Some((_, b':')))
                    }
                    _ => false,
                };
                if is_type_decl || angle_depth > 0 || turbofish {
                    angle_depth += 1;
                } else if !can_end_expr {
                    saw_ambiguous_comma_expr = true;
                }
                if angle_depth == 0 {
                    can_end_expr = false;
                }
                j += 1;
                continue;
            }
            b'>' => {
                let prev_arrow_or_fat = matches!(
                    previous_non_ws_byte(bytes, j),
                    Some((_, b'-')) | Some((_, b'='))
                );
                if angle_depth > 0 && !prev_arrow_or_fat {
                    angle_depth -= 1;
                    if angle_depth == 0 {
                        can_end_expr = true;
                    }
                } else if angle_depth == 0 {
                    if !prev_arrow_or_fat && in_generic_params && allow_comma {
                        return Ok(Some(j));
                    }
                    can_end_expr = false;
                }
                j += 1;
                continue;
            }
            b'(' => {
                j = matching_delim_end(bytes, j, b'(', b')')?.ok_or_else(unclosed)?;
                if angle_depth == 0 {
                    can_end_expr = true;
                }
                continue;
            }
            b'[' => {
                j = matching_delim_end(bytes, j, b'[', b']')?.ok_or_else(unclosed)?;
                if angle_depth == 0 {
                    can_end_expr = true;
                }
                continue;
            }
            b'{' => {
                j = matching_delim_end(bytes, j, b'{', b'}')?.ok_or_else(unclosed)?;
                if block_led && angle_depth == 0 {
                    return consume_cfg_test_block_tail(bytes, j, end, start, false);
                }
                if angle_depth == 0 {
                    can_end_expr = true;
                }
                continue;
            }
            b'?' => {
                if angle_depth == 0 {
                    can_end_expr = true;
                }
                j += 1;
                continue;
            }
            b'}' | b')' | b']' => {
                if angle_depth > 0 {
                    return Err(malformed());
                }
                if allow_comma {
                    return Ok(Some(j));
                }
                return Err(unclosed());
            }
            b';' => {
                if angle_depth > 0 {
                    return Err(malformed());
                }
                return Ok(Some(j + 1));
            }
            b',' if allow_comma && angle_depth == 0 => {
                if saw_ambiguous_comma_expr {
                    return Err(format!(
                            "unsupported attributed #[cfg(test)] comma-terminated expression at byte {j}"
                        ));
                }
                if is_colon_prefixed
                    || in_generic_params
                    || cfg_test_simple_comma_terminated(bytes, start, j)?
                {
                    return Ok(Some(j + 1));
                }
                return Err(format!(
                    "unsupported attributed #[cfg(test)] comma-terminated expression at byte {j}"
                ));
            }
            _ => {
                if angle_depth == 0 {
                    can_end_expr = false;
                }
            }
        }
        j += 1;
    }
    Err(unclosed())
}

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

pub(in crate::store::ladybug::tests) fn normalized_raw_ident(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes).into_owned();
    if let Some(stripped) = text.strip_prefix("r#") {
        stripped.to_string()
    } else {
        text
    }
}

pub(in crate::store::ladybug::tests) fn is_rust_non_path_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "as" | "async"
            | "await"
            | "break"
            | "const"
            | "continue"
            | "dyn"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "ref"
            | "return"
            | "Self"
            | "static"
            | "struct"
            | "trait"
            | "true"
            | "type"
            | "unsafe"
            | "use"
            | "where"
            | "while"
            | "abstract"
            | "become"
            | "box"
            | "do"
            | "final"
            | "macro"
            | "override"
            | "priv"
            | "try"
            | "typeof"
            | "unsized"
            | "virtual"
            | "yield"
    )
}

pub(in crate::store::ladybug::tests) fn is_valid_macro_path_segment(
    raw: &str,
    is_final: bool,
) -> bool {
    if let Some(stripped) = raw.strip_prefix("r#") {
        !matches!(stripped, "self" | "super" | "crate" | "Self")
    } else if is_rust_non_path_keyword(raw) {
        false
    } else {
        !(is_final && matches!(raw, "self" | "super" | "crate"))
    }
}

pub(in crate::store::ladybug::tests) fn inline_mod_keyword_at(bytes: &[u8], at: usize) -> bool {
    if !keyword_at(bytes, at, b"mod") {
        return false;
    }
    if at > 0 {
        let previous = bytes[at - 1];
        if previous.is_ascii_alphanumeric() || previous == b'_' {
            return false;
        }
        if previous == b'#'
            && at >= 2
            && bytes[at - 2] == b'r'
            && (at == 2 || !(bytes[at - 3].is_ascii_alphanumeric() || bytes[at - 3] == b'_'))
        {
            return false;
        }
    }
    true
}

pub(in crate::store::ladybug::tests) fn bare_keyword_at(
    bytes: &[u8],
    at: usize,
    keyword: &[u8],
) -> bool {
    if !keyword_at(bytes, at, keyword) {
        return false;
    }
    if at > 0 && (bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_') {
        return false;
    }
    if at >= 2
        && bytes[at - 1] == b'#'
        && bytes[at - 2] == b'r'
        && (at == 2 || !(bytes[at - 3].is_ascii_alphanumeric() || bytes[at - 3] == b'_'))
    {
        return false;
    }
    true
}

pub(in crate::store::ladybug::tests) fn is_validated_macro_path(segments: &[String]) -> bool {
    let Some(last) = segments.last().map(String::as_str) else {
        return false;
    };
    if !matches!(
        last,
        "format"
            | "format_args"
            | "vec"
            | "concat"
            | "println"
            | "print"
            | "eprintln"
            | "eprint"
            | "write"
            | "writeln"
            | "assert"
            | "assert_eq"
            | "assert_ne"
            | "debug_assert"
            | "debug_assert_eq"
            | "debug_assert_ne"
            | "matches"
            | "panic"
            | "unreachable"
            | "todo"
            | "dbg"
    ) {
        return false;
    }
    segments.len() == 1 || segments[0] == "std" || segments[0] == "core"
}

pub(in crate::store::ladybug::tests) fn skip_production_macro_rules_definition(
    bytes: &[u8],
    start: usize,
) -> Result<Option<usize>, String> {
    if !bare_keyword_at(bytes, start, b"macro_rules") {
        return Ok(None);
    }
    let mut j = skip_rust_trivia(bytes, start + "macro_rules".len())?;
    if bytes.get(j) != Some(&b'!') {
        return Ok(None);
    }
    j = skip_rust_trivia(bytes, j + 1)?;
    let Some(name_end) = rust_ident_end(bytes, j) else {
        return Err(format!(
            "malformed macro_rules definition missing name at byte {start}"
        ));
    };
    j = skip_rust_trivia(bytes, name_end)?;
    let (open, close) = match bytes.get(j) {
        Some(b'{') => (b'{', b'}'),
        Some(b'(') => (b'(', b')'),
        Some(b'[') => (b'[', b']'),
        _ => {
            return Err(format!(
                "malformed macro_rules definition missing delimiter at byte {start}"
            ));
        }
    };
    let mut end = matching_delim_end(bytes, j, open, close)?
        .ok_or_else(|| format!("unclosed macro_rules definition at byte {start}"))?;
    let after = skip_rust_ws(bytes, end);
    if bytes.get(after) == Some(&b';') {
        end = after + 1;
    }
    Ok(Some(end))
}

pub(in crate::store::ladybug::tests) fn production_macro_invocation_end(
    bytes: &[u8],
    start: usize,
) -> Result<Option<(usize, Vec<String>)>, String> {
    if start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
        return Ok(None);
    }
    if start >= 2
        && bytes[start - 1] == b'#'
        && bytes[start - 2] == b'r'
        && (start == 2 || !(bytes[start - 3].is_ascii_alphanumeric() || bytes[start - 3] == b'_'))
    {
        return Ok(None);
    }
    let Some(ident_end) = rust_ident_end(bytes, start) else {
        return Ok(None);
    };
    let first_raw = String::from_utf8_lossy(&bytes[start..ident_end]).into_owned();
    if !is_valid_macro_path_segment(&first_raw, false) {
        return Ok(None);
    }
    let mut last_raw = first_raw;
    let mut segments = vec![normalized_raw_ident(&bytes[start..ident_end])];
    let mut j = ident_end;
    loop {
        let sep = skip_rust_trivia(bytes, j)?;
        if let Some(next) = cfg_path_sep_end(bytes, sep) {
            if let Some(end) = rust_ident_end(bytes, next) {
                let raw = String::from_utf8_lossy(&bytes[next..end]).into_owned();
                if !is_valid_macro_path_segment(&raw, false) {
                    return Ok(None);
                }
                segments.push(normalized_raw_ident(&bytes[next..end]));
                last_raw = raw;
                j = end;
                continue;
            }
        }
        j = sep;
        break;
    }
    if !is_valid_macro_path_segment(&last_raw, true) {
        return Ok(None);
    }
    let bang = skip_rust_trivia(bytes, j)?;
    if bytes.get(bang) != Some(&b'!') {
        return Ok(None);
    }
    let delim = skip_rust_trivia(bytes, bang + 1)?;
    let (open, close) = match bytes.get(delim) {
        Some(b'{') => (b'{', b'}'),
        Some(b'(') => (b'(', b')'),
        Some(b'[') => (b'[', b']'),
        _ => return Ok(None),
    };
    let mut end = matching_delim_end(bytes, delim, open, close)?
        .ok_or_else(|| format!("unclosed macro invocation at byte {start}"))?;
    let after = skip_rust_ws(bytes, end);
    if bytes.get(after) == Some(&b';') {
        end = after + 1;
    }
    Ok(Some((end, segments)))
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
