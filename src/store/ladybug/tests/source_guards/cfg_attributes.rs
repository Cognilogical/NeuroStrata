use super::rust_lexemes::{
    matching_delim_end, rust_ident_end, rust_literal_end, skip_rust_trivia, skip_rust_ws,
};
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::store::ladybug::tests) enum CfgValue {
    True,
    False,
    Unknown,
}

pub(in crate::store::ladybug::tests) fn bytes_contain_ident(
    bytes: &[u8],
    start: usize,
    end: usize,
    name: &[u8],
) -> Result<bool, String> {
    let mut i = start;
    while i < end {
        if let Some(lit_end) = rust_literal_end(bytes, i)? {
            i = lit_end.min(end);
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let ident_start = i;
            let Some(ident_end) = rust_ident_end(bytes, ident_start) else {
                i += 1;
                continue;
            };
            if ident_end > end {
                i = end;
                continue;
            }
            let ident = bytes[ident_start..ident_end]
                .strip_prefix(b"r#")
                .unwrap_or(&bytes[ident_start..ident_end]);
            if ident == name {
                return Ok(true);
            }
            i = ident_end;
            continue;
        }
        i += 1;
    }
    Ok(false)
}

pub(in crate::store::ladybug::tests) fn parse_cfg_byte_expr(
    bytes: &[u8],
    pos: &mut usize,
    end: usize,
    contains_test: &mut bool,
) -> Result<CfgValue, String> {
    *pos = skip_rust_ws(bytes, *pos);
    let ident_start = *pos;
    let Some(ident_end) = rust_ident_end(bytes, ident_start) else {
        return Err("expected cfg predicate name".to_string());
    };
    if ident_end > end {
        return Err("malformed cfg predicate".to_string());
    }
    let raw_ident = &bytes[ident_start..ident_end];
    let ident = raw_ident.strip_prefix(b"r#").unwrap_or(raw_ident);
    *pos = skip_rust_ws(bytes, ident_end);
    if ident == b"test" {
        *contains_test = true;
        if bytes.get(*pos) == Some(&b'=') {
            return Err("unsupported cfg(test) value predicate".to_string());
        }
        return Ok(CfgValue::False);
    }
    if ident == b"any" || ident == b"all" || ident == b"not" {
        if bytes.get(*pos) != Some(&b'(') {
            return Err(format!("malformed cfg {}", String::from_utf8_lossy(ident)));
        }
        *pos = skip_rust_ws(bytes, *pos + 1);
        if ident == b"not" {
            let value = parse_cfg_byte_expr(bytes, pos, end, contains_test)?;
            *pos = skip_rust_ws(bytes, *pos);
            if bytes.get(*pos) != Some(&b')') {
                return Err("malformed cfg not".to_string());
            }
            *pos += 1;
            return Ok(match value {
                CfgValue::True => CfgValue::False,
                CfgValue::False => CfgValue::True,
                CfgValue::Unknown => CfgValue::Unknown,
            });
        }
        let mut values = Vec::new();
        loop {
            *pos = skip_rust_ws(bytes, *pos);
            if *pos >= end {
                return Err(format!("unclosed cfg {}", String::from_utf8_lossy(ident)));
            }
            if bytes[*pos] == b')' {
                *pos += 1;
                break;
            }
            values.push(parse_cfg_byte_expr(bytes, pos, end, contains_test)?);
            *pos = skip_rust_ws(bytes, *pos);
            if bytes.get(*pos) == Some(&b',') {
                *pos += 1;
                continue;
            }
            if bytes.get(*pos) == Some(&b')') {
                *pos += 1;
                break;
            }
            return Err(format!(
                "malformed cfg {} list",
                String::from_utf8_lossy(ident)
            ));
        }
        let value = if ident == b"all" {
            if values.contains(&CfgValue::False) {
                CfgValue::False
            } else if values.iter().all(|value| *value == CfgValue::True) {
                CfgValue::True
            } else {
                CfgValue::Unknown
            }
        } else if values.contains(&CfgValue::True) {
            CfgValue::True
        } else if values.iter().all(|value| *value == CfgValue::False) {
            CfgValue::False
        } else {
            CfgValue::Unknown
        };
        return Ok(value);
    }
    if bytes.get(*pos) == Some(&b'=') {
        *pos = skip_rust_ws(bytes, *pos + 1);
        if let Some(lit_end) = rust_literal_end(bytes, *pos)? {
            *pos = lit_end;
        } else {
            return Err(format!(
                "malformed cfg {} value",
                String::from_utf8_lossy(ident)
            ));
        }
        return Ok(CfgValue::Unknown);
    }
    if bytes.get(*pos) == Some(&b'(') {
        return Err(format!(
            "unsupported cfg predicate {}(...)",
            String::from_utf8_lossy(ident)
        ));
    }
    Ok(CfgValue::Unknown)
}

pub(in crate::store::ladybug::tests) fn cfg_attribute_bracket(
    bytes: &[u8],
    at: usize,
) -> Result<Option<(usize, bool)>, String> {
    if bytes.get(at) != Some(&b'#') {
        return Ok(None);
    }
    let mut pos = skip_rust_trivia(bytes, at + 1)?;
    let is_inner = bytes.get(pos) == Some(&b'!');
    if is_inner {
        pos = skip_rust_trivia(bytes, pos + 1)?;
    }
    if bytes.get(pos) == Some(&b'[') {
        Ok(Some((pos, is_inner)))
    } else {
        Ok(None)
    }
}

pub(in crate::store::ladybug::tests) fn is_cfg_attribute_start(
    bytes: &[u8],
    at: usize,
) -> Result<bool, String> {
    Ok(cfg_attribute_bracket(bytes, at)?.is_some())
}

pub(in crate::store::ladybug::tests) fn is_benign_cfg_attr_segment(segment: &[u8]) -> bool {
    let normalized = segment.strip_prefix(b"r#").unwrap_or(segment);
    !matches!(normalized, b"cfg" | b"cfg_attr" | b"path")
}

pub(in crate::store::ladybug::tests) fn scan_cfg_attr_emitted_attr_end(
    bytes: &[u8],
    mut pos: usize,
    outer_close: usize,
) -> Result<usize, String> {
    let malformed = || "malformed cfg_attr attribute".to_string();
    pos = skip_rust_trivia(bytes, pos)?;
    if pos > outer_close {
        return Err(malformed());
    }
    if pos == outer_close || bytes.get(pos) == Some(&b',') {
        return Ok(pos);
    }
    match bytes.get(pos) {
        Some(b'(') | Some(b'[') | Some(b'{') => {
            let (open, close) = match bytes[pos] {
                b'(' => (b'(', b')'),
                b'[' => (b'[', b']'),
                _ => (b'{', b'}'),
            };
            let end = matching_delim_end(bytes, pos, open, close)?.ok_or_else(malformed)?;
            if end > outer_close {
                return Err(malformed());
            }
            pos = skip_rust_trivia(bytes, end)?;
            if pos > outer_close {
                return Err(malformed());
            }
            if pos == outer_close || bytes.get(pos) == Some(&b',') {
                return Ok(pos);
            }
            Err(malformed())
        }
        Some(b'=') => {
            pos = skip_rust_trivia(bytes, pos + 1)?;
            if pos >= outer_close {
                return Err(malformed());
            }
            if let Some(lit_end) = rust_literal_end(bytes, pos)? {
                if lit_end > outer_close {
                    return Err(malformed());
                }
                pos = skip_rust_trivia(bytes, lit_end)?;
            } else if bytes[pos].is_ascii_alphabetic() || bytes[pos] == b'_' {
                let Some(mut ident_end) = rust_ident_end(bytes, pos) else {
                    return Err(malformed());
                };
                if ident_end > outer_close {
                    return Err(malformed());
                }
                loop {
                    let next = skip_rust_trivia(bytes, ident_end)?;
                    if bytes.get(next) == Some(&b':') && bytes.get(next + 1) == Some(&b':') {
                        let seg_start = skip_rust_trivia(bytes, next + 2)?;
                        let Some(seg_end) = rust_ident_end(bytes, seg_start) else {
                            return Err(malformed());
                        };
                        if seg_end > outer_close {
                            return Err(malformed());
                        }
                        ident_end = seg_end;
                        continue;
                    }
                    break;
                }
                let mut after_path = skip_rust_trivia(bytes, ident_end)?;
                if bytes.get(after_path) == Some(&b'!') {
                    after_path = skip_rust_trivia(bytes, after_path + 1)?;
                }
                match bytes.get(after_path) {
                    Some(b'(') | Some(b'[') | Some(b'{') => {
                        let (open, close) = match bytes[after_path] {
                            b'(' => (b'(', b')'),
                            b'[' => (b'[', b']'),
                            _ => (b'{', b'}'),
                        };
                        let delimiter_end = matching_delim_end(bytes, after_path, open, close)?
                            .ok_or_else(malformed)?;
                        if delimiter_end > outer_close {
                            return Err(malformed());
                        }
                        pos = skip_rust_trivia(bytes, delimiter_end)?;
                    }
                    _ => pos = after_path,
                }
            } else {
                return Err(malformed());
            }
            if pos > outer_close {
                return Err(malformed());
            }
            if pos == outer_close || bytes.get(pos) == Some(&b',') {
                return Ok(pos);
            }
            Err(malformed())
        }
        _ => Err(malformed()),
    }
}

pub(in crate::store::ladybug::tests) fn parse_benign_non_test_cfg_attr(
    bytes: &[u8],
    after_ident: usize,
    inner_end: usize,
) -> Result<bool, String> {
    let malformed = || "malformed cfg_attr attribute containing test".to_string();
    let pos = skip_rust_trivia(bytes, after_ident)?;
    if bytes.get(pos) != Some(&b'(') {
        return Err(malformed());
    }
    let paren_end = matching_delim_end(bytes, pos, b'(', b')')?.ok_or_else(malformed)?;
    if paren_end > inner_end || skip_rust_trivia(bytes, paren_end)? != inner_end {
        return Err(malformed());
    }
    let outer_close = paren_end - 1;
    let mut pred_pos = skip_rust_ws(bytes, pos + 1);
    let mut contains_test = false;
    let value = match parse_cfg_byte_expr(bytes, &mut pred_pos, outer_close, &mut contains_test) {
        Ok(value) => value,
        Err(_) => return Err("unsupported cfg_attr attribute containing test".to_string()),
    };
    if value == CfgValue::False {
        return Err("unsupported cfg_attr attribute containing test".to_string());
    }
    let mut scan = skip_rust_trivia(bytes, pred_pos)?;
    if bytes.get(scan) != Some(&b',') {
        return Err(malformed());
    }
    scan += 1;
    loop {
        scan = skip_rust_trivia(bytes, scan)?;
        if scan > outer_close {
            return Err(malformed());
        }
        if scan == outer_close {
            return Ok(true);
        }
        if bytes.get(scan) == Some(&b',') {
            return Err(malformed());
        }
        if bytes.get(scan) == Some(&b':') && bytes.get(scan + 1) == Some(&b':') {
            scan = skip_rust_trivia(bytes, scan + 2)?;
        }
        let Some(ident_end) = rust_ident_end(bytes, scan) else {
            return Err(malformed());
        };
        if ident_end > outer_close || !is_benign_cfg_attr_segment(&bytes[scan..ident_end]) {
            return Err("unsupported cfg_attr attribute containing test".to_string());
        }
        scan = ident_end;
        loop {
            let next = skip_rust_trivia(bytes, scan)?;
            if bytes.get(next) == Some(&b':') && bytes.get(next + 1) == Some(&b':') {
                scan = skip_rust_trivia(bytes, next + 2)?;
                let Some(segment_end) = rust_ident_end(bytes, scan) else {
                    return Err(malformed());
                };
                if segment_end > outer_close
                    || !is_benign_cfg_attr_segment(&bytes[scan..segment_end])
                {
                    return Err("unsupported cfg_attr attribute containing test".to_string());
                }
                scan = segment_end;
                continue;
            }
            break;
        }
        scan = scan_cfg_attr_emitted_attr_end(bytes, scan, outer_close)?;
        if bytes.get(scan) == Some(&b',') {
            scan += 1;
        }
    }
}

pub(in crate::store::ladybug::tests) fn parse_cfg_attribute_end(
    bytes: &[u8],
    start: usize,
) -> Result<Option<(usize, bool, bool)>, String> {
    let Some((bracket, is_inner)) = cfg_attribute_bracket(bytes, start)? else {
        return Ok(None);
    };
    let close = matching_delim_end(bytes, bracket, b'[', b']')?
        .ok_or_else(|| format!("unclosed attribute at byte {start}"))?;
    let inner_start = skip_rust_ws(bytes, bracket + 1);
    let Some(ident_end) = rust_ident_end(bytes, inner_start) else {
        return Ok(Some((close, false, is_inner)));
    };
    let inner_end = close - 1;
    let raw_attr_name = &bytes[inner_start..ident_end];
    let attr_name = raw_attr_name.strip_prefix(b"r#").unwrap_or(raw_attr_name);
    if attr_name != b"cfg" {
        let after_name = skip_rust_ws(bytes, ident_end);
        if attr_name == b"path" && cfg_path_sep_end(bytes, after_name).is_none() {
            return Err("unsupported #[path] module attribute".to_string());
        }
        if attr_name == b"cfg_attr" {
            let has_test = bytes_contain_ident(bytes, ident_end, inner_end, b"test")?;
            let has_path = bytes_contain_ident(bytes, ident_end, inner_end, b"path")?;
            if (has_test || has_path)
                && !parse_benign_non_test_cfg_attr(bytes, ident_end, inner_end)?
            {
                return Err("unsupported cfg_attr attribute containing test or path".to_string());
            }
        }
        return Ok(Some((close, false, is_inner)));
    }
    let mut pos = skip_rust_ws(bytes, ident_end);
    if bytes.get(pos) != Some(&b'(') {
        if bytes_contain_ident(bytes, bracket + 1, inner_end, b"test")? {
            return Err("malformed cfg attribute containing test".to_string());
        }
        return Ok(Some((close, false, is_inner)));
    }
    pos = skip_rust_ws(bytes, pos + 1);
    let mut contains_test = false;
    let parsed = parse_cfg_byte_expr(bytes, &mut pos, inner_end, &mut contains_test);
    match parsed {
        Ok(value) => {
            pos = skip_rust_ws(bytes, pos);
            if bytes.get(pos) != Some(&b')') {
                if contains_test || bytes_contain_ident(bytes, bracket + 1, inner_end, b"test")? {
                    return Err("malformed cfg attribute containing test".to_string());
                }
                return Ok(Some((close, false, is_inner)));
            }
            pos = skip_rust_ws(bytes, pos + 1);
            if pos != inner_end {
                if contains_test || bytes_contain_ident(bytes, bracket + 1, inner_end, b"test")? {
                    return Err("malformed cfg attribute containing test".to_string());
                }
                return Ok(Some((close, false, is_inner)));
            }
            Ok(Some((close, value == CfgValue::False, is_inner)))
        }
        Err(error) => {
            if contains_test || bytes_contain_ident(bytes, bracket + 1, inner_end, b"test")? {
                Err(format!("unsupported cfg(test) predicate: {error}"))
            } else {
                Ok(Some((close, false, is_inner)))
            }
        }
    }
}

pub(in crate::store::ladybug::tests) fn is_non_executable_attribute(
    bytes: &[u8],
    start: usize,
    attr_end: usize,
) -> Result<bool, String> {
    let Some((bracket, _)) = cfg_attribute_bracket(bytes, start)? else {
        return Ok(false);
    };
    if attr_end <= bracket + 1 {
        return Ok(false);
    }
    let inner_start = skip_rust_ws(bytes, bracket + 1);
    let inner_end = attr_end - 1;
    let Some(ident_end) = rust_ident_end(bytes, inner_start) else {
        return Ok(false);
    };
    if ident_end > inner_end {
        return Ok(false);
    }
    let raw_attr_name = &bytes[inner_start..ident_end];
    let attr_name = raw_attr_name.strip_prefix(b"r#").unwrap_or(raw_attr_name);
    let after_name = skip_rust_ws(bytes, ident_end);
    if cfg_path_sep_end(bytes, after_name).is_some() {
        return Ok(false);
    }
    if attr_name == b"doc" {
        if bytes.get(after_name) != Some(&b'=') {
            return Ok(false);
        }
        let value_start = skip_rust_ws(bytes, after_name + 1);
        let Some(lit_end) = rust_literal_end(bytes, value_start)? else {
            return Ok(false);
        };
        return Ok(lit_end <= inner_end && skip_rust_ws(bytes, lit_end) == inner_end);
    }
    Ok(matches!(
        attr_name,
        b"allow"
            | b"warn"
            | b"deny"
            | b"forbid"
            | b"expect"
            | b"cfg"
            | b"must_use"
            | b"inline"
            | b"cold"
            | b"track_caller"
            | b"deprecated"
            | b"repr"
            | b"non_exhaustive"
            | b"no_mangle"
            | b"automatically_derived"
    ))
}

pub(in crate::store::ladybug::tests) fn cfg_path_sep_end(bytes: &[u8], j: usize) -> Option<usize> {
    if bytes.get(j) != Some(&b':') {
        return None;
    }
    let k = skip_rust_ws(bytes, j + 1);
    if bytes.get(k) == Some(&b':') {
        Some(skip_rust_ws(bytes, k + 1))
    } else {
        None
    }
}
