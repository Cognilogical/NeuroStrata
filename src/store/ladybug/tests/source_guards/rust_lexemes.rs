use super::*;

pub(in crate::store::ladybug::tests) fn skip_rust_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

pub(in crate::store::ladybug::tests) fn starts_with_bytes_at(
    bytes: &[u8],
    at: usize,
    pat: &[u8],
) -> bool {
    bytes.get(at..at + pat.len()) == Some(pat)
}

pub(in crate::store::ladybug::tests) fn raw_string_end(
    bytes: &[u8],
    at: usize,
) -> Result<Option<usize>, String> {
    let mut j = at + 1;
    let mut hashes = 0usize;
    while j < bytes.len() && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b'"' {
        return Ok(None);
    }
    j += 1;
    while j < bytes.len() {
        if bytes[j] == b'"' {
            let mut seen = 0usize;
            while seen < hashes && j + 1 + seen < bytes.len() && bytes[j + 1 + seen] == b'#' {
                seen += 1;
            }
            if seen == hashes {
                return Ok(Some(j + 1 + hashes));
            }
        }
        j += 1;
    }
    Err("unterminated raw string literal".to_string())
}

pub(in crate::store::ladybug::tests) fn normal_string_end(
    bytes: &[u8],
    quote: usize,
) -> Result<usize, String> {
    let mut j = quote + 1;
    while j < bytes.len() {
        if bytes[j] == b'\\' {
            j += 2;
            continue;
        }
        if bytes[j] == b'"' {
            return Ok(j + 1);
        }
        j += 1;
    }
    Err("unterminated string literal".to_string())
}

pub(in crate::store::ladybug::tests) fn label_keyword_before_quote(
    bytes: &[u8],
    quote: usize,
) -> bool {
    let mut end = quote;
    while end > 0 && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
        start -= 1;
    }
    matches!(&bytes[start..end], b"break" | b"continue")
}

pub(in crate::store::ladybug::tests) fn char_literal_end(
    bytes: &[u8],
    quote: usize,
) -> Result<Option<usize>, String> {
    let j = quote + 1;
    if j >= bytes.len() {
        return Err("unterminated char literal".to_string());
    }
    if bytes[j] == b'\\' {
        let mut k = j + 2;
        while k < bytes.len() && k <= quote + 16 {
            if bytes[k] == b'\'' {
                return Ok(Some(k + 1));
            }
            if bytes[k] == b'\n' {
                return Err("unterminated char literal".to_string());
            }
            k += 1;
        }
        return Err("unterminated char literal".to_string());
    }
    let width = if bytes[j] < 0x80 {
        1
    } else if bytes[j] & 0xE0 == 0xC0 {
        2
    } else if bytes[j] & 0xF0 == 0xE0 {
        3
    } else if bytes[j] & 0xF8 == 0xF0 {
        4
    } else {
        1
    };
    if j + width < bytes.len() && bytes[j + width] == b'\'' {
        return Ok(Some(j + width + 1));
    }
    if bytes[j].is_ascii_alphabetic() || bytes[j] == b'_' {
        let mut k = j + 1;
        while k < bytes.len() && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_') {
            k += 1;
        }
        let lifetime_tail = k < bytes.len()
            && matches!(
                bytes[k],
                b' ' | b'\t'
                    | b'\n'
                    | b'\r'
                    | b'>'
                    | b','
                    | b')'
                    | b'+'
                    | b':'
                    | b']'
                    | b'='
                    | b'{'
                    | b'&'
            );
        let label_tail =
            k < bytes.len() && bytes[k] == b';' && label_keyword_before_quote(bytes, quote);
        if lifetime_tail || label_tail {
            return Ok(None);
        }
        return Err("unterminated char literal".to_string());
    }
    Err("unterminated char literal".to_string())
}

/// End of a Rust string/raw-string/char literal starting at `i`, if one
/// starts there. Lifetimes (`'a`) are not literals and return `Ok(None)`.
pub(in crate::store::ladybug::tests) fn rust_literal_end(
    bytes: &[u8],
    i: usize,
) -> Result<Option<usize>, String> {
    if i >= bytes.len() {
        return Ok(None);
    }
    if (bytes[i] == b'b' || bytes[i] == b'c') && i + 1 < bytes.len() {
        if bytes[i + 1] == b'r' {
            return raw_string_end(bytes, i + 1);
        }
        if bytes[i + 1] == b'"' {
            return normal_string_end(bytes, i + 1).map(Some);
        }
        if bytes[i + 1] == b'\'' {
            return char_literal_end(bytes, i + 1);
        }
        return Ok(None);
    }
    match bytes[i] {
        b'r' => raw_string_end(bytes, i),
        b'"' => normal_string_end(bytes, i).map(Some),
        b'\'' => char_literal_end(bytes, i),
        _ => Ok(None),
    }
}

pub(in crate::store::ladybug::tests) fn skip_rust_trivia(
    bytes: &[u8],
    mut pos: usize,
) -> Result<usize, String> {
    loop {
        pos = skip_rust_ws(bytes, pos);
        if bytes.get(pos) == Some(&b'/') && bytes.get(pos + 1) == Some(&b'/') {
            pos += 2;
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        if bytes.get(pos) == Some(&b'/') && bytes.get(pos + 1) == Some(&b'*') {
            pos += 2;
            let mut depth = 1usize;
            while pos < bytes.len() && depth > 0 {
                if bytes.get(pos) == Some(&b'/') && bytes.get(pos + 1) == Some(&b'*') {
                    depth += 1;
                    pos += 2;
                } else if bytes.get(pos) == Some(&b'*') && bytes.get(pos + 1) == Some(&b'/') {
                    depth -= 1;
                    pos += 2;
                } else {
                    pos += 1;
                }
            }
            if depth > 0 {
                return Err("unterminated block comment in attribute".to_string());
            }
            continue;
        }
        break;
    }
    Ok(pos)
}

pub(in crate::store::ladybug::tests) fn keyword_at(
    bytes: &[u8],
    at: usize,
    keyword: &[u8],
) -> bool {
    if !starts_with_bytes_at(bytes, at, keyword) {
        return false;
    }
    let after = at + keyword.len();
    after >= bytes.len() || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_')
}

pub(in crate::store::ladybug::tests) fn matching_delim_end(
    bytes: &[u8],
    open: usize,
    open_ch: u8,
    close_ch: u8,
) -> Result<Option<usize>, String> {
    let mut depth = 0usize;
    let mut k = open;
    while k < bytes.len() {
        if let Some(lit_end) = rust_literal_end(bytes, k)? {
            k = lit_end;
            continue;
        }
        if bytes[k] == open_ch {
            depth += 1;
        } else if bytes[k] == close_ch {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Ok(Some(k + 1));
            }
        }
        k += 1;
    }
    Ok(None)
}

pub(in crate::store::ladybug::tests) fn rust_ident_end(bytes: &[u8], at: usize) -> Option<usize> {
    let mut j = at;
    if bytes.get(j) == Some(&b'r') && bytes.get(j + 1) == Some(&b'#') {
        j += 2;
    }
    if j >= bytes.len() || !(bytes[j].is_ascii_alphabetic() || bytes[j] == b'_') {
        return None;
    }
    j += 1;
    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
        j += 1;
    }
    Some(j)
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

pub(in crate::store::ladybug::tests) fn normalized_raw_ident(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes).into_owned();
    if let Some(stripped) = text.strip_prefix("r#") {
        stripped.to_string()
    } else {
        text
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
