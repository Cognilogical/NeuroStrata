use super::rust_lexemes::{
    bare_keyword_at, matching_delim_end, previous_non_ws_byte, rust_ident_end, rust_literal_end,
    skip_rust_trivia, skip_rust_ws,
};
use super::*;

pub(in crate::store::ladybug::tests) fn skip_cfg_test_angle_group(
    bytes: &[u8],
    open: usize,
    end: usize,
) -> Result<usize, String> {
    let unclosed =
        || format!("unclosed attributed #[cfg(test)] generic argument list at byte {open}");
    let mut depth = 0usize;
    let mut j = open;
    while j < end {
        if let Some(lit_end) = rust_literal_end(bytes, j)? {
            j = lit_end.min(end);
            continue;
        }
        match bytes[j] {
            b'<' => depth += 1,
            b'>' => {
                let prev_arrow_or_fat = matches!(
                    previous_non_ws_byte(bytes, j),
                    Some((_, b'-')) | Some((_, b'='))
                );
                if !prev_arrow_or_fat {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Ok(j + 1);
                    }
                }
            }
            b'(' => {
                j = matching_delim_end(bytes, j, b'(', b')')?.ok_or_else(unclosed)?;
                continue;
            }
            b'[' => {
                j = matching_delim_end(bytes, j, b'[', b']')?.ok_or_else(unclosed)?;
                continue;
            }
            b'{' => {
                j = matching_delim_end(bytes, j, b'{', b'}')?.ok_or_else(unclosed)?;
                continue;
            }
            _ => {}
        }
        j += 1;
    }
    Err(unclosed())
}

pub(in crate::store::ladybug::tests) fn skip_cfg_test_operand(
    bytes: &[u8],
    start: usize,
    end: usize,
) -> Result<usize, String> {
    let malformed =
        || format!("malformed attributed #[cfg(test)] expression operand at byte {start}");
    let unclosed =
        || format!("unclosed attributed #[cfg(test)] expression operand at byte {start}");
    let mut j = skip_rust_ws(bytes, start);
    while j < end && matches!(bytes[j], b'-' | b'!' | b'*' | b'&' | b'+') {
        j = skip_rust_ws(bytes, j + 1);
    }
    if j >= end {
        return Err(malformed());
    }
    if matches!(bytes[j], b'(' | b'[' | b'{') {
        let (open, close) = match bytes[j] {
            b'(' => (b'(', b')'),
            b'[' => (b'[', b']'),
            _ => (b'{', b'}'),
        };
        j = matching_delim_end(bytes, j, open, close)?.ok_or_else(unclosed)?;
    } else if let Some(lit_end) = rust_literal_end(bytes, j)? {
        j = lit_end.min(end);
    } else if bytes[j].is_ascii_alphabetic() || bytes[j] == b'_' {
        let Some(ident_end) = rust_ident_end(bytes, j) else {
            return Err(malformed());
        };
        j = ident_end;
        loop {
            let k = skip_rust_ws(bytes, j);
            if bytes.get(k) == Some(&b':') && bytes.get(skip_rust_ws(bytes, k + 1)) == Some(&b':') {
                let second = skip_rust_ws(bytes, k + 1);
                let after = skip_rust_ws(bytes, second + 1);
                if bytes.get(after) == Some(&b'<') {
                    j = skip_cfg_test_angle_group(bytes, after, end)?;
                } else if let Some(next_end) = rust_ident_end(bytes, after) {
                    j = next_end;
                } else {
                    break;
                }
                continue;
            }
            break;
        }
    } else if bytes[j].is_ascii_digit() {
        j += 1;
        while j < end
            && (bytes[j].is_ascii_alphanumeric()
                || bytes[j] == b'_'
                || (bytes[j] == b'.' && bytes.get(j + 1).is_some_and(|b| b.is_ascii_digit())))
        {
            j += 1;
        }
    } else {
        return Err(malformed());
    }
    loop {
        let k = skip_rust_ws(bytes, j);
        if bytes.get(k) == Some(&b'.') {
            let m = skip_rust_ws(bytes, k + 1);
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
            continue;
        }
        if bytes.get(k) == Some(&b'?') {
            j = k + 1;
            continue;
        }
        if bytes.get(k) == Some(&b'(') {
            j = matching_delim_end(bytes, k, b'(', b')')?.ok_or_else(unclosed)?;
            continue;
        }
        if bytes.get(k) == Some(&b'[') {
            j = matching_delim_end(bytes, k, b'[', b']')?.ok_or_else(unclosed)?;
            continue;
        }
        break;
    }
    Ok(j)
}

pub(in crate::store::ladybug::tests) fn skip_cfg_test_type(
    bytes: &[u8],
    start: usize,
    end: usize,
) -> Result<usize, String> {
    let malformed = || format!("malformed attributed #[cfg(test)] cast type at byte {start}");
    let unclosed = || format!("unclosed attributed #[cfg(test)] cast type at byte {start}");
    let mut j = skip_rust_ws(bytes, start);
    loop {
        match bytes.get(j) {
            Some(b'&') | Some(b'*') => {
                j = skip_rust_ws(bytes, j + 1);
            }
            Some(b'\'') => {
                let ident_start = skip_rust_ws(bytes, j + 1);
                let Some(ident_end) = rust_ident_end(bytes, ident_start) else {
                    return Err(malformed());
                };
                j = skip_rust_ws(bytes, ident_end);
            }
            _ => break,
        }
    }
    if j >= end {
        return Err(malformed());
    }
    if bytes[j] == b'(' {
        j = matching_delim_end(bytes, j, b'(', b')')?.ok_or_else(unclosed)?;
    } else if bytes[j] == b'[' {
        j = matching_delim_end(bytes, j, b'[', b']')?.ok_or_else(unclosed)?;
    } else if bytes[j].is_ascii_alphabetic() || bytes[j] == b'_' {
        let Some(ident_end) = rust_ident_end(bytes, j) else {
            return Err(malformed());
        };
        j = ident_end;
        loop {
            let k = skip_rust_ws(bytes, j);
            if bytes.get(k) == Some(&b':') && bytes.get(skip_rust_ws(bytes, k + 1)) == Some(&b':') {
                let second = skip_rust_ws(bytes, k + 1);
                let after = skip_rust_ws(bytes, second + 1);
                if bytes.get(after) == Some(&b'<') {
                    j = skip_cfg_test_angle_group(bytes, after, end)?;
                } else if let Some(next_end) = rust_ident_end(bytes, after) {
                    j = next_end;
                } else {
                    break;
                }
                continue;
            }
            if bytes.get(k) == Some(&b'<') {
                j = skip_cfg_test_angle_group(bytes, k, end)?;
                continue;
            }
            if bytes.get(k) == Some(&b'(') {
                j = matching_delim_end(bytes, k, b'(', b')')?.ok_or_else(unclosed)?;
                continue;
            }
            break;
        }
    } else {
        return Err(malformed());
    }
    Ok(j)
}

pub(in crate::store::ladybug::tests) fn cfg_test_binary_op_len(
    bytes: &[u8],
    j: usize,
    end: usize,
) -> Option<usize> {
    let byte = *bytes.get(j)?;
    let next = if j + 1 < end {
        bytes.get(j + 1).copied()
    } else {
        None
    };
    match byte {
        b'=' => match next {
            Some(b'=') => Some(2),
            Some(b'>') => None,
            _ => Some(1),
        },
        b'!' => (next == Some(b'=')).then_some(2),
        b'<' => {
            if matches!(next, Some(b'=') | Some(b'<')) {
                Some(2)
            } else {
                Some(1)
            }
        }
        b'>' => {
            if matches!(next, Some(b'=') | Some(b'>')) {
                Some(2)
            } else {
                Some(1)
            }
        }
        b'&' => {
            if matches!(next, Some(b'&') | Some(b'=')) {
                Some(2)
            } else {
                Some(1)
            }
        }
        b'|' => {
            if matches!(next, Some(b'|') | Some(b'=')) {
                Some(2)
            } else {
                Some(1)
            }
        }
        b'+' | b'-' | b'*' | b'/' | b'%' | b'^' => {
            if next == Some(b'=') {
                Some(2)
            } else {
                Some(1)
            }
        }
        _ => None,
    }
}

pub(in crate::store::ladybug::tests) fn cfg_test_statement_start_binary_op(
    bytes: &[u8],
    j: usize,
    op_len: usize,
) -> bool {
    match bytes.get(j) {
        Some(b'-') | Some(b'*') => op_len == 1,
        Some(b'&') => op_len == 1 || (op_len == 2 && bytes.get(j + 1) == Some(&b'&')),
        Some(b'|') => op_len == 1 || (op_len == 2 && bytes.get(j + 1) == Some(&b'|')),
        _ => false,
    }
}

pub(in crate::store::ladybug::tests) fn is_union_item_header(
    bytes: &[u8],
    ident_end: usize,
) -> Result<bool, String> {
    let name_start = skip_rust_trivia(bytes, ident_end)?;
    let Some(name_end) = rust_ident_end(bytes, name_start) else {
        return Ok(false);
    };
    let after_name = skip_rust_trivia(bytes, name_end)?;
    Ok(matches!(bytes.get(after_name), Some(b'{' | b'<'))
        || bare_keyword_at(bytes, after_name, b"where"))
}
