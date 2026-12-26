use super::rust_lexemes::rust_literal_end;
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::store::ladybug::tests) enum GuardTokKind {
    Ident,
    Literal,
    Punct,
}

pub(in crate::store::ladybug::tests) struct GuardTok {
    pub(in crate::store::ladybug::tests) kind: GuardTokKind,
    pub(in crate::store::ladybug::tests) text: String,
}

pub(in crate::store::ladybug::tests) fn guard_tokens(src: &str) -> Result<Vec<GuardTok>, String> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if byte == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if byte == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut depth = 1usize;
            i += 2;
            while i < bytes.len() && depth > 0 {
                if bytes.get(i) == Some(&b'/') && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes.get(i) == Some(&b'*') && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                return Err("unterminated block comment".to_string());
            }
            continue;
        }
        if let Some(end) = rust_literal_end(bytes, i)? {
            out.push(GuardTok {
                kind: GuardTokKind::Literal,
                text: String::from_utf8_lossy(&bytes[i..end]).into_owned(),
            });
            i = end;
            continue;
        }
        if byte == b'r'
            && bytes.get(i + 1) == Some(&b'#')
            && i + 2 < bytes.len()
            && (bytes[i + 2].is_ascii_alphabetic() || bytes[i + 2] == b'_')
        {
            let start = i + 2;
            i += 2;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(GuardTok {
                kind: GuardTokKind::Ident,
                text: String::from_utf8_lossy(&bytes[start..i]).into_owned(),
            });
            continue;
        }
        if byte.is_ascii_alphabetic() || byte == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(GuardTok {
                kind: GuardTokKind::Ident,
                text: String::from_utf8_lossy(&bytes[start..i]).into_owned(),
            });
            continue;
        }
        if byte.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric()
                    || bytes[i] == b'_'
                    || (bytes[i] == b'.'
                        && bytes.get(i + 1).is_some_and(|next| next.is_ascii_digit())))
            {
                i += 1;
            }
            out.push(GuardTok {
                kind: GuardTokKind::Literal,
                text: String::from_utf8_lossy(&bytes[start..i]).into_owned(),
            });
            continue;
        }
        out.push(GuardTok {
            kind: GuardTokKind::Punct,
            text: (byte as char).to_string(),
        });
        i += 1;
    }
    Ok(out)
}

pub(in crate::store::ladybug::tests) fn guard_needle_tokens(needle: &str) -> Vec<GuardTok> {
    guard_tokens(needle)
        .unwrap_or_else(|error| panic!("invalid static guard needle {needle:?}: {error}"))
}

pub(in crate::store::ladybug::tests) fn matching_brace_end_in_code(
    code: &str,
    open: usize,
) -> Option<usize> {
    let bytes = code.as_bytes();
    if bytes.get(open) != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut idx = open;
    while idx < bytes.len() {
        match bytes[idx] {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx + 1);
                }
            }
            _ => {}
        }
        idx += 1;
    }
    None
}

pub(in crate::store::ladybug::tests) fn guard_matching_brace_end(
    tokens: &[GuardTok],
    open: usize,
) -> Option<usize> {
    if tokens
        .get(open)
        .map(|tok| tok.kind != GuardTokKind::Punct || tok.text != "{")
        != Some(false)
    {
        return None;
    }
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open) {
        if tok.kind != GuardTokKind::Punct {
            continue;
        }
        if tok.text == "{" {
            depth += 1;
        } else if tok.text == "}" {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(idx + 1);
            }
        }
    }
    None
}

pub(in crate::store::ladybug::tests) fn guard_find_sequence(
    tokens: &[GuardTok],
    needle: &str,
) -> Option<usize> {
    let seq = guard_needle_tokens(needle);
    if seq.is_empty() || seq.len() > tokens.len() {
        return None;
    }
    (0..=tokens.len() - seq.len()).find(|&idx| {
        tokens[idx..idx + seq.len()]
            .iter()
            .zip(seq.iter())
            .all(|(left, right)| left.kind == right.kind && left.text == right.text)
    })
}

pub(in crate::store::ladybug::tests) fn guard_count_sequence(
    tokens: &[GuardTok],
    needle: &str,
) -> usize {
    let seq = guard_needle_tokens(needle);
    if seq.is_empty() || seq.len() > tokens.len() {
        return 0;
    }
    let mut count = 0usize;
    let mut idx = 0usize;
    while idx + seq.len() <= tokens.len() {
        if tokens[idx..idx + seq.len()]
            .iter()
            .zip(seq.iter())
            .all(|(left, right)| left.kind == right.kind && left.text == right.text)
        {
            count += 1;
            idx += seq.len();
        } else {
            idx += 1;
        }
    }
    count
}

pub(in crate::store::ladybug::tests) fn guard_tokens_contain(
    tokens: &[GuardTok],
    needle: &str,
) -> bool {
    match needle {
        "enableChecksums" => {
            return tokens.windows(4).any(|window| {
                window[0].kind == GuardTokKind::Ident
                    && window[0].text == "contains"
                    && window[1].kind == GuardTokKind::Punct
                    && window[1].text == "("
                    && window[2].kind == GuardTokKind::Literal
                    && window[2].text == "\"enableChecksums\""
                    && window[3].kind == GuardTokKind::Punct
                    && window[3].text == ")"
            });
        }
        "CHECKPOINT;" => {
            return tokens.windows(4).any(|window| {
                window[0].kind == GuardTokKind::Ident
                    && window[0].text == "query"
                    && window[1].kind == GuardTokKind::Punct
                    && window[1].text == "("
                    && window[2].kind == GuardTokKind::Literal
                    && window[2].text == "\"CHECKPOINT;\""
                    && window[3].kind == GuardTokKind::Punct
                    && window[3].text == ")"
            });
        }
        "force_checkpoint_on_close=false" => {
            return tokens.windows(4).any(|window| {
                window[0].kind == GuardTokKind::Ident
                    && window[0].text == "query"
                    && window[1].kind == GuardTokKind::Punct
                    && window[1].text == "("
                    && window[2].kind == GuardTokKind::Literal
                    && window[2].text == "\"CALL force_checkpoint_on_close=false\""
                    && window[3].kind == GuardTokKind::Punct
                    && window[3].text == ")"
            });
        }
        _ => {}
    }
    let seq = guard_needle_tokens(needle);
    if seq.is_empty() || seq.len() > tokens.len() {
        return false;
    }
    tokens.windows(seq.len()).any(|window| {
        window
            .iter()
            .zip(seq.iter())
            .all(|(left, right)| left.kind == right.kind && left.text == right.text)
    })
}
