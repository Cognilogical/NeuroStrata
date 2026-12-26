use super::cfg_test_operand_skip::{
    cfg_test_binary_op_len, cfg_test_statement_start_binary_op, skip_cfg_test_operand,
    skip_cfg_test_type,
};
use super::rust_lexemes::{
    bare_keyword_at, keyword_at, matching_delim_end, previous_non_ws_byte, rust_ident_end,
    rust_literal_end, skip_rust_trivia, skip_rust_ws,
};
use super::*;

pub(in crate::store::ladybug::tests) fn next_depth0_is_fat_arrow(
    bytes: &[u8],
    start: usize,
    end: usize,
    statement_start: usize,
) -> Result<bool, String> {
    let unclosed =
        || format!("unclosed attributed #[cfg(test)] expression at byte {statement_start}");
    let malformed =
        || format!("malformed attributed #[cfg(test)] expression at byte {statement_start}");
    let mut angle_depth = 0usize;
    let mut can_end_expr = false;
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
            b'(' => {
                let close = matching_delim_end(bytes, j, b'(', b')')?.ok_or_else(unclosed)?;
                if close > end {
                    return Err(unclosed());
                }
                if angle_depth == 0 {
                    can_end_expr = true;
                }
                j = close;
                continue;
            }
            b'[' => {
                let close = matching_delim_end(bytes, j, b'[', b']')?.ok_or_else(unclosed)?;
                if close > end {
                    return Err(unclosed());
                }
                if angle_depth == 0 {
                    can_end_expr = true;
                }
                j = close;
                continue;
            }
            b'{' => {
                let close = matching_delim_end(bytes, j, b'{', b'}')?.ok_or_else(unclosed)?;
                if close > end {
                    return Err(unclosed());
                }
                if angle_depth == 0 {
                    can_end_expr = true;
                }
                j = close;
                continue;
            }
            b'<' => {
                let turbofish = match previous_non_ws_byte(bytes, j) {
                    Some((colon, b':')) => {
                        matches!(previous_non_ws_byte(bytes, colon), Some((_, b':')))
                    }
                    _ => false,
                };
                if angle_depth > 0 || turbofish || !can_end_expr {
                    angle_depth += 1;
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
                    can_end_expr = false;
                }
                j += 1;
                continue;
            }
            b'?' => {
                if angle_depth == 0 {
                    can_end_expr = true;
                }
                j += 1;
                continue;
            }
            b'=' if bytes.get(j + 1) == Some(&b'>') => return Ok(true),
            b';' | b'}' | b')' | b']' => return Ok(false),
            b',' if angle_depth == 0 => return Ok(false),
            _ => {
                if angle_depth == 0 {
                    can_end_expr = false;
                }
                j += 1;
            }
        }
    }
    Ok(false)
}

pub(in crate::store::ladybug::tests) fn consume_cfg_test_block_tail(
    bytes: &[u8],
    start_after_block: usize,
    end: usize,
    statement_start: usize,
    allow_statement_start_tail: bool,
) -> Result<Option<usize>, String> {
    let malformed =
        || format!("malformed attributed #[cfg(test)] expression at byte {statement_start}");
    let unclosed =
        || format!("unclosed attributed #[cfg(test)] expression at byte {statement_start}");
    let mut j = skip_rust_ws(bytes, start_after_block);
    let mut continued = false;
    loop {
        j = skip_rust_ws(bytes, j);
        let Some(&byte) = bytes.get(j) else {
            break;
        };
        if byte == b'.' {
            let m = skip_rust_ws(bytes, j + 1);
            if !allow_statement_start_tail && !continued && bytes.get(m) == Some(&b'.') {
                break;
            }
            if let Some(ident_end) = rust_ident_end(bytes, m) {
                j = ident_end;
            } else if matches!(bytes.get(m), Some(b) if b.is_ascii_digit()) {
                let mut digits = m;
                while digits < end && bytes[digits].is_ascii_digit() {
                    digits += 1;
                }
                j = digits;
            } else {
                return Err(malformed());
            }
            continued = true;
            continue;
        }
        if byte == b'?' {
            j += 1;
            continued = true;
            continue;
        }
        if byte == b'(' {
            if !allow_statement_start_tail && !continued {
                break;
            }
            j = matching_delim_end(bytes, j, b'(', b')')?.ok_or_else(unclosed)?;
            continued = true;
            continue;
        }
        if byte == b'[' {
            if !allow_statement_start_tail && !continued {
                break;
            }
            j = matching_delim_end(bytes, j, b'[', b']')?.ok_or_else(unclosed)?;
            continued = true;
            continue;
        }
        if keyword_at(bytes, j, b"as") {
            let after = skip_rust_ws(bytes, j + 2);
            j = skip_cfg_test_type(bytes, after, end)?;
            continued = true;
            continue;
        }
        if let Some(op_len) = cfg_test_binary_op_len(bytes, j, end) {
            if !allow_statement_start_tail
                && !continued
                && cfg_test_statement_start_binary_op(bytes, j, op_len)
            {
                break;
            }
            let after = skip_rust_ws(bytes, j + op_len);
            j = skip_cfg_test_operand(bytes, after, end)?;
            continued = true;
            continue;
        }
        break;
    }
    let k = skip_rust_ws(bytes, j);
    if continued {
        if k < end && (bytes[k] == b';' || bytes[k] == b',') {
            return Ok(Some(k + 1));
        }
        if k < end && matches!(bytes[k], b'}' | b')' | b']') {
            return Ok(Some(k));
        }
        if k >= end {
            return Err(unclosed());
        }
        return Err(malformed());
    }
    if k < end && (bytes[k] == b';' || bytes[k] == b',') {
        return Ok(Some(k + 1));
    }
    let may_continue_match_arm = k < end
        && ((bytes[k] == b'=' && bytes.get(k + 1) == Some(&b'>'))
            || bytes[k] == b'|'
            || (bytes[k] == b'.' && bytes.get(skip_rust_ws(bytes, k + 1)) == Some(&b'.'))
            || bare_keyword_at(bytes, k, b"if"));
    if may_continue_match_arm && next_depth0_is_fat_arrow(bytes, k, end, statement_start)? {
        return Err(format!(
            "unsupported attributed #[cfg(test)] match arm at byte {k}"
        ));
    }
    Ok(Some(k))
}

pub(in crate::store::ladybug::tests) fn find_cfg_test_control_body_start(
    bytes: &[u8],
    header_start: usize,
    end: usize,
    is_for: bool,
    allow_let: bool,
    statement_start: usize,
) -> Result<usize, String> {
    let unclosed =
        || format!("unclosed attributed #[cfg(test)] statement at byte {statement_start}");
    let malformed =
        || format!("malformed attributed #[cfg(test)] statement at byte {statement_start}");
    let mut in_pattern = is_for;
    let mut angle_depth = 0usize;
    let mut can_end_expr = false;
    let mut j = header_start;
    while j < end {
        j = skip_rust_trivia(bytes, j)?;
        if j >= end {
            break;
        }
        if let Some(lit_end) = rust_literal_end(bytes, j)? {
            j = lit_end.min(end);
            if angle_depth == 0 {
                can_end_expr = !in_pattern;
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
                can_end_expr = !in_pattern;
            }
            continue;
        }
        match bytes[j] {
            b'(' => {
                j = matching_delim_end(bytes, j, b'(', b')')?.ok_or_else(unclosed)?;
                if angle_depth == 0 {
                    can_end_expr = !in_pattern;
                }
                continue;
            }
            b'[' => {
                j = matching_delim_end(bytes, j, b'[', b']')?.ok_or_else(unclosed)?;
                if angle_depth == 0 {
                    can_end_expr = !in_pattern;
                }
                continue;
            }
            b'{' => {
                if angle_depth > 0 {
                    j = matching_delim_end(bytes, j, b'{', b'}')?.ok_or_else(unclosed)?;
                    continue;
                }
                if in_pattern || !can_end_expr {
                    return Err(format!(
                            "unsupported attributed #[cfg(test)] control-flow condition block at byte {j}"
                        ));
                }
                return Ok(j);
            }
            b';' | b'}' | b')' | b']' => {
                return Err(malformed());
            }
            b'#' => {
                let bracket = skip_rust_trivia(bytes, j + 1)?;
                if bytes.get(bracket) == Some(&b'[') {
                    j = matching_delim_end(bytes, bracket, b'[', b']')?.ok_or_else(unclosed)?;
                    if angle_depth == 0 {
                        can_end_expr = false;
                    }
                    continue;
                }
                if angle_depth == 0 {
                    can_end_expr = false;
                }
                j += 1;
                continue;
            }
            b'-' if angle_depth == 0 && bytes.get(j + 1) == Some(&b'>') => {
                return Err(format!(
                    "unsupported attributed #[cfg(test)] control-flow header arrow at byte {j}"
                ));
            }
            b'<' => {
                let turbofish = match previous_non_ws_byte(bytes, j) {
                    Some((colon, b':')) => {
                        matches!(previous_non_ws_byte(bytes, colon), Some((_, b':')))
                    }
                    _ => false,
                };
                if angle_depth > 0 {
                    angle_depth += 1;
                } else if turbofish {
                    angle_depth = 1;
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
                        can_end_expr = !in_pattern;
                    }
                } else if angle_depth == 0 {
                    can_end_expr = false;
                }
                j += 1;
                continue;
            }
            b'\'' => {
                j += 1;
                if let Some(ident_end) = rust_ident_end(bytes, j) {
                    j = ident_end;
                }
                if angle_depth == 0 {
                    can_end_expr = false;
                }
                continue;
            }
            b'=' if angle_depth == 0 => {
                let prev_b = j.checked_sub(1).map(|p| bytes[p]);
                let next_b = bytes.get(j + 1).copied();
                let standalone_eq = !matches!(
                    prev_b,
                    Some(
                        b'!' | b'<'
                            | b'>'
                            | b'='
                            | b'+'
                            | b'-'
                            | b'*'
                            | b'/'
                            | b'%'
                            | b'&'
                            | b'|'
                            | b'^'
                            | b'.'
                    )
                ) && !matches!(next_b, Some(b'=' | b'>'));
                if in_pattern && standalone_eq {
                    in_pattern = false;
                }
                can_end_expr = false;
                j += 1;
                continue;
            }
            b'?' if angle_depth == 0 => {
                can_end_expr = !in_pattern;
                j += 1;
                continue;
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let Some(ident_end) = rust_ident_end(bytes, j) else {
                    return Err(malformed());
                };
                let ident = &bytes[j..ident_end];
                let is_raw = ident.starts_with(b"r#");
                j = ident_end;
                if angle_depth > 0 {
                    continue;
                }
                if is_raw {
                    can_end_expr = !in_pattern;
                } else if ident == b"let" && allow_let {
                    in_pattern = true;
                    can_end_expr = false;
                } else if ident == b"in" && is_for && in_pattern {
                    in_pattern = false;
                    can_end_expr = false;
                } else if matches!(
                    ident,
                    b"if"
                        | b"else"
                        | b"while"
                        | b"for"
                        | b"match"
                        | b"loop"
                        | b"unsafe"
                        | b"async"
                        | b"const"
                        | b"move"
                        | b"try"
                        | b"return"
                        | b"break"
                        | b"continue"
                        | b"yield"
                        | b"let"
                        | b"in"
                        | b"macro"
                        | b"macro_rules"
                        | b"fn"
                        | b"struct"
                        | b"enum"
                        | b"union"
                        | b"trait"
                        | b"impl"
                        | b"mod"
                        | b"static"
                        | b"use"
                        | b"extern"
                        | b"pub"
                        | b"where"
                        | b"do"
                        | b"box"
                        | b"become"
                ) {
                    return Err(format!(
                            "unsupported attributed #[cfg(test)] control-flow condition keyword at byte {j}: {}",
                            String::from_utf8_lossy(ident)
                        ));
                } else if matches!(
                    ident,
                    b"as" | b"mut" | b"ref" | b"dyn" | b"crate" | b"super"
                ) {
                    can_end_expr = false;
                } else {
                    can_end_expr = !in_pattern;
                }
                continue;
            }
            _ => {
                if angle_depth == 0 {
                    can_end_expr = false;
                }
                j += 1;
            }
        }
    }
    Err(unclosed())
}
