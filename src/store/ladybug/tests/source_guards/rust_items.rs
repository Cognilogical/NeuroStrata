use super::macro_paths::is_valid_macro_path_segment;
use super::rust_lexemes::{matching_delim_end, rust_ident_end, rust_literal_end};
use super::*;

pub(in crate::store::ladybug::tests) fn find_item_block_or_semi_end(
    bytes: &[u8],
    start: usize,
) -> Result<Option<usize>, String> {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut angle = 0usize;
    let mut prev_was_macro_ident = false;
    let mut prev_was_macro_bang = false;
    let mut j = start;
    while j < bytes.len() {
        if bytes[j].is_ascii_whitespace() {
            j += 1;
            continue;
        }
        if let Some(lit_end) = rust_literal_end(bytes, j)? {
            prev_was_macro_ident = false;
            prev_was_macro_bang = false;
            j = lit_end;
            continue;
        }
        if paren == 0 && bracket == 0 && angle == 0 {
            if bytes[j] == b'\'' {
                prev_was_macro_ident = false;
                prev_was_macro_bang = false;
                if let Some(lt_end) = rust_ident_end(bytes, j + 1) {
                    j = lt_end;
                } else {
                    j += 1;
                }
                continue;
            }
            if let Some(ident_end) = rust_ident_end(bytes, j) {
                let raw = String::from_utf8_lossy(&bytes[j..ident_end]);
                prev_was_macro_ident = is_valid_macro_path_segment(&raw, true);
                prev_was_macro_bang = false;
                j = ident_end;
                continue;
            }
        }
        match bytes[j] {
            b'(' => {
                paren += 1;
                prev_was_macro_ident = false;
                prev_was_macro_bang = false;
            }
            b')' => {
                if paren == 0 {
                    return Ok(None);
                }
                paren -= 1;
                prev_was_macro_ident = false;
                prev_was_macro_bang = false;
            }
            b'[' => {
                bracket += 1;
                prev_was_macro_ident = false;
                prev_was_macro_bang = false;
            }
            b']' => {
                if bracket == 0 {
                    return Ok(None);
                }
                bracket -= 1;
                prev_was_macro_ident = false;
                prev_was_macro_bang = false;
            }
            b'<' if paren == 0 && bracket == 0 => {
                angle += 1;
                prev_was_macro_ident = false;
                prev_was_macro_bang = false;
            }
            b'>' if paren == 0 && bracket == 0 => {
                if j == 0 || bytes[j - 1] != b'-' {
                    if angle == 0 {
                        return Ok(None);
                    }
                    angle -= 1;
                }
                prev_was_macro_ident = false;
                prev_was_macro_bang = false;
            }
            b'!' if paren == 0 && bracket == 0 && angle == 0 => {
                prev_was_macro_bang = prev_was_macro_ident;
                prev_was_macro_ident = false;
            }
            b';' if paren == 0 && bracket == 0 && angle == 0 => return Ok(Some(j + 1)),
            b'{' => {
                let Some(close) = matching_delim_end(bytes, j, b'{', b'}')? else {
                    return Ok(None);
                };
                if paren == 0 && bracket == 0 && angle == 0 && !prev_was_macro_bang {
                    return Ok(Some(close));
                }
                prev_was_macro_ident = false;
                prev_was_macro_bang = false;
                j = close;
                continue;
            }
            b'}' if paren == 0 && bracket == 0 => return Ok(None),
            _ if paren == 0 && bracket == 0 && angle == 0 => {
                prev_was_macro_ident = false;
                prev_was_macro_bang = false;
            }
            _ => {}
        }
        j += 1;
    }
    Ok(None)
}

pub(in crate::store::ladybug::tests) fn find_item_semi_end(
    bytes: &[u8],
    start: usize,
) -> Result<Option<usize>, String> {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut j = start;
    while j < bytes.len() {
        if let Some(lit_end) = rust_literal_end(bytes, j)? {
            j = lit_end;
            continue;
        }
        match bytes[j] {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b';' if paren == 0 && bracket == 0 && brace == 0 => return Ok(Some(j + 1)),
            _ => {}
        }
        j += 1;
    }
    Ok(None)
}
