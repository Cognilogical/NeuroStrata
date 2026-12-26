use super::cfg_attributes::cfg_path_sep_end;
use super::cfg_scan_state::CfgDeclContext;
use super::cfg_test_block::{consume_cfg_test_block_tail, find_cfg_test_control_body_start};
use super::cfg_test_operand_skip::cfg_test_binary_op_len;
use super::macro_paths::is_valid_macro_path_segment;
use super::rust_lexemes::{
    keyword_at, matching_delim_end, previous_non_ws_byte, rust_ident_end, rust_literal_end,
    skip_rust_trivia, skip_rust_ws,
};
use super::*;

pub(in crate::store::ladybug::tests) fn cfg_test_macro_invocation_end(
    bytes: &[u8],
    start: usize,
) -> Result<Option<usize>, String> {
    let mut j = skip_rust_ws(bytes, start);
    if let Some(next) = cfg_path_sep_end(bytes, j) {
        j = next;
    }
    let mut raw_segments: Vec<String> = Vec::new();
    match rust_ident_end(bytes, j) {
        Some(end) => {
            let raw = String::from_utf8_lossy(&bytes[j..end]).into_owned();
            if !is_valid_macro_path_segment(&raw, false) {
                return Ok(None);
            }
            raw_segments.push(raw);
            j = skip_rust_ws(bytes, end);
        }
        None => return Ok(None),
    }
    loop {
        if let Some(next) = cfg_path_sep_end(bytes, j) {
            if let Some(end) = rust_ident_end(bytes, next) {
                let raw = String::from_utf8_lossy(&bytes[next..end]).into_owned();
                if !is_valid_macro_path_segment(&raw, false) {
                    return Ok(None);
                }
                raw_segments.push(raw);
                j = skip_rust_ws(bytes, end);
                continue;
            }
            return Ok(None);
        }
        break;
    }
    if let Some(last_raw) = raw_segments.last() {
        if !is_valid_macro_path_segment(last_raw, true) {
            return Ok(None);
        }
    } else {
        return Ok(None);
    }
    if bytes.get(j) != Some(&b'!') {
        return Ok(None);
    }
    j = skip_rust_ws(bytes, j + 1);
    let (open, close) = match bytes.get(j) {
        Some(&b'{') => (b'{', b'}'),
        Some(&b'(') => (b'(', b')'),
        Some(&b'[') => (b'[', b']'),
        _ => {
            return Err(format!(
                "malformed #[cfg(test)] macro invocation missing delimiter at byte {j}"
            ));
        }
    };
    let close_end = matching_delim_end(bytes, j, open, close)?
        .ok_or_else(|| format!("unclosed #[cfg(test)] macro invocation at byte {j}"))?;
    if open == b'{' {
        return consume_cfg_test_block_tail(bytes, close_end, bytes.len(), start, false);
    }
    let k = skip_rust_ws(bytes, close_end);
    if bytes.get(k) == Some(&b';') {
        return Ok(Some(k + 1));
    }
    if cfg_test_tail_continuation_start(bytes, k, bytes.len()) {
        return consume_cfg_test_block_tail(bytes, close_end, bytes.len(), start, true);
    }
    Err(format!(
        "malformed #[cfg(test)] macro invocation missing semicolon at byte {k}"
    ))
}

pub(in crate::store::ladybug::tests) fn cfg_test_tail_continuation_start(
    bytes: &[u8],
    j: usize,
    end: usize,
) -> bool {
    matches!(
        bytes.get(j),
        Some(b'.') | Some(b'?') | Some(b'(') | Some(b'[')
    ) || (keyword_at(bytes, j, b"as")
        && (j == 0 || !(bytes[j - 1].is_ascii_alphanumeric() || bytes[j - 1] == b'_')))
        || cfg_test_binary_op_len(bytes, j, end).is_some()
}

pub(in crate::store::ladybug::tests) fn cfg_test_statement_start(
    bytes: &[u8],
    j: usize,
) -> Result<bool, String> {
    let Some(&byte) = bytes.get(j) else {
        return Ok(false);
    };
    if byte.is_ascii_digit() || rust_literal_end(bytes, j)?.is_some() {
        return Ok(true);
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
            return Ok(true);
        }
    }
    for keyword in [b"else".as_slice(), b"in", b"as", b"where", b"await"] {
        if keyword_at(bytes, j, keyword) {
            return Ok(false);
        }
    }
    if byte.is_ascii_alphabetic() || byte == b'_' {
        let Some(ident_end) = rust_ident_end(bytes, j) else {
            return Ok(false);
        };
        let next = skip_rust_ws(bytes, ident_end);
        if let Some(&next_byte) = bytes.get(next) {
            if matches!(
                next_byte,
                b'.' | b':'
                    | b'('
                    | b'='
                    | b','
                    | b')'
                    | b';'
                    | b'?'
                    | b'['
                    | b']'
                    | b'{'
                    | b'!'
                    | b'+'
                    | b'-'
                    | b'*'
                    | b'/'
                    | b'%'
                    | b'<'
                    | b'>'
                    | b'&'
                    | b'|'
                    | b'^'
            ) {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    Ok(matches!(
        byte,
        b'&' | b'(' | b'[' | b'{' | b'*' | b'!' | b'-' | b'|' | b'?' | b',' | b'.' | b':' | b'+'
    ))
}

pub(in crate::store::ladybug::tests) fn cfg_test_simple_comma_terminated(
    bytes: &[u8],
    start: usize,
    comma: usize,
) -> Result<bool, String> {
    let mut j = skip_rust_ws(bytes, start);
    if matches!(
        bytes.get(j),
        Some(b'&') | Some(b'*') | Some(b'!') | Some(b'-') | Some(b'+')
    ) {
        j = skip_rust_ws(bytes, j + 1);
    }
    if j >= comma {
        return Ok(false);
    }
    let end = if bytes[j].is_ascii_alphabetic() || bytes[j] == b'_' {
        let Some(ident_end) = rust_ident_end(bytes, j) else {
            return Ok(false);
        };
        ident_end
    } else if bytes[j].is_ascii_digit() || rust_literal_end(bytes, j)?.is_some() {
        if let Some(lit_end) = rust_literal_end(bytes, j)? {
            lit_end.min(comma)
        } else {
            let mut k = j;
            while k < comma
                && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_' || bytes[k] == b'.')
            {
                k += 1;
            }
            k
        }
    } else {
        return Ok(false);
    };
    Ok(skip_rust_ws(bytes, end) == comma)
}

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
