use super::*;
use crate::store::ladybug::tests::source_guards::support::part3::{
    bare_keyword_at, inline_mod_keyword_at, normalized_raw_ident,
};
use crate::store::ladybug::tests::source_guards::support::{
    keyword_at, matching_delim_end, reject_test_subtree_path_attribute, rust_ident_end,
    rust_literal_end, skip_rust_trivia, skip_rust_ws,
};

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

pub(in crate::store::ladybug::tests) fn previous_non_ws_byte(
    bytes: &[u8],
    pos: usize,
) -> Option<(usize, u8)> {
    let mut i = pos;
    while i > 0 && bytes[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    if i > 0 {
        Some((i - 1, bytes[i - 1]))
    } else {
        None
    }
}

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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::store::ladybug::tests) enum CfgDelimKind {
    Other,
    StructBody,
    EnumBody,
    FnParams,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::store::ladybug::tests) enum CfgDeclContext {
    Expr,
    TypeDecl,
    GenericParams,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::store::ladybug::tests) enum CfgPendingDecl {
    None,
    StructOrUnion,
    Enum,
    FnParams,
    GenericHeader,
}

#[derive(Clone, Copy)]
pub(in crate::store::ladybug::tests) struct CfgDelimFrame {
    pub(in crate::store::ladybug::tests) kind: CfgDelimKind,
    pub(in crate::store::ladybug::tests) pending_decl: CfgPendingDecl,
    pub(in crate::store::ladybug::tests) in_where: bool,
    pub(in crate::store::ladybug::tests) header_angle_depth: usize,
    pub(in crate::store::ladybug::tests) enum_expect_variant_brace: bool,
    pub(in crate::store::ladybug::tests) enum_in_discriminant: bool,
}

impl CfgDelimFrame {
    pub(in crate::store::ladybug::tests) fn new(kind: CfgDelimKind) -> Self {
        Self {
            kind,
            pending_decl: CfgPendingDecl::None,
            in_where: false,
            header_angle_depth: 0,
            enum_expect_variant_brace: false,
            enum_in_discriminant: false,
        }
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
