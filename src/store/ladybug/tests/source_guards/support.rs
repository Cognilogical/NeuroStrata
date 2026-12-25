use super::*;
use crate::store::ladybug::tests::source_guards::support::part2::{
    cfg_test_binary_op_len, consume_cfg_test_block_tail,
};
use crate::store::ladybug::tests::source_guards::support::part3::is_valid_macro_path_segment;
pub(in crate::store::ladybug::tests) use part3::{
    production_ladybug_negative_sources, production_ladybug_sources,
    production_macro_invocation_end,
};
pub(in crate::store::ladybug::tests) use part4::{
    check_for_testing_uses_small_max_db_size, check_wal_recovery_modules_contract,
    check_wal_recovery_source_contract, production_ladybug_negative_source_from_tree,
    production_ladybug_source_from_tree, wal_recovery_source_fixture, write_temp_ladybug_tree,
    WAL_RECOVERY_NEEDLES,
};

mod part2;
mod part3;
mod part4;

/// Strips Rust comments from source, keeping string literals intact.
///
/// The census reads the result, so a comment can never satisfy one of its
/// assertions (`#228` C2). Raw strings, byte strings and char literals
/// are carried over verbatim; a lifetime (`'a`) is not a char literal and
/// survives untouched.
pub(in crate::store::ladybug::tests) fn strip_rust_comments(src: &str) -> Result<String, String> {
    let bytes = src.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            let mut saw_newline = false;
            i += 2;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push(b'\n');
                        saw_newline = true;
                    }
                    i += 1;
                }
            }
            if depth > 0 {
                return Err("unterminated block comment".to_string());
            }
            if !saw_newline {
                out.push(b' ');
            }
            continue;
        }
        if let Some(end) = rust_literal_end(bytes, i)? {
            out.extend_from_slice(&bytes[i..end]);
            i = end;
            continue;
        }
        out.push(b);
        i += 1;
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

pub(in crate::store::ladybug::tests) fn check_module_path_components(
    path: &std::path::Path,
) -> Result<(), String> {
    let manifest_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let temp_root = std::env::temp_dir();
    let current = std::env::current_dir().ok();
    let mut anchors = vec![
        manifest_root.to_path_buf(),
        temp_root,
        std::path::PathBuf::from("/tmp"),
        std::path::PathBuf::from("/private/tmp"),
    ];
    if let Some(cwd) = current {
        anchors.push(cwd);
    }
    let mut anchor_rel = None;
    for anchor in anchors {
        let Ok(canonical_anchor) = std::fs::canonicalize(&anchor) else {
            continue;
        };
        if let Ok(rel) = path.strip_prefix(&anchor) {
            anchor_rel = Some((canonical_anchor, rel.to_path_buf()));
            break;
        }
        if let Ok(rel) = path.strip_prefix(&canonical_anchor) {
            anchor_rel = Some((canonical_anchor, rel.to_path_buf()));
            break;
        }
    }
    let (anchor, rel) = match anchor_rel {
        Some(value) => value,
        None => {
            if path.is_absolute() {
                return Err(format!(
                        "module path is an unanchored absolute path and cannot be checked for symlinks: {}",
                        path.display()
                    ));
            }
            let current = std::env::current_dir()
                .map_err(|e| format!("module path current directory is unreadable: {e}"))?;
            let canonical_current = std::fs::canonicalize(&current).map_err(|e| {
                format!(
                    "module path anchor {} is unreadable: {e}",
                    current.display()
                )
            })?;
            (canonical_current, path.to_path_buf())
        }
    };
    let mut anchor_cur = std::path::PathBuf::new();
    for component in anchor.components() {
        anchor_cur.push(component.as_os_str());
        // A Windows drive prefix such as `\\?\C:` is not a file; the check
        // starts at the root that follows it.
        if matches!(component, std::path::Component::Prefix(_)) {
            continue;
        }
        let meta = std::fs::symlink_metadata(&anchor_cur).map_err(|e| {
            format!(
                "module path anchor component {} is unreadable: {e}",
                anchor_cur.display()
            )
        })?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "module path anchor component is a symlink and will not be followed: {}",
                anchor_cur.display()
            ));
        }
    }
    let mut cur = anchor;
    for component in rel.components() {
        cur.push(component.as_os_str());
        let meta = std::fs::symlink_metadata(&cur)
            .map_err(|e| format!("module path component {} is unreadable: {e}", cur.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "module path component is a symlink and will not be followed: {}",
                cur.display()
            ));
        }
    }
    Ok(())
}

/// Reads the active Ladybug module tree: root `ladybug.rs` plus every
/// regular `.rs` file beneath sibling `ladybug/` recursively. Symlinks are
/// never followed.
pub(in crate::store::ladybug::tests) fn read_ladybug_module_tree(
    root_file: &std::path::Path,
) -> Result<Vec<(String, String)>, String> {
    let root_meta = std::fs::symlink_metadata(root_file).map_err(|e| {
        format!(
            "module root {} is missing or unreadable: {e}",
            root_file.display()
        )
    })?;
    if root_meta.file_type().is_symlink() {
        return Err(format!(
            "module root is a symlink and will not be followed: {}",
            root_file.display()
        ));
    }
    if !root_meta.is_file() {
        return Err(format!(
            "module root is not a regular file: {}",
            root_file.display()
        ));
    }
    check_module_path_components(root_file)?;
    let parent = root_file
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let root_name = root_file
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("module root has no UTF-8 name: {}", root_file.display()))?
        .to_string();
    let root_text = std::fs::read_to_string(root_file)
        .map_err(|e| format!("module root {} is unreadable: {e}", root_file.display()))?;
    let mut out = vec![(root_name, root_text)];
    let module_dir = root_file.with_extension("");
    match std::fs::symlink_metadata(&module_dir) {
        Ok(dir_meta) => {
            if dir_meta.file_type().is_symlink() {
                return Err(format!(
                    "module directory is a symlink and will not be followed: {}",
                    module_dir.display()
                ));
            }
            if !dir_meta.is_dir() {
                return Err(format!(
                    "module directory is not a directory: {}",
                    module_dir.display()
                ));
            }
            walk_ladybug_module_dir(&module_dir, parent, &mut out)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "module directory {} is unreadable: {e}",
                module_dir.display()
            ));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

pub(in crate::store::ladybug::tests) fn walk_ladybug_module_dir(
    dir: &std::path::Path,
    base_parent: &std::path::Path,
    out: &mut Vec<(String, String)>,
) -> Result<(), String> {
    let mut entries: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("module directory {} is unreadable: {e}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("module directory {} is unreadable: {e}", dir.display()))?
        .into_iter()
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for path in entries {
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("module entry {} is unreadable: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "module entry is a symlink and will not be followed: {}",
                path.display()
            ));
        }
        if meta.is_dir() {
            walk_ladybug_module_dir(&path, base_parent, out)?;
        } else if meta.is_file() {
            if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                let rel = path
                    .strip_prefix(base_parent)
                    .map_err(|e| format!("module path {} escapes its tree: {e}", path.display()))?
                    .to_string_lossy()
                    .replace('\\', "/");
                let text = std::fs::read_to_string(&path)
                    .map_err(|e| format!("module file {} is unreadable: {e}", path.display()))?;
                out.push((rel, text));
            }
        } else {
            return Err(format!(
                "module entry is not a regular file or directory: {}",
                path.display()
            ));
        }
    }
    Ok(())
}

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

pub(in crate::store::ladybug::tests) fn reject_test_subtree_path_attribute(
    bytes: &[u8],
    start: usize,
    end: usize,
) -> Result<Option<usize>, String> {
    let Some((bracket, _)) = cfg_attribute_bracket(bytes, start)? else {
        return Ok(None);
    };
    let close = matching_delim_end(bytes, bracket, b'[', b']')?
        .ok_or_else(|| format!("unclosed attribute at byte {start}"))?;
    if close > end {
        return Err(format!(
            "attribute at byte {start} escapes its module range"
        ));
    }
    let inner_start = skip_rust_ws(bytes, bracket + 1);
    let Some(ident_end) = rust_ident_end(bytes, inner_start) else {
        return Ok(Some(close));
    };
    let inner_end = close - 1;
    let raw_attr_name = &bytes[inner_start..ident_end];
    let attr_name = raw_attr_name.strip_prefix(b"r#").unwrap_or(raw_attr_name);
    let after_name = skip_rust_ws(bytes, ident_end);
    if attr_name == b"path" && cfg_path_sep_end(bytes, after_name).is_none() {
        return Err("unsupported #[path] module attribute".to_string());
    }
    if attr_name == b"cfg_attr" && bytes_contain_ident(bytes, ident_end, inner_end, b"path")? {
        return Err("unsupported cfg_attr path attribute inside #[cfg(test)] module".to_string());
    }
    Ok(Some(close))
}
