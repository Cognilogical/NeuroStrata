//! R12: Recall completeness + exact-identifier lane verification.
//!
//! The crate ships a binary target only (`src/main.rs`), so an integration
//! test cannot import the module tree. The recall-closure state (the join
//! between a recall and its later promotion — the completeness half of R12)
//! lives in `src/recall_metrics.rs`, compiled here from its real path: the
//! behavior under test is the file the binary ships, not a transcription. The
//! shared lock-poisoning helper it acquires mutexes through is compiled from
//! its real path too.
//!
//! The exact-identifier/raw-distance SQL lane itself drives the real
//! LadybugDB store, so it is exercised by store-level unit tests; this target
//! additionally pins the *shipped source* of that lane against semantic
//! drift (exact `=` matching, deterministic distance ordering, the R16
//! decimal-array defense) rather than merely checking that files exist.

#![allow(dead_code)]

#[path = "../src/recall_metrics.rs"]
mod recall_metrics;
#[path = "../src/util.rs"]
mod util;
// The upgraded-search filter module is also deliberately `crate::`-free, so
// the exact-identifier behavior below is exercised against the real shipped
// code compiled from its source path — not a transcription.
#[path = "../src/search.rs"]
mod search;

use search::{
    SearchFilters, fact_shape_matches, is_stale_for_filter, path_prefix_matches, type_allowed,
};
use std::path::{Path, PathBuf};

use recall_metrics::{
    acquire_test_lock, domain_filter_snapshot, recall_snapshot, record_domain_query,
    record_promotion, record_recall,
};

/// The recall→promotion join: a promotion of an id that a previous recall in
/// the same namespace returned counts, exactly once; a promotion of an id
/// that was never recalled does not.
#[test]
fn promotion_joins_a_previous_recall() {
    let _guard = acquire_test_lock();
    let ns = "r12-join-ns";
    record_recall(ns, &["11111111-1111-1111-1111-111111111111".to_string()]);

    assert!(
        record_promotion(ns, "11111111-1111-1111-1111-111111111111"),
        "promotion of a recently recalled id must join the recall"
    );
    assert!(
        !record_promotion(ns, "11111111-1111-1111-1111-111111111111"),
        "the same id cannot join the recall twice: remember-in-recall removes it"
    );
    assert!(
        !record_promotion(ns, "22222222-2222-2222-2222-222222222222"),
        "an id that was never recalled must not join"
    );
    assert!(
        !record_promotion("r12-other-ns", "33333333-3333-3333-3333-333333333333"),
        "the join is per-namespace"
    );
}

/// An empty recall response (the lane returned zero candidates) feeds nothing
/// into the join state.
#[test]
fn empty_recall_response_records_nothing_joinable() {
    record_recall("r12-empty-ns", &[]);
    assert!(
        !record_promotion("r12-empty-ns", "44444444-4444-4444-4444-444444444444"),
        "empty recall must not poison the join state"
    );
}

/// Counters move with recorded events: `recall_promotions` only advances on a
/// successful join, and the domain-filter counters distinguish a narrowed
/// query from a fallback — the two open questions R12 measures.
#[test]
fn counters_reflect_recorded_events() {
    let _guard = acquire_test_lock();
    let before = recall_snapshot();
    let before_promoted = before["recall_promotions"].as_u64().unwrap_or(0);

    record_recall(
        "r12-counters-ns",
        &["55555555-5555-5555-5555-555555555555".to_string()],
    );
    assert!(record_promotion(
        "r12-counters-ns",
        "55555555-5555-5555-5555-555555555555"
    ));

    let after = recall_snapshot();
    assert_eq!(
        after["recall_promotions"].as_u64().unwrap_or(0),
        before_promoted + 1,
        "one successful join increments recall_promotions by exactly one"
    );

    let dom_before = domain_filter_snapshot();
    record_domain_query(true, false, true);
    let dom_after = domain_filter_snapshot();
    assert_eq!(
        dom_after["domain_queries_total"].as_u64().unwrap_or(0),
        dom_before["domain_queries_total"].as_u64().unwrap_or(0) + 1,
    );
    assert_eq!(
        dom_after["domain_narrowed_hits"].as_u64().unwrap_or(0),
        dom_before["domain_narrowed_hits"].as_u64().unwrap_or(0) + 1,
    );
    assert_eq!(
        dom_after["domain_fallback_vector"].as_u64().unwrap_or(0),
        dom_before["domain_fallback_vector"].as_u64().unwrap_or(0),
        "a narrowed query must not count as a fallback"
    );
}

fn check_module_path_components(path: &Path) -> Result<(), String> {
    let manifest_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let temp_root = std::env::temp_dir();
    let current = std::env::current_dir().ok();
    let mut anchors = vec![
        manifest_root.to_path_buf(),
        temp_root,
        PathBuf::from("/tmp"),
        PathBuf::from("/private/tmp"),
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
    let mut anchor_cur = PathBuf::new();
    for component in anchor.components() {
        anchor_cur.push(component.as_os_str());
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

/// Reads the active Ladybug module tree: root `ladybug.rs` plus every regular
/// `.rs` file beneath sibling `ladybug/` recursively. Symlinks are not followed.
fn read_module_tree(root_file: &Path) -> Result<Vec<(String, String)>, String> {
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
    let parent = root_file.parent().unwrap_or_else(|| Path::new("."));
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
            walk_module_dir(&module_dir, parent, &mut out)?;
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

fn walk_module_dir(
    dir: &Path,
    base_parent: &Path,
    out: &mut Vec<(String, String)>,
) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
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
            walk_module_dir(&path, base_parent, out)?;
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

fn as_sources(modules: &[(String, String)]) -> Vec<(&str, &str)> {
    modules
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect()
}

fn write_temp_tree(label: &str, files: &[(&str, &str)]) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "ns-ladybug-recall-guard-{}-{}-{}",
        label,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    for (rel, text) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture directory");
        }
        std::fs::write(&path, text).expect("write fixture module");
    }
    root
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokKind {
    Ident,
    Punct,
    Literal,
}

#[derive(Clone, Debug)]
struct Tok {
    kind: TokKind,
    text: String,
}

fn tokens_is(tokens: &[Tok], index: usize, text: &str) -> bool {
    tokens
        .get(index)
        .is_some_and(|tok| tok.kind != TokKind::Literal && tok.text == text)
}

fn tokens_ident_is(tokens: &[Tok], index: usize, text: &str) -> bool {
    tokens
        .get(index)
        .is_some_and(|tok| tok.kind == TokKind::Ident && tok.text == text)
}

fn raw_string_end(bytes: &[u8], r_pos: usize) -> Result<Option<usize>, String> {
    let mut j = r_pos + 1;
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

fn normal_string_end(bytes: &[u8], quote: usize) -> Result<usize, String> {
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

fn label_keyword_before_quote(bytes: &[u8], quote: usize) -> bool {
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

fn char_literal_end(bytes: &[u8], quote: usize) -> Result<Option<usize>, String> {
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

fn lex_rust(src: &str) -> Result<Vec<Tok>, String> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if bytes[i + 1] == b'*' {
                let mut depth = 1usize;
                i += 2;
                while i < bytes.len() && depth > 0 {
                    if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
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
        }
        let raw_prefix = if b == b'r' {
            Some(i)
        } else if (b == b'b' || b == b'c') && i + 1 < bytes.len() && bytes[i + 1] == b'r' {
            Some(i + 1)
        } else {
            None
        };
        if let Some(r_pos) = raw_prefix {
            if let Some(end) = raw_string_end(bytes, r_pos)? {
                out.push(Tok {
                    kind: TokKind::Literal,
                    text: src[i..end].to_string(),
                });
                i = end;
                continue;
            }
            if b == b'r'
                && i + 2 < bytes.len()
                && bytes[i + 1] == b'#'
                && (bytes[i + 2].is_ascii_alphabetic() || bytes[i + 2] == b'_')
            {
                let start = i;
                i += 2;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                out.push(Tok {
                    kind: TokKind::Ident,
                    text: src[start..i].to_string(),
                });
                continue;
            }
        }
        let string_prefix = if b == b'"' {
            Some(i)
        } else if (b == b'b' || b == b'c') && i + 1 < bytes.len() && bytes[i + 1] == b'"' {
            Some(i + 1)
        } else {
            None
        };
        if let Some(quote) = string_prefix {
            let end = normal_string_end(bytes, quote)?;
            out.push(Tok {
                kind: TokKind::Literal,
                text: src[i..end].to_string(),
            });
            i = end;
            continue;
        }
        let char_prefix = if b == b'\'' {
            Some(i)
        } else if b == b'b' && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
            Some(i + 1)
        } else {
            None
        };
        if let Some(quote) = char_prefix {
            if let Some(end) = char_literal_end(bytes, quote)? {
                out.push(Tok {
                    kind: TokKind::Literal,
                    text: src[i..end].to_string(),
                });
                i = end;
                continue;
            }
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(Tok {
                kind: TokKind::Ident,
                text: src[start..i].to_string(),
            });
            continue;
        }
        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric()
                    || bytes[i] == b'_'
                    || (bytes[i] == b'.' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit()))
            {
                i += 1;
            }
            out.push(Tok {
                kind: TokKind::Literal,
                text: src[start..i].to_string(),
            });
            continue;
        }
        let ch = src[i..].chars().next().expect("valid UTF-8 char boundary");
        out.push(Tok {
            kind: TokKind::Punct,
            text: ch.to_string(),
        });
        i += ch.len_utf8();
    }
    Ok(out)
}

fn matching_delim_end(tokens: &[Tok], open: usize, open_ch: &str, close_ch: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut j = open;
    while j < tokens.len() {
        if tokens[j].kind == TokKind::Punct {
            if tokens[j].text == open_ch {
                depth += 1;
            } else if tokens[j].text == close_ch {
                depth -= 1;
                if depth == 0 {
                    return Some(j + 1);
                }
            }
        }
        j += 1;
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CfgValue {
    True,
    False,
    Unknown,
}

fn tokens_contain_ident(tokens: &[Tok], start: usize, end: usize, name: &str) -> bool {
    tokens[start..end].iter().any(|tok| {
        tok.kind == TokKind::Ident
            && tok.text.strip_prefix("r#").unwrap_or(tok.text.as_str()) == name
    })
}

fn parse_cfg_expr(
    tokens: &[Tok],
    pos: &mut usize,
    end: usize,
    contains_test: &mut bool,
) -> Result<CfgValue, String> {
    if *pos >= end {
        return Err("malformed cfg predicate".to_string());
    }
    let ident = match tokens.get(*pos) {
        Some(tok) if tok.kind == TokKind::Ident => {
            *pos += 1;
            tok.text
                .strip_prefix("r#")
                .unwrap_or(tok.text.as_str())
                .to_string()
        }
        _ => return Err("expected cfg predicate name".to_string()),
    };
    if ident == "test" {
        *contains_test = true;
        if tokens_is(tokens, *pos, "=") {
            return Err("unsupported cfg(test) value predicate".to_string());
        }
        return Ok(CfgValue::False);
    }
    if ident == "any" || ident == "all" || ident == "not" {
        if !tokens_is(tokens, *pos, "(") {
            return Err(format!("malformed cfg {ident}"));
        }
        *pos += 1;
        if ident == "not" {
            let value = parse_cfg_expr(tokens, pos, end, contains_test)?;
            if !tokens_is(tokens, *pos, ")") {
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
            if *pos >= end {
                return Err(format!("unclosed cfg {ident}"));
            }
            if tokens_is(tokens, *pos, ")") {
                *pos += 1;
                break;
            }
            values.push(parse_cfg_expr(tokens, pos, end, contains_test)?);
            if tokens_is(tokens, *pos, ",") {
                *pos += 1;
                continue;
            }
            if tokens_is(tokens, *pos, ")") {
                *pos += 1;
                break;
            }
            return Err(format!("malformed cfg {ident} list"));
        }
        let value = if ident == "all" {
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
    if tokens_is(tokens, *pos, "=") {
        *pos += 1;
        match tokens.get(*pos) {
            Some(tok) if tok.kind == TokKind::Literal => {
                *pos += 1;
            }
            _ => return Err(format!("malformed cfg {ident} value")),
        }
        return Ok(CfgValue::Unknown);
    }
    if tokens_is(tokens, *pos, "(") {
        return Err(format!("unsupported cfg predicate {ident}(...)"));
    }
    Ok(CfgValue::Unknown)
}

fn is_benign_cfg_attr_segment(segment: &str) -> bool {
    let normalized = segment.strip_prefix("r#").unwrap_or(segment);
    !matches!(normalized, "cfg" | "cfg_attr" | "path")
}

fn parse_cfg_attr_emitted_item_end(
    tokens: &[Tok],
    mut pos: usize,
    outer_close: usize,
) -> Result<usize, String> {
    let malformed = || "malformed cfg_attr attribute".to_string();
    if pos > outer_close {
        return Err(malformed());
    }
    if pos == outer_close || tokens_is(tokens, pos, ",") {
        return Ok(pos);
    }
    if tokens_is(tokens, pos, "(") || tokens_is(tokens, pos, "[") || tokens_is(tokens, pos, "{") {
        let (open, close) = if tokens_is(tokens, pos, "(") {
            ("(", ")")
        } else if tokens_is(tokens, pos, "[") {
            ("[", "]")
        } else {
            ("{", "}")
        };
        let end = matching_delim_end(tokens, pos, open, close).ok_or_else(malformed)?;
        if end > outer_close {
            return Err(malformed());
        }
        if end == outer_close || tokens_is(tokens, end, ",") {
            return Ok(end);
        }
        return Err(malformed());
    }
    if tokens_is(tokens, pos, "=") {
        pos += 1;
        if pos >= outer_close {
            return Err(malformed());
        }
        match tokens.get(pos) {
            Some(tok) if tok.kind == TokKind::Literal => {
                pos += 1;
            }
            Some(tok) if tok.kind == TokKind::Ident => {
                pos += 1;
                while tokens_is(tokens, pos, ":") && tokens_is(tokens, pos + 1, ":") {
                    match tokens.get(pos + 2) {
                        Some(segment) if segment.kind == TokKind::Ident => pos += 3,
                        _ => return Err(malformed()),
                    }
                }
                if tokens_is(tokens, pos, "!") {
                    pos += 1;
                }
                if tokens_is(tokens, pos, "(")
                    || tokens_is(tokens, pos, "[")
                    || tokens_is(tokens, pos, "{")
                {
                    let (open, close) = if tokens_is(tokens, pos, "(") {
                        ("(", ")")
                    } else if tokens_is(tokens, pos, "[") {
                        ("[", "]")
                    } else {
                        ("{", "}")
                    };
                    let end = matching_delim_end(tokens, pos, open, close).ok_or_else(malformed)?;
                    if end > outer_close {
                        return Err(malformed());
                    }
                    pos = end;
                }
            }
            _ => return Err(malformed()),
        }
        if pos > outer_close {
            return Err(malformed());
        }
        if pos == outer_close || tokens_is(tokens, pos, ",") {
            return Ok(pos);
        }
        return Err(malformed());
    }
    Err(malformed())
}

fn parse_benign_non_test_cfg_attr(
    tokens: &[Tok],
    start: usize,
    end: usize,
) -> Result<bool, String> {
    let malformed = || "malformed cfg_attr attribute containing test".to_string();
    if !tokens_is(tokens, start, "(") {
        return Err(malformed());
    }
    let paren_end = matching_delim_end(tokens, start, "(", ")").ok_or_else(malformed)?;
    if paren_end != end {
        return Err(malformed());
    }
    let outer_close = paren_end - 1;
    let mut pos = start + 1;
    let mut contains_test = false;
    let value = match parse_cfg_expr(tokens, &mut pos, outer_close, &mut contains_test) {
        Ok(value) => value,
        Err(_) => return Err("unsupported cfg_attr attribute containing test".to_string()),
    };
    if value == CfgValue::False {
        return Err("unsupported cfg_attr attribute containing test".to_string());
    }
    if !tokens_is(tokens, pos, ",") {
        return Err(malformed());
    }
    pos += 1;
    loop {
        if pos > outer_close {
            return Err(malformed());
        }
        if pos == outer_close {
            return Ok(true);
        }
        if tokens_is(tokens, pos, ",") {
            return Err(malformed());
        }
        if tokens_is(tokens, pos, ":") && tokens_is(tokens, pos + 1, ":") {
            pos += 2;
        }
        let first = match tokens.get(pos) {
            Some(tok) if tok.kind == TokKind::Ident => tok.text.as_str(),
            _ => return Err(malformed()),
        };
        if !is_benign_cfg_attr_segment(first) {
            return Err("unsupported cfg_attr attribute containing test".to_string());
        }
        pos += 1;
        while tokens_is(tokens, pos, ":") && tokens_is(tokens, pos + 1, ":") {
            let segment = match tokens.get(pos + 2) {
                Some(tok) if tok.kind == TokKind::Ident => tok.text.as_str(),
                _ => return Err(malformed()),
            };
            if !is_benign_cfg_attr_segment(segment) {
                return Err("unsupported cfg_attr attribute containing test".to_string());
            }
            pos += 3;
        }
        pos = parse_cfg_attr_emitted_item_end(tokens, pos, outer_close)?;
        if tokens_is(tokens, pos, ",") {
            pos += 1;
        }
    }
}

fn parse_attribute(tokens: &[Tok], start: usize) -> Result<Option<(usize, bool, bool)>, String> {
    if !tokens_is(tokens, start, "#") {
        return Ok(None);
    }
    let is_inner = tokens_is(tokens, start + 1, "!");
    let bracket = if is_inner { start + 2 } else { start + 1 };
    if !tokens_is(tokens, bracket, "[") {
        return Ok(None);
    }
    let close = matching_delim_end(tokens, bracket, "[", "]")
        .ok_or_else(|| format!("unclosed attribute at token {start}"))?;
    let inner_start = bracket + 1;
    let inner_end = close - 1;
    let attr_name = tokens.get(inner_start).and_then(|tok| {
        if tok.kind == TokKind::Ident {
            Some(tok.text.strip_prefix("r#").unwrap_or(tok.text.as_str()))
        } else {
            None
        }
    });
    let is_cfg = attr_name == Some("cfg");
    if !is_cfg {
        if attr_name == Some("path")
            && !(tokens_is(tokens, inner_start + 1, ":") && tokens_is(tokens, inner_start + 2, ":"))
        {
            return Err("unsupported #[path] module attribute".to_string());
        }
        let is_cfg_attr = attr_name == Some("cfg_attr");
        if is_cfg_attr
            && (tokens_contain_ident(tokens, inner_start + 1, inner_end, "test")
                || tokens_contain_ident(tokens, inner_start + 1, inner_end, "path"))
            && !parse_benign_non_test_cfg_attr(tokens, inner_start + 1, inner_end)?
        {
            return Err("unsupported cfg_attr attribute containing test or path".to_string());
        }
        return Ok(Some((close, false, is_inner)));
    }
    let mut pos = inner_start + 1;
    if !tokens_is(tokens, pos, "(") {
        if tokens_contain_ident(tokens, inner_start, inner_end, "test") {
            return Err("malformed cfg attribute containing test".to_string());
        }
        return Ok(Some((close, false, is_inner)));
    }
    pos += 1;
    let mut contains_test = false;
    let parsed = parse_cfg_expr(tokens, &mut pos, inner_end, &mut contains_test);
    match parsed {
        Ok(value) => {
            if !tokens_is(tokens, pos, ")") {
                if contains_test || tokens_contain_ident(tokens, inner_start, inner_end, "test") {
                    return Err("malformed cfg attribute containing test".to_string());
                }
                return Ok(Some((close, false, is_inner)));
            }
            pos += 1;
            if pos != inner_end {
                if contains_test || tokens_contain_ident(tokens, inner_start, inner_end, "test") {
                    return Err("malformed cfg attribute containing test".to_string());
                }
                return Ok(Some((close, false, is_inner)));
            }
            Ok(Some((close, value == CfgValue::False, is_inner)))
        }
        Err(error) => {
            if contains_test || tokens_contain_ident(tokens, inner_start, inner_end, "test") {
                Err(format!("unsupported cfg(test) predicate: {error}"))
            } else {
                Ok(Some((close, false, is_inner)))
            }
        }
    }
}

fn is_non_executable_attribute(tokens: &[Tok], start: usize, attr_end: usize) -> bool {
    if !tokens_is(tokens, start, "#") {
        return false;
    }
    let is_inner = tokens_is(tokens, start + 1, "!");
    let bracket = if is_inner { start + 2 } else { start + 1 };
    if !tokens_is(tokens, bracket, "[") || attr_end <= bracket + 1 {
        return false;
    }
    let inner_start = bracket + 1;
    let inner_end = attr_end - 1;
    let Some(tok) = tokens.get(inner_start) else {
        return false;
    };
    if tok.kind != TokKind::Ident {
        return false;
    }
    if tokens_is(tokens, inner_start + 1, ":") && tokens_is(tokens, inner_start + 2, ":") {
        return false;
    }
    let attr_name = tok.text.strip_prefix("r#").unwrap_or(tok.text.as_str());
    if attr_name == "doc" {
        return tokens_is(tokens, inner_start + 1, "=")
            && inner_start + 3 == inner_end
            && matches!(tokens.get(inner_start + 2), Some(val) if val.kind == TokKind::Literal);
    }
    matches!(
        attr_name,
        "allow"
            | "warn"
            | "deny"
            | "forbid"
            | "expect"
            | "cfg"
            | "must_use"
            | "inline"
            | "cold"
            | "track_caller"
            | "deprecated"
            | "repr"
            | "non_exhaustive"
            | "no_mangle"
            | "automatically_derived"
    )
}

fn find_item_block_or_semi_end(tokens: &[Tok], start: usize) -> Option<usize> {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut angle = 0usize;
    let mut prev_was_macro_ident = false;
    let mut prev_was_macro_bang = false;
    let mut j = start;
    while j < tokens.len() {
        if paren == 0 && bracket == 0 && angle == 0 {
            if tokens[j].kind == TokKind::Punct
                && tokens[j].text == "'"
                && tokens
                    .get(j + 1)
                    .is_some_and(|tok| tok.kind == TokKind::Ident)
            {
                prev_was_macro_ident = false;
                prev_was_macro_bang = false;
                j += 2;
                continue;
            }
            if tokens[j].kind == TokKind::Ident {
                prev_was_macro_ident = is_valid_macro_path_segment(&tokens[j].text, true);
                prev_was_macro_bang = false;
                j += 1;
                continue;
            }
        }
        if tokens[j].kind == TokKind::Punct {
            match tokens[j].text.as_str() {
                "(" => {
                    paren += 1;
                    prev_was_macro_ident = false;
                    prev_was_macro_bang = false;
                }
                ")" => {
                    if paren == 0 {
                        return None;
                    }
                    paren -= 1;
                    prev_was_macro_ident = false;
                    prev_was_macro_bang = false;
                }
                "[" => {
                    bracket += 1;
                    prev_was_macro_ident = false;
                    prev_was_macro_bang = false;
                }
                "]" => {
                    if bracket == 0 {
                        return None;
                    }
                    bracket -= 1;
                    prev_was_macro_ident = false;
                    prev_was_macro_bang = false;
                }
                "<" if paren == 0 && bracket == 0 => {
                    angle += 1;
                    prev_was_macro_ident = false;
                    prev_was_macro_bang = false;
                }
                ">" if paren == 0 && bracket == 0 => {
                    let is_arrow =
                        j > 0 && tokens[j - 1].kind == TokKind::Punct && tokens[j - 1].text == "-";
                    if !is_arrow {
                        if angle == 0 {
                            return None;
                        }
                        angle -= 1;
                    }
                    prev_was_macro_ident = false;
                    prev_was_macro_bang = false;
                }
                "!" if paren == 0 && bracket == 0 && angle == 0 => {
                    prev_was_macro_bang = prev_was_macro_ident;
                    prev_was_macro_ident = false;
                }
                ";" if paren == 0 && bracket == 0 && angle == 0 => return Some(j + 1),
                "{" => {
                    let close = matching_delim_end(tokens, j, "{", "}")?;
                    if paren == 0 && bracket == 0 && angle == 0 && !prev_was_macro_bang {
                        return Some(close);
                    }
                    prev_was_macro_ident = false;
                    prev_was_macro_bang = false;
                    j = close;
                    continue;
                }
                "}" if paren == 0 && bracket == 0 => return None,
                _ if paren == 0 && bracket == 0 && angle == 0 => {
                    prev_was_macro_ident = false;
                    prev_was_macro_bang = false;
                }
                _ => {}
            }
        } else if paren == 0 && bracket == 0 && angle == 0 {
            prev_was_macro_ident = false;
            prev_was_macro_bang = false;
        }
        j += 1;
    }
    None
}

fn find_item_semi_end(tokens: &[Tok], start: usize) -> Option<usize> {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut j = start;
    while j < tokens.len() {
        if tokens[j].kind == TokKind::Punct {
            match tokens[j].text.as_str() {
                "(" => paren += 1,
                ")" => paren = paren.saturating_sub(1),
                "[" => bracket += 1,
                "]" => bracket = bracket.saturating_sub(1),
                "{" => brace += 1,
                "}" => brace = brace.saturating_sub(1),
                ";" if paren == 0 && bracket == 0 && brace == 0 => return Some(j + 1),
                _ => {}
            }
        }
        j += 1;
    }
    None
}

fn cfg_test_macro_invocation_end(tokens: &[Tok], start: usize) -> Result<Option<usize>, String> {
    let mut j = start;
    if tokens_is(tokens, j, ":") && tokens_is(tokens, j + 1, ":") {
        j += 2;
    }
    let mut raw_segments: Vec<String> = Vec::new();
    match tokens.get(j) {
        Some(tok) if tok.kind == TokKind::Ident => {
            if !is_valid_macro_path_segment(&tok.text, false) {
                return Ok(None);
            }
            raw_segments.push(tok.text.clone());
            j += 1;
        }
        _ => return Ok(None),
    }
    while tokens_is(tokens, j, ":") && tokens_is(tokens, j + 1, ":") {
        match tokens.get(j + 2) {
            Some(tok) if tok.kind == TokKind::Ident => {
                if !is_valid_macro_path_segment(&tok.text, false) {
                    return Ok(None);
                }
                raw_segments.push(tok.text.clone());
                j += 3;
            }
            _ => return Ok(None),
        }
    }
    let Some(last_raw) = raw_segments.last() else {
        return Ok(None);
    };
    if !is_valid_macro_path_segment(last_raw, true) {
        return Ok(None);
    }
    if !tokens_is(tokens, j, "!") {
        return Ok(None);
    }
    j += 1;
    let (open, close) = match tokens.get(j) {
        Some(tok) if tok.text == "{" => ("{", "}"),
        Some(tok) if tok.text == "(" => ("(", ")"),
        Some(tok) if tok.text == "[" => ("[", "]"),
        _ => {
            return Err(format!(
                "malformed #[cfg(test)] macro invocation missing delimiter at token {j}"
            ));
        }
    };
    let close_end = matching_delim_end(tokens, j, open, close)
        .ok_or_else(|| format!("unclosed #[cfg(test)] macro invocation starting at token {j}"))?;
    if open == "{" {
        return consume_cfg_test_block_tail(tokens, close_end, tokens.len(), start, false)
            .map(Some);
    }
    if tokens_is(tokens, close_end, ";") {
        return Ok(Some(close_end + 1));
    }
    if cfg_test_tail_continuation_start(tokens, close_end) {
        return consume_cfg_test_block_tail(tokens, close_end, tokens.len(), start, true).map(Some);
    }
    Err(format!(
        "malformed #[cfg(test)] macro invocation missing semicolon at token {close_end}"
    ))
}

fn cfg_test_tail_continuation_start(tokens: &[Tok], j: usize) -> bool {
    tokens_is(tokens, j, ".")
        || tokens_is(tokens, j, "?")
        || tokens_is(tokens, j, "(")
        || tokens_is(tokens, j, "[")
        || tokens_ident_is(tokens, j, "as")
        || cfg_test_binary_op_len(tokens, j).is_some()
}

fn reject_test_subtree_path_attribute(
    tokens: &[Tok],
    start: usize,
    end: usize,
) -> Result<Option<usize>, String> {
    if !tokens_is(tokens, start, "#") {
        return Ok(None);
    }
    let is_inner = tokens_is(tokens, start + 1, "!");
    let bracket = if is_inner { start + 2 } else { start + 1 };
    if !tokens_is(tokens, bracket, "[") {
        return Ok(None);
    }
    let close = matching_delim_end(tokens, bracket, "[", "]")
        .ok_or_else(|| format!("unclosed attribute at token {start}"))?;
    if close > end {
        return Err(format!(
            "attribute at token {start} escapes its module range"
        ));
    }
    let inner_start = bracket + 1;
    let inner_end = close - 1;
    let attr_name = tokens.get(inner_start).and_then(|tok| {
        if tok.kind == TokKind::Ident {
            Some(tok.text.strip_prefix("r#").unwrap_or(tok.text.as_str()))
        } else {
            None
        }
    });
    if attr_name == Some("path")
        && !(tokens_is(tokens, inner_start + 1, ":") && tokens_is(tokens, inner_start + 2, ":"))
    {
        return Err("unsupported #[path] module attribute".to_string());
    }
    if attr_name == Some("cfg_attr")
        && tokens_contain_ident(tokens, inner_start + 1, inner_end, "path")
    {
        return Err("unsupported cfg_attr path attribute inside #[cfg(test)] module".to_string());
    }
    Ok(Some(close))
}

fn collect_test_subtree_external_modules(
    tokens: &[Tok],
    start: usize,
    end: usize,
    prefix: &[String],
    out: &mut Vec<String>,
) -> Result<(), String> {
    let mut i = start;
    while i < end {
        if let Some(attr_end) = reject_test_subtree_path_attribute(tokens, i, end)? {
            i = attr_end;
            continue;
        }
        if tokens_ident_is(tokens, i, "mod")
            && matches!(tokens.get(i + 1), Some(tok) if tok.kind == TokKind::Ident)
        {
            let name = normalize_macro_ident(&tokens[i + 1].text);
            if tokens_is(tokens, i + 2, ";") {
                let mut parts = prefix.to_vec();
                parts.push(name);
                out.push(parts.join("/"));
                i += 3;
                continue;
            }
            if tokens_is(tokens, i + 2, "{") {
                let close = matching_delim_end(tokens, i + 2, "{", "}")
                    .ok_or_else(|| format!("unclosed inline mod at token {i}"))?;
                if close > end {
                    return Err(format!("inline mod at token {i} escapes its module range"));
                }
                let mut child_prefix = prefix.to_vec();
                child_prefix.push(name);
                collect_test_subtree_external_modules(
                    tokens,
                    i + 3,
                    close - 1,
                    &child_prefix,
                    out,
                )?;
                i = close;
                continue;
            }
        }
        if tokens_is(tokens, i, "(") {
            i = matching_delim_end(tokens, i, "(", ")")
                .ok_or_else(|| format!("unclosed attributed #[cfg(test)] item at token {i}"))?;
            continue;
        }
        if tokens_is(tokens, i, "[") {
            i = matching_delim_end(tokens, i, "[", "]")
                .ok_or_else(|| format!("unclosed attributed #[cfg(test)] item at token {i}"))?;
            continue;
        }
        if tokens_is(tokens, i, "{") {
            i = matching_delim_end(tokens, i, "{", "}")
                .ok_or_else(|| format!("unclosed attributed #[cfg(test)] item at token {i}"))?;
            continue;
        }
        i += 1;
    }
    Ok(())
}

fn cfg_test_statement_start(tokens: &[Tok], j: usize) -> bool {
    let Some(tok) = tokens.get(j) else {
        return false;
    };
    if tok.kind == TokKind::Literal {
        return true;
    }
    if tok.kind == TokKind::Punct {
        return matches!(
            tok.text.as_str(),
            "&" | "(" | "[" | "{" | "*" | "!" | "-" | "|" | "?" | "," | "." | ":" | "+"
        );
    }
    if tok.kind != TokKind::Ident {
        return false;
    }
    if matches!(
        tok.text.as_str(),
        "let"
            | "if"
            | "match"
            | "for"
            | "while"
            | "loop"
            | "return"
            | "break"
            | "continue"
            | "move"
            | "true"
            | "false"
    ) {
        return true;
    }
    if matches!(tok.text.as_str(), "else" | "in" | "as" | "where" | "await") {
        return false;
    }
    matches!(
        tokens.get(j + 1),
        Some(next)
            if next.kind == TokKind::Punct
                && matches!(
                    next.text.as_str(),
                    "." | ":"
                        | "("
                        | "="
                        | ","
                        | ")"
                        | ";"
                        | "?"
                        | "["
                        | "]"
                        | "{"
                        | "!"
                        | "+"
                        | "-"
                        | "*"
                        | "/"
                        | "%"
                        | "<"
                        | ">"
                        | "&"
                        | "|"
                        | "^"
                )
    )
}

fn skip_cfg_test_angle_group(tokens: &[Tok], open: usize, end: usize) -> Result<usize, String> {
    let unclosed =
        || format!("unclosed attributed #[cfg(test)] generic argument list at token {open}");
    let mut depth = 0usize;
    let mut j = open;
    while j < end {
        let text = tokens[j].text.as_str();
        if tokens[j].kind == TokKind::Punct {
            match text {
                "<" => depth += 1,
                ">" => {
                    let prev_arrow_or_fat = j > 0
                        && tokens[j - 1].kind == TokKind::Punct
                        && (tokens[j - 1].text == "-" || tokens[j - 1].text == "=");
                    if !prev_arrow_or_fat {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            return Ok(j + 1);
                        }
                    }
                }
                "(" => {
                    j = matching_delim_end(tokens, j, "(", ")").ok_or_else(unclosed)?;
                    continue;
                }
                "[" => {
                    j = matching_delim_end(tokens, j, "[", "]").ok_or_else(unclosed)?;
                    continue;
                }
                "{" => {
                    j = matching_delim_end(tokens, j, "{", "}").ok_or_else(unclosed)?;
                    continue;
                }
                _ => {}
            }
        }
        j += 1;
    }
    Err(unclosed())
}

fn skip_cfg_test_operand(tokens: &[Tok], start: usize, end: usize) -> Result<usize, String> {
    let malformed =
        || format!("malformed attributed #[cfg(test)] expression operand at token {start}");
    let unclosed =
        || format!("unclosed attributed #[cfg(test)] expression operand at token {start}");
    let mut j = start;
    while j < end
        && tokens[j].kind == TokKind::Punct
        && matches!(tokens[j].text.as_str(), "-" | "!" | "*" | "&" | "+")
    {
        j += 1;
    }
    if j >= end {
        return Err(malformed());
    }
    if tokens[j].kind == TokKind::Punct && matches!(tokens[j].text.as_str(), "(" | "[" | "{") {
        let (open, close) = match tokens[j].text.as_str() {
            "(" => ("(", ")"),
            "[" => ("[", "]"),
            _ => ("{", "}"),
        };
        j = matching_delim_end(tokens, j, open, close).ok_or_else(unclosed)?;
    } else if tokens[j].kind == TokKind::Ident || tokens[j].kind == TokKind::Literal {
        j += 1;
        loop {
            if tokens_is(tokens, j, ":") && tokens_is(tokens, j + 1, ":") {
                if tokens_is(tokens, j + 2, "<") {
                    j = skip_cfg_test_angle_group(tokens, j + 2, end)?;
                } else if matches!(tokens.get(j + 2), Some(tok) if tok.kind == TokKind::Ident || tok.kind == TokKind::Literal)
                {
                    j += 3;
                } else {
                    break;
                }
                continue;
            }
            break;
        }
    } else {
        return Err(malformed());
    }
    loop {
        if tokens_is(tokens, j, ".") {
            j += 1;
            match tokens.get(j) {
                Some(tok) if tok.kind == TokKind::Ident || tok.kind == TokKind::Literal => {
                    j += 1;
                }
                _ => return Err(malformed()),
            }
            continue;
        }
        if tokens_is(tokens, j, "?") {
            j += 1;
            continue;
        }
        if tokens_is(tokens, j, "(") {
            j = matching_delim_end(tokens, j, "(", ")").ok_or_else(unclosed)?;
            continue;
        }
        if tokens_is(tokens, j, "[") {
            j = matching_delim_end(tokens, j, "[", "]").ok_or_else(unclosed)?;
            continue;
        }
        break;
    }
    Ok(j)
}

fn skip_cfg_test_type(tokens: &[Tok], start: usize, end: usize) -> Result<usize, String> {
    let malformed = || format!("malformed attributed #[cfg(test)] cast type at token {start}");
    let unclosed = || format!("unclosed attributed #[cfg(test)] cast type at token {start}");
    let mut j = start;
    while j < end {
        if tokens_is(tokens, j, "&") || tokens_is(tokens, j, "*") {
            j += 1;
            continue;
        }
        if tokens_is(tokens, j, "'") {
            j += 1;
            if matches!(tokens.get(j), Some(tok) if tok.kind == TokKind::Ident) {
                j += 1;
                continue;
            }
            return Err(malformed());
        }
        break;
    }
    if j >= end {
        return Err(malformed());
    }
    if tokens_is(tokens, j, "(") {
        j = matching_delim_end(tokens, j, "(", ")").ok_or_else(unclosed)?;
    } else if tokens_is(tokens, j, "[") {
        j = matching_delim_end(tokens, j, "[", "]").ok_or_else(unclosed)?;
    } else if matches!(tokens.get(j), Some(tok) if tok.kind == TokKind::Ident) {
        j += 1;
        loop {
            if tokens_is(tokens, j, ":") && tokens_is(tokens, j + 1, ":") {
                if tokens_is(tokens, j + 2, "<") {
                    j = skip_cfg_test_angle_group(tokens, j + 2, end)?;
                } else if matches!(tokens.get(j + 2), Some(tok) if tok.kind == TokKind::Ident) {
                    j += 3;
                } else {
                    break;
                }
                continue;
            }
            if tokens_is(tokens, j, "<") {
                j = skip_cfg_test_angle_group(tokens, j, end)?;
                continue;
            }
            if tokens_is(tokens, j, "(") {
                j = matching_delim_end(tokens, j, "(", ")").ok_or_else(unclosed)?;
                continue;
            }
            break;
        }
    } else {
        return Err(malformed());
    }
    Ok(j)
}

fn cfg_test_binary_op_len(tokens: &[Tok], j: usize) -> Option<usize> {
    let tok = tokens.get(j)?;
    if tok.kind != TokKind::Punct {
        return None;
    }
    let next = tokens.get(j + 1).filter(|next| next.kind == TokKind::Punct);
    let next_text = next.map(|next| next.text.as_str());
    match tok.text.as_str() {
        "=" => match next_text {
            Some("=") => Some(2),
            Some(">") => None,
            _ => Some(1),
        },
        "!" => (next_text == Some("=")).then_some(2),
        "<" => {
            if matches!(next_text, Some("=") | Some("<")) {
                Some(2)
            } else {
                Some(1)
            }
        }
        ">" => {
            if matches!(next_text, Some("=") | Some(">")) {
                Some(2)
            } else {
                Some(1)
            }
        }
        "&" => {
            if matches!(next_text, Some("&") | Some("=")) {
                Some(2)
            } else {
                Some(1)
            }
        }
        "|" => {
            if matches!(next_text, Some("|") | Some("=")) {
                Some(2)
            } else {
                Some(1)
            }
        }
        "+" | "-" | "*" | "/" | "%" | "^" => {
            if next_text == Some("=") {
                Some(2)
            } else {
                Some(1)
            }
        }
        _ => None,
    }
}

fn cfg_test_statement_start_binary_op(tokens: &[Tok], j: usize, op_len: usize) -> bool {
    let Some(tok) = tokens.get(j) else {
        return false;
    };
    if tok.kind != TokKind::Punct {
        return false;
    }
    match tok.text.as_str() {
        "-" | "*" => op_len == 1,
        "&" => op_len == 1 || (op_len == 2 && tokens_is(tokens, j + 1, "&")),
        "|" => op_len == 1 || (op_len == 2 && tokens_is(tokens, j + 1, "|")),
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CfgDelimKind {
    Other,
    StructBody,
    EnumBody,
    FnParams,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CfgDeclContext {
    Expr,
    TypeDecl,
    GenericParams,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CfgPendingDecl {
    None,
    StructOrUnion,
    Enum,
    FnParams,
    GenericHeader,
}

#[derive(Clone, Copy)]
struct CfgDelimFrame {
    kind: CfgDelimKind,
    pending_decl: CfgPendingDecl,
    in_where: bool,
    header_angle_depth: usize,
    enum_expect_variant_brace: bool,
    enum_in_discriminant: bool,
}

impl CfgDelimFrame {
    fn new(kind: CfgDelimKind) -> Self {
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

fn is_union_item_header(tokens: &[Tok], union_index: usize) -> bool {
    matches!(tokens.get(union_index + 1), Some(tok) if tok.kind == TokKind::Ident)
        && (tokens_is(tokens, union_index + 2, "{")
            || tokens_is(tokens, union_index + 2, "<")
            || tokens_ident_is(tokens, union_index + 2, "where"))
}

fn next_depth0_is_fat_arrow(
    tokens: &[Tok],
    start: usize,
    end: usize,
    statement_start: usize,
) -> Result<bool, String> {
    let unclosed =
        || format!("unclosed attributed #[cfg(test)] expression at token {statement_start}");
    let mut angle_depth = 0usize;
    let mut can_end_expr = false;
    let mut j = start;
    while j < end {
        let tok = &tokens[j];
        if tok.kind == TokKind::Literal {
            if angle_depth == 0 {
                can_end_expr = true;
            }
            j += 1;
            continue;
        }
        if tok.kind == TokKind::Ident {
            let ident = tok.text.as_str();
            let is_raw = ident.starts_with("r#");
            if angle_depth == 0 {
                can_end_expr = is_raw
                    || !matches!(
                        ident,
                        "return"
                            | "break"
                            | "continue"
                            | "move"
                            | "let"
                            | "if"
                            | "else"
                            | "match"
                            | "for"
                            | "while"
                            | "loop"
                            | "in"
                            | "ref"
                            | "mut"
                            | "dyn"
                            | "const"
                            | "unsafe"
                            | "async"
                            | "try"
                            | "yield"
                            | "box"
                            | "become"
                            | "do"
                            | "crate"
                            | "super"
                    );
            }
            j += 1;
            continue;
        }
        if tokens_is(tokens, j, "(") {
            let close = matching_delim_end(tokens, j, "(", ")").ok_or_else(unclosed)?;
            if close > end {
                return Err(unclosed());
            }
            if angle_depth == 0 {
                can_end_expr = true;
            }
            j = close;
            continue;
        }
        if tokens_is(tokens, j, "[") {
            let close = matching_delim_end(tokens, j, "[", "]").ok_or_else(unclosed)?;
            if close > end {
                return Err(unclosed());
            }
            if angle_depth == 0 {
                can_end_expr = true;
            }
            j = close;
            continue;
        }
        if tokens_is(tokens, j, "{") {
            let close = matching_delim_end(tokens, j, "{", "}").ok_or_else(unclosed)?;
            if close > end {
                return Err(unclosed());
            }
            if angle_depth == 0 {
                can_end_expr = true;
            }
            j = close;
            continue;
        }
        if tokens_is(tokens, j, "<") {
            let turbofish =
                j >= 2 && tokens_is(tokens, j - 1, ":") && tokens_is(tokens, j - 2, ":");
            if angle_depth > 0 || turbofish || !can_end_expr {
                angle_depth += 1;
            }
            if angle_depth == 0 {
                can_end_expr = false;
            }
            j += 1;
            continue;
        }
        if tokens_is(tokens, j, ">") {
            let prev_arrow_or_fat = j > 0
                && tokens[j - 1].kind == TokKind::Punct
                && (tokens[j - 1].text == "-" || tokens[j - 1].text == "=");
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
        if tokens_is(tokens, j, "?") {
            if angle_depth == 0 {
                can_end_expr = true;
            }
            j += 1;
            continue;
        }
        if tokens_is(tokens, j, "=") && tokens_is(tokens, j + 1, ">") {
            return Ok(true);
        }
        if tokens_is(tokens, j, ";")
            || tokens_is(tokens, j, "}")
            || tokens_is(tokens, j, ")")
            || tokens_is(tokens, j, "]")
        {
            return Ok(false);
        }
        if angle_depth == 0 && tokens_is(tokens, j, ",") {
            return Ok(false);
        }
        if angle_depth == 0 {
            can_end_expr = false;
        }
        j += 1;
    }
    Ok(false)
}

fn consume_cfg_test_block_tail(
    tokens: &[Tok],
    start_after_block: usize,
    end: usize,
    statement_start: usize,
    allow_statement_start_tail: bool,
) -> Result<usize, String> {
    let malformed =
        || format!("malformed attributed #[cfg(test)] expression at token {statement_start}");
    let unclosed =
        || format!("unclosed attributed #[cfg(test)] expression at token {statement_start}");
    let mut j = start_after_block;
    let mut continued = false;
    loop {
        if tokens_is(tokens, j, ".") {
            if !allow_statement_start_tail && !continued && tokens_is(tokens, j + 1, ".") {
                break;
            }
            j += 1;
            match tokens.get(j) {
                Some(tok) if tok.kind == TokKind::Ident || tok.kind == TokKind::Literal => {
                    j += 1;
                }
                _ => return Err(malformed()),
            }
            continued = true;
            continue;
        }
        if tokens_is(tokens, j, "?") {
            j += 1;
            continued = true;
            continue;
        }
        if tokens_is(tokens, j, "(") {
            if !allow_statement_start_tail && !continued {
                break;
            }
            j = matching_delim_end(tokens, j, "(", ")").ok_or_else(unclosed)?;
            continued = true;
            continue;
        }
        if tokens_is(tokens, j, "[") {
            if !allow_statement_start_tail && !continued {
                break;
            }
            j = matching_delim_end(tokens, j, "[", "]").ok_or_else(unclosed)?;
            continued = true;
            continue;
        }
        if tokens_ident_is(tokens, j, "as") {
            j = skip_cfg_test_type(tokens, j + 1, end)?;
            continued = true;
            continue;
        }
        if let Some(op_len) = cfg_test_binary_op_len(tokens, j) {
            if !allow_statement_start_tail
                && !continued
                && cfg_test_statement_start_binary_op(tokens, j, op_len)
            {
                break;
            }
            j = skip_cfg_test_operand(tokens, j + op_len, end)?;
            continued = true;
            continue;
        }
        break;
    }
    if continued {
        if tokens_is(tokens, j, ";") || tokens_is(tokens, j, ",") {
            return Ok(j + 1);
        }
        if tokens_is(tokens, j, "}") || tokens_is(tokens, j, ")") || tokens_is(tokens, j, "]") {
            return Ok(j);
        }
        if j >= end {
            return Err(unclosed());
        }
        return Err(malformed());
    }
    if j < end && (tokens_is(tokens, j, ";") || tokens_is(tokens, j, ",")) {
        return Ok(j + 1);
    }
    let may_continue_match_arm = j < end
        && ((tokens_is(tokens, j, "=") && tokens_is(tokens, j + 1, ">"))
            || tokens_is(tokens, j, "|")
            || (tokens_is(tokens, j, ".") && tokens_is(tokens, j + 1, "."))
            || tokens_ident_is(tokens, j, "if"));
    if may_continue_match_arm && next_depth0_is_fat_arrow(tokens, j, end, statement_start)? {
        return Err(format!(
            "unsupported attributed #[cfg(test)] match arm at token {j}"
        ));
    }
    Ok(j)
}

fn cfg_test_simple_comma_terminated(tokens: &[Tok], start: usize, comma: usize) -> bool {
    let mut k = start;
    if tokens.get(k).is_some_and(|tok| {
        tok.kind == TokKind::Punct && matches!(tok.text.as_str(), "&" | "*" | "!" | "-" | "+")
    }) {
        k += 1;
    }
    k + 1 == comma
        && matches!(
            tokens.get(k),
            Some(tok) if tok.kind == TokKind::Ident || tok.kind == TokKind::Literal
        )
}

fn find_cfg_test_control_body_start(
    tokens: &[Tok],
    header_start: usize,
    end: usize,
    is_for: bool,
    allow_let: bool,
    statement_start: usize,
) -> Result<usize, String> {
    let unclosed =
        || format!("unclosed attributed #[cfg(test)] statement at token {statement_start}");
    let malformed =
        || format!("malformed attributed #[cfg(test)] statement at token {statement_start}");
    let mut in_pattern = is_for;
    let mut angle_depth = 0usize;
    let mut can_end_expr = false;
    let mut j = header_start;
    while j < end {
        let tok = &tokens[j];
        if tok.kind == TokKind::Literal {
            if angle_depth == 0 {
                can_end_expr = !in_pattern;
            }
            j += 1;
            continue;
        }
        if tok.kind == TokKind::Ident {
            let ident = tok.text.as_str();
            let is_raw = ident.starts_with("r#");
            j += 1;
            if angle_depth > 0 {
                continue;
            }
            if is_raw {
                can_end_expr = !in_pattern;
            } else if ident == "let" && allow_let {
                in_pattern = true;
                can_end_expr = false;
            } else if ident == "in" && is_for && in_pattern {
                in_pattern = false;
                can_end_expr = false;
            } else if matches!(
                ident,
                "if" | "else"
                    | "while"
                    | "for"
                    | "match"
                    | "loop"
                    | "unsafe"
                    | "async"
                    | "const"
                    | "move"
                    | "try"
                    | "return"
                    | "break"
                    | "continue"
                    | "yield"
                    | "let"
                    | "in"
                    | "macro"
                    | "macro_rules"
                    | "fn"
                    | "struct"
                    | "enum"
                    | "union"
                    | "trait"
                    | "impl"
                    | "mod"
                    | "static"
                    | "use"
                    | "extern"
                    | "pub"
                    | "where"
                    | "do"
                    | "box"
                    | "become"
            ) {
                return Err(format!(
                    "unsupported attributed #[cfg(test)] control-flow condition keyword at token {}: {ident}",
                    j - 1
                ));
            } else if matches!(ident, "as" | "mut" | "ref" | "dyn" | "crate" | "super") {
                can_end_expr = false;
            } else {
                can_end_expr = !in_pattern;
            }
            continue;
        }
        let text = tok.text.as_str();
        if text == "(" {
            j = matching_delim_end(tokens, j, "(", ")").ok_or_else(unclosed)?;
            if angle_depth == 0 {
                can_end_expr = !in_pattern;
            }
            continue;
        }
        if text == "[" {
            j = matching_delim_end(tokens, j, "[", "]").ok_or_else(unclosed)?;
            if angle_depth == 0 {
                can_end_expr = !in_pattern;
            }
            continue;
        }
        if text == "{" {
            if angle_depth > 0 {
                j = matching_delim_end(tokens, j, "{", "}").ok_or_else(unclosed)?;
                continue;
            }
            if in_pattern || !can_end_expr {
                return Err(format!(
                    "unsupported attributed #[cfg(test)] control-flow condition block at token {j}"
                ));
            }
            return Ok(j);
        }
        if matches!(text, ";" | "}" | ")" | "]") {
            return Err(malformed());
        }
        if text == "#" && tokens_is(tokens, j + 1, "[") {
            j = matching_delim_end(tokens, j + 1, "[", "]").ok_or_else(unclosed)?;
            if angle_depth == 0 {
                can_end_expr = false;
            }
            continue;
        }
        if angle_depth == 0 && text == "-" && tokens_is(tokens, j + 1, ">") {
            return Err(format!(
                "unsupported attributed #[cfg(test)] control-flow header arrow at token {j}"
            ));
        }
        if text == "<" {
            let turbofish =
                j >= 2 && tokens_is(tokens, j - 1, ":") && tokens_is(tokens, j - 2, ":");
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
        if text == ">" {
            let prev_arrow_or_fat = j > 0
                && tokens[j - 1].kind == TokKind::Punct
                && (tokens[j - 1].text == "-" || tokens[j - 1].text == "=");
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
        if text == "'" {
            j += 1;
            if matches!(tokens.get(j), Some(tok) if tok.kind == TokKind::Ident) {
                j += 1;
            }
            if angle_depth == 0 {
                can_end_expr = false;
            }
            continue;
        }
        if angle_depth == 0 && text == "=" {
            let prev_punct = (j > 0)
                .then(|| &tokens[j - 1])
                .filter(|prev| prev.kind == TokKind::Punct)
                .map(|prev| prev.text.as_str());
            let next_punct = tokens
                .get(j + 1)
                .filter(|next| next.kind == TokKind::Punct)
                .map(|next| next.text.as_str());
            let standalone_eq = !matches!(
                prev_punct,
                Some("!" | "<" | ">" | "=" | "+" | "-" | "*" | "/" | "%" | "&" | "|" | "^" | ".")
            ) && !matches!(next_punct, Some("=" | ">"));
            if in_pattern && standalone_eq {
                in_pattern = false;
            }
            can_end_expr = false;
            j += 1;
            continue;
        }
        if angle_depth == 0 && text == "?" {
            can_end_expr = !in_pattern;
            j += 1;
            continue;
        }
        if angle_depth == 0 {
            can_end_expr = false;
        }
        j += 1;
    }
    Err(unclosed())
}

fn find_cfg_test_statement_end(
    tokens: &[Tok],
    start: usize,
    end: usize,
    decl_context: CfgDeclContext,
) -> Result<Option<usize>, String> {
    let in_type_decl = decl_context != CfgDeclContext::Expr;
    let in_generic_params = decl_context == CfgDeclContext::GenericParams;
    if !cfg_test_statement_start(tokens, start) {
        return Ok(None);
    }
    let first = tokens[start].text.as_str();
    let is_if = first == "if";
    let control = matches!(first, "if" | "match" | "for" | "while" | "loop");
    let unclosed = || format!("unclosed attributed #[cfg(test)] statement at token {start}");
    let malformed = || format!("malformed attributed #[cfg(test)] statement at token {start}");
    if control {
        let mut j = if first == "loop" {
            if !tokens_is(tokens, start + 1, "{") {
                return Err(malformed());
            }
            matching_delim_end(tokens, start + 1, "{", "}").ok_or_else(unclosed)?
        } else {
            let body_open = find_cfg_test_control_body_start(
                tokens,
                start + 1,
                end,
                first == "for",
                is_if || first == "while",
                start,
            )?;
            matching_delim_end(tokens, body_open, "{", "}").ok_or_else(unclosed)?
        };
        if is_if {
            while tokens_ident_is(tokens, j, "else") {
                j += 1;
                if tokens_ident_is(tokens, j, "if") {
                    let body_open =
                        find_cfg_test_control_body_start(tokens, j + 1, end, false, true, start)?;
                    j = matching_delim_end(tokens, body_open, "{", "}").ok_or_else(unclosed)?;
                } else if tokens_is(tokens, j, "{") {
                    j = matching_delim_end(tokens, j, "{", "}").ok_or_else(unclosed)?;
                    break;
                } else {
                    return Err(malformed());
                }
            }
        }
        return consume_cfg_test_block_tail(tokens, j, end, start, false).map(Some);
    }
    let is_colon_prefixed = matches!(tokens.get(start), Some(tok) if tok.kind == TokKind::Ident)
        && tokens_is(tokens, start + 1, ":")
        && !tokens_is(tokens, start + 2, ":");
    let is_type_decl = in_generic_params || (is_colon_prefixed && in_type_decl);
    let block_led = tokens_is(tokens, start, "{");
    let is_assignment = !in_generic_params
        && matches!(tokens.get(start), Some(tok) if tok.kind == TokKind::Ident)
        && tokens_is(tokens, start + 1, "=")
        && !tokens_is(tokens, start + 2, "=")
        && !tokens_is(tokens, start + 2, ">");
    let allow_comma =
        !is_assignment && !matches!(first, "let" | "return" | "break" | "continue" | "move");
    let mut angle_depth = 0usize;
    let mut can_end_expr = false;
    let mut saw_ambiguous_comma_expr = false;
    let mut j = start;
    while j < end {
        let tok = &tokens[j];
        if tok.kind == TokKind::Literal {
            if angle_depth == 0 {
                can_end_expr = true;
            }
            j += 1;
            continue;
        }
        if tok.kind == TokKind::Ident {
            let ident = tok.text.as_str();
            let is_raw = ident.starts_with("r#");
            if !is_raw && ident == "as" {
                return Err(format!(
                    "unsupported attributed #[cfg(test)] cast expression at token {j}"
                ));
            }
            if angle_depth == 0 {
                can_end_expr = is_raw
                    || !matches!(
                        ident,
                        "return"
                            | "break"
                            | "continue"
                            | "move"
                            | "let"
                            | "if"
                            | "else"
                            | "match"
                            | "for"
                            | "while"
                            | "loop"
                            | "in"
                            | "ref"
                            | "mut"
                            | "dyn"
                            | "const"
                            | "unsafe"
                            | "async"
                            | "try"
                            | "yield"
                            | "box"
                            | "become"
                            | "do"
                            | "crate"
                            | "super"
                    );
            }
            j += 1;
            continue;
        }
        let text = tok.text.as_str();
        if text == "(" {
            j = matching_delim_end(tokens, j, "(", ")").ok_or_else(unclosed)?;
            if angle_depth == 0 {
                can_end_expr = true;
            }
            continue;
        }
        if text == "[" {
            j = matching_delim_end(tokens, j, "[", "]").ok_or_else(unclosed)?;
            if angle_depth == 0 {
                can_end_expr = true;
            }
            continue;
        }
        if text == "=" && tokens_is(tokens, j + 1, ">") {
            return Err(format!(
                "unsupported attributed #[cfg(test)] match arm at token {j}"
            ));
        }
        if angle_depth == 0 && !is_type_decl && text == "-" && tokens_is(tokens, j + 1, ">") {
            saw_ambiguous_comma_expr = true;
            can_end_expr = false;
            j += 2;
            continue;
        }
        if angle_depth == 0 && !is_type_decl && text == "|" {
            if !can_end_expr {
                saw_ambiguous_comma_expr = true;
            }
            can_end_expr = false;
            j += 1;
            continue;
        }
        if text == "<" {
            let turbofish =
                j >= 2 && tokens_is(tokens, j - 1, ":") && tokens_is(tokens, j - 2, ":");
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
        if text == ">" {
            let prev_arrow_or_fat = j > 0
                && tokens[j - 1].kind == TokKind::Punct
                && (tokens[j - 1].text == "-" || tokens[j - 1].text == "=");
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
        if text == "{" {
            j = matching_delim_end(tokens, j, "{", "}").ok_or_else(unclosed)?;
            if block_led && angle_depth == 0 {
                return consume_cfg_test_block_tail(tokens, j, end, start, false).map(Some);
            }
            if angle_depth == 0 {
                can_end_expr = true;
            }
            continue;
        }
        if text == "?" {
            if angle_depth == 0 {
                can_end_expr = true;
            }
            j += 1;
            continue;
        }
        if text == "}" || text == ")" || text == "]" {
            if angle_depth > 0 {
                return Err(malformed());
            }
            if allow_comma {
                return Ok(Some(j));
            }
            return Err(unclosed());
        }
        if text == ";" {
            if angle_depth > 0 {
                return Err(malformed());
            }
            return Ok(Some(j + 1));
        }
        if allow_comma && angle_depth == 0 && text == "," {
            if saw_ambiguous_comma_expr {
                return Err(format!(
                    "unsupported attributed #[cfg(test)] comma-terminated expression at token {j}"
                ));
            }
            if is_colon_prefixed
                || in_generic_params
                || cfg_test_simple_comma_terminated(tokens, start, j)
            {
                return Ok(Some(j + 1));
            }
            return Err(format!(
                "unsupported attributed #[cfg(test)] comma-terminated expression at token {j}"
            ));
        }
        if angle_depth == 0 {
            can_end_expr = false;
        }
        j += 1;
    }
    Err(unclosed())
}

fn parse_cfg_test_item(
    tokens: &[Tok],
    attr_end: usize,
    decl_context: CfgDeclContext,
) -> Result<Option<(usize, Vec<String>)>, String> {
    let mut j = attr_end;
    loop {
        if tokens_is(tokens, j, "#") && tokens_is(tokens, j + 1, "[") {
            let (end, _, _) = parse_attribute(tokens, j)?
                .ok_or_else(|| format!("malformed #[cfg(test)] attribute at token {j}"))?;
            j = end;
            continue;
        }
        break;
    }
    if j >= tokens.len() {
        return Err("malformed #[cfg(test)] item: unexpected end of input".to_string());
    }
    let mut saw_item_qualifier = false;
    while tokens_ident_is(tokens, j, "pub") {
        saw_item_qualifier = true;
        j += 1;
        if tokens_is(tokens, j, "(") {
            j = matching_delim_end(tokens, j, "(", ")")
                .ok_or_else(|| "malformed #[cfg(test)] visibility".to_string())?;
        }
    }
    loop {
        if tokens_ident_is(tokens, j, "unsafe") || tokens_ident_is(tokens, j, "default") {
            saw_item_qualifier = true;
            j += 1;
            continue;
        }
        if tokens_ident_is(tokens, j, "async") {
            if !saw_item_qualifier
                && tokens_ident_is(tokens, j + 1, "move")
                && tokens_is(tokens, j + 2, "{")
            {
                j += 2;
                break;
            }
            saw_item_qualifier = true;
            j += 1;
            continue;
        }
        if tokens_ident_is(tokens, j, "extern") {
            if tokens_ident_is(tokens, j + 1, "crate") {
                break;
            }
            saw_item_qualifier = true;
            j += 1;
            if matches!(tokens.get(j), Some(tok) if tok.kind == TokKind::Literal) {
                j += 1;
            }
            continue;
        }
        if tokens_ident_is(tokens, j, "const") {
            let is_const_extern_item = tokens_ident_is(tokens, j + 1, "extern")
                && !tokens_ident_is(tokens, j + 2, "crate");
            if tokens_ident_is(tokens, j + 1, "fn")
                || tokens_ident_is(tokens, j + 1, "unsafe")
                || tokens_ident_is(tokens, j + 1, "async")
                || is_const_extern_item
            {
                saw_item_qualifier = true;
                j += 1;
                continue;
            }
            if !saw_item_qualifier && tokens_is(tokens, j + 1, "{") {
                j += 1;
                break;
            }
            if !saw_item_qualifier && decl_context == CfgDeclContext::GenericParams {
                let end = find_cfg_test_statement_end(tokens, j + 1, tokens.len(), decl_context)?
                    .ok_or_else(|| {
                    format!(
                        "malformed attributed #[cfg(test)] const generic parameter at token {j}"
                    )
                })?;
                return Ok(Some((end, Vec::new())));
            }
            break;
        }
        break;
    }
    if j >= tokens.len() {
        return Err("malformed #[cfg(test)] item: unexpected end of input".to_string());
    }
    let keyword = match tokens.get(j) {
        Some(tok) if tok.kind == TokKind::Ident => tok.text.as_str(),
        _ => {
            if cfg_test_statement_start(tokens, j) {
                let end = find_cfg_test_statement_end(tokens, j, tokens.len(), decl_context)?
                    .ok_or_else(|| {
                        format!("malformed attributed #[cfg(test)] statement at token {j}")
                    })?;
                return Ok(Some((end, Vec::new())));
            }
            return Err(format!(
                "unsupported #[cfg(test)] item at token {j}: {}",
                tokens[j].text
            ));
        }
    };
    if matches!(
        keyword,
        "if" | "let"
            | "match"
            | "for"
            | "while"
            | "loop"
            | "return"
            | "break"
            | "continue"
            | "move"
            | "true"
            | "false"
    ) {
        let end = find_cfg_test_statement_end(tokens, j, tokens.len(), decl_context)?
            .ok_or_else(|| format!("malformed #[cfg(test)] attributed statement at token {j}"))?;
        return Ok(Some((end, Vec::new())));
    }
    if matches!(keyword, "else" | "in" | "as" | "where" | "await") {
        return Err(format!(
            "unsupported attributed #[cfg(test)] keyword at token {j}: {keyword}"
        ));
    }
    if keyword == "mod" {
        j += 1;
        let name = match tokens.get(j) {
            Some(tok) if tok.kind == TokKind::Ident => normalize_macro_ident(&tok.text),
            _ => {
                return Err(format!("malformed #[cfg(test)] mod item at token {j}"));
            }
        };
        j += 1;
        if tokens_is(tokens, j, ";") {
            return Ok(Some((j + 1, vec![name])));
        }
        if tokens_is(tokens, j, "{") {
            let close = matching_delim_end(tokens, j, "{", "}")
                .ok_or_else(|| "unclosed #[cfg(test)] mod item".to_string())?;
            let mut nested = Vec::new();
            let prefix = vec![name];
            collect_test_subtree_external_modules(tokens, j + 1, close - 1, &prefix, &mut nested)?;
            return Ok(Some((close, nested)));
        }
        return Err(format!("malformed #[cfg(test)] mod item at token {j}"));
    }
    match keyword {
        "impl" | "fn" | "struct" | "enum" | "union" | "trait" | "macro_rules" => {
            let end = find_item_block_or_semi_end(tokens, j + 1)
                .ok_or_else(|| format!("malformed #[cfg(test)] {keyword} item at token {j}"))?;
            return Ok(Some((end, Vec::new())));
        }
        "const" | "static" | "type" | "use" | "extern" => {
            let end = find_item_semi_end(tokens, j + 1)
                .ok_or_else(|| format!("malformed #[cfg(test)] {keyword} item at token {j}"))?;
            return Ok(Some((end, Vec::new())));
        }
        "macro" => {
            return Err(format!(
                "unsupported #[cfg(test)] item 'macro' at token {j}"
            ));
        }
        _ => {}
    }
    if let Some(end) = cfg_test_macro_invocation_end(tokens, j)? {
        return Ok(Some((end, Vec::new())));
    }
    if cfg_test_statement_start(tokens, j) {
        let end = find_cfg_test_statement_end(tokens, j, tokens.len(), decl_context)?
            .ok_or_else(|| format!("malformed attributed #[cfg(test)] statement at token {j}"))?;
        return Ok(Some((end, Vec::new())));
    }
    Err(format!(
        "unsupported #[cfg(test)] item at token {j}: {keyword}"
    ))
}

fn normalize_macro_ident(text: &str) -> String {
    text.strip_prefix("r#").unwrap_or(text).to_string()
}

fn is_rust_non_path_keyword(ident: &str) -> bool {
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

fn is_valid_macro_path_segment(raw: &str, is_final: bool) -> bool {
    if let Some(stripped) = raw.strip_prefix("r#") {
        !matches!(stripped, "self" | "super" | "crate" | "Self")
    } else if is_rust_non_path_keyword(raw) {
        false
    } else {
        !(is_final && matches!(raw, "self" | "super" | "crate"))
    }
}

fn is_validated_macro_path(segments: &[String]) -> bool {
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

fn skip_production_macro_rules_definition(
    tokens: &[Tok],
    start: usize,
) -> Result<Option<usize>, String> {
    if !tokens_ident_is(tokens, start, "macro_rules") || !tokens_is(tokens, start + 1, "!") {
        return Ok(None);
    }
    match tokens.get(start + 2) {
        Some(tok) if tok.kind == TokKind::Ident => {}
        _ => {
            return Err(format!(
                "malformed macro_rules definition missing name at token {start}"
            ));
        }
    }
    let delim = start + 3;
    let (open, close) = match tokens.get(delim) {
        Some(tok) if tok.text == "{" => ("{", "}"),
        Some(tok) if tok.text == "(" => ("(", ")"),
        Some(tok) if tok.text == "[" => ("[", "]"),
        _ => {
            return Err(format!("malformed macro_rules definition at token {start}"));
        }
    };
    let mut end = matching_delim_end(tokens, delim, open, close)
        .ok_or_else(|| format!("unclosed macro_rules definition at token {start}"))?;
    if tokens_is(tokens, end, ";") {
        end += 1;
    }
    Ok(Some(end))
}

fn production_macro_invocation_end(
    tokens: &[Tok],
    start: usize,
) -> Result<Option<(usize, Vec<String>)>, String> {
    let Some(first) = tokens.get(start) else {
        return Ok(None);
    };
    if first.kind != TokKind::Ident {
        return Ok(None);
    }
    if !is_valid_macro_path_segment(&first.text, false) {
        return Ok(None);
    }
    let mut last_raw = first.text.clone();
    let mut segments = vec![normalize_macro_ident(&first.text)];
    let mut j = start + 1;
    while tokens_is(tokens, j, ":") && tokens_is(tokens, j + 1, ":") {
        match tokens.get(j + 2) {
            Some(tok) if tok.kind == TokKind::Ident => {
                if !is_valid_macro_path_segment(&tok.text, false) {
                    return Ok(None);
                }
                last_raw = tok.text.clone();
                segments.push(normalize_macro_ident(&tok.text));
                j += 3;
            }
            _ => return Ok(None),
        }
    }
    if !is_valid_macro_path_segment(&last_raw, true) {
        return Ok(None);
    }
    if !tokens_is(tokens, j, "!") {
        return Ok(None);
    }
    j += 1;
    let (open, close) = match tokens.get(j) {
        Some(tok) if tok.text == "{" => ("{", "}"),
        Some(tok) if tok.text == "(" => ("(", ")"),
        Some(tok) if tok.text == "[" => ("[", "]"),
        _ => return Ok(None),
    };
    let mut end = matching_delim_end(tokens, j, open, close)
        .ok_or_else(|| format!("unclosed macro invocation at token {start}"))?;
    if tokens_is(tokens, end, ";") {
        end += 1;
    }
    Ok(Some((end, segments)))
}

#[allow(clippy::too_many_arguments)]
fn strip_cfg_test_range(
    tokens: &[Tok],
    start: usize,
    end: usize,
    module_path: &mut Vec<String>,
    out: &mut Vec<Tok>,
    external: &mut Vec<String>,
    prod_external: &mut Vec<String>,
    prod_inline: &mut Vec<String>,
    strip_opaque_macros: bool,
) -> Result<(), String> {
    let mut delim_stack = vec![CfgDelimFrame::new(CfgDelimKind::Other)];
    let mut i = start;
    while i < end {
        let attr_start = tokens_is(tokens, i, "#")
            && (tokens_is(tokens, i + 1, "[")
                || (tokens_is(tokens, i + 1, "!") && tokens_is(tokens, i + 2, "[")));
        if attr_start {
            let chain_start = i;
            let mut cursor = i;
            let mut saw_cfg_test = false;
            let mut executable_before_cfg_test: Vec<(usize, usize)> = Vec::new();
            let mut executable_all: Vec<(usize, usize)> = Vec::new();
            while let Some((attr_end, is_cfg_test, is_inner)) = parse_attribute(tokens, cursor)? {
                if attr_end > end {
                    return Err(format!(
                        "attribute at token {cursor} escapes its module range"
                    ));
                }
                if is_cfg_test {
                    if is_inner {
                        return Err(format!(
                            "unsupported inner #[cfg(test)] attribute at token {cursor}"
                        ));
                    }
                    saw_cfg_test = true;
                } else if !strip_opaque_macros
                    && !is_non_executable_attribute(tokens, cursor, attr_end)
                {
                    executable_all.push((cursor, attr_end));
                    if !saw_cfg_test {
                        executable_before_cfg_test.push((cursor, attr_end));
                    }
                }
                cursor = attr_end;
                let next_attr = tokens_is(tokens, cursor, "#")
                    && (tokens_is(tokens, cursor + 1, "[")
                        || (tokens_is(tokens, cursor + 1, "!")
                            && tokens_is(tokens, cursor + 2, "[")));
                if next_attr {
                    continue;
                }
                break;
            }
            if cursor > chain_start {
                if saw_cfg_test {
                    for (a_start, a_end) in executable_before_cfg_test {
                        out.extend_from_slice(&tokens[a_start..a_end]);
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
                    let (item_end, external_modules) = parse_cfg_test_item(
                        tokens,
                        cursor,
                        decl_context,
                    )?
                    .ok_or_else(|| {
                        format!(
                            "malformed #[cfg(test)] item after attributes at token {chain_start}"
                        )
                    })?;
                    if item_end > end {
                        return Err(format!(
                            "cfg(test) item at token {chain_start} escapes its module range"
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
                    out.extend_from_slice(&tokens[a_start..a_end]);
                }
                i = cursor;
                continue;
            }
        }
        if delim_stack.len() == 1
            && tokens_ident_is(tokens, i, "mod")
            && matches!(tokens.get(i + 1), Some(tok) if tok.kind == TokKind::Ident)
        {
            let mod_name = normalize_macro_ident(&tokens[i + 1].text);
            if tokens_is(tokens, i + 2, ";") {
                let mut parts = module_path.clone();
                parts.push(mod_name);
                prod_external.push(parts.join("/"));
                out.extend_from_slice(&tokens[i..i + 3]);
                i += 3;
                continue;
            }
            if tokens_is(tokens, i + 2, "{") {
                let close = matching_delim_end(tokens, i + 2, "{", "}")
                    .ok_or_else(|| format!("unclosed inline mod at token {i}"))?;
                if close > end {
                    return Err(format!("inline mod at token {i} escapes its module range"));
                }
                let mut parts = module_path.clone();
                parts.push(mod_name.clone());
                prod_inline.push(parts.join("/"));
                out.push(tokens[i].clone());
                out.push(tokens[i + 1].clone());
                out.push(tokens[i + 2].clone());
                module_path.push(mod_name);
                strip_cfg_test_range(
                    tokens,
                    i + 3,
                    close - 1,
                    module_path,
                    out,
                    external,
                    prod_external,
                    prod_inline,
                    strip_opaque_macros,
                )?;
                module_path.pop();
                out.push(tokens[close - 1].clone());
                i = close;
                continue;
            }
        }
        if let Some(def_end) = skip_production_macro_rules_definition(tokens, i)? {
            if !strip_opaque_macros {
                out.extend_from_slice(&tokens[i..def_end]);
            }
            i = def_end;
            continue;
        }
        if let Some((macro_end, segments)) = production_macro_invocation_end(tokens, i)? {
            if !is_validated_macro_path(&segments) {
                if !strip_opaque_macros {
                    out.extend_from_slice(&tokens[i..macro_end]);
                }
                i = macro_end;
                continue;
            } else {
                // Allowlisted macro invocation: preserve invocation tokens verbatim
                // in both projections instead of descending into argument tokens that
                // may contain #[cfg(test)] misinterpreted as real cfg attributes.
                out.extend_from_slice(&tokens[i..macro_end]);
            }
            i = macro_end;
            continue;
        }
        let tok = &tokens[i];
        if tok.kind == TokKind::Ident {
            let text = tok.text.as_str();
            let is_raw = text.starts_with("r#");
            let is_union = !is_raw && text == "union" && is_union_item_header(tokens, i);
            let top = delim_stack.last_mut().expect("root frame");
            if !is_raw {
                match text {
                    "struct" => {
                        if top.header_angle_depth == 0 && !top.in_where {
                            top.pending_decl = CfgPendingDecl::StructOrUnion;
                            top.in_where = false;
                        }
                    }
                    "enum" => {
                        if top.header_angle_depth == 0 && !top.in_where {
                            top.pending_decl = CfgPendingDecl::Enum;
                            top.in_where = false;
                        }
                    }
                    "union" if is_union => {
                        if top.header_angle_depth == 0 && !top.in_where {
                            top.pending_decl = CfgPendingDecl::StructOrUnion;
                            top.in_where = false;
                        }
                    }
                    "fn" => {
                        if top.header_angle_depth == 0 && !top.in_where {
                            top.pending_decl = CfgPendingDecl::FnParams;
                            top.in_where = false;
                        }
                    }
                    "impl" | "trait" | "type" => {
                        if top.header_angle_depth == 0 && !top.in_where {
                            top.pending_decl = CfgPendingDecl::GenericHeader;
                            top.in_where = false;
                        }
                    }
                    "where" => {
                        if top.header_angle_depth == 0 && top.pending_decl != CfgPendingDecl::None {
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
        } else if tok.kind == TokKind::Punct {
            match tok.text.as_str() {
                "<" => {
                    let top = delim_stack.last_mut().expect("root frame");
                    if top.pending_decl != CfgPendingDecl::None {
                        top.header_angle_depth += 1;
                    }
                }
                ">" => {
                    let prev_arrow_or_fat = i > 0
                        && tokens[i - 1].kind == TokKind::Punct
                        && (tokens[i - 1].text == "-" || tokens[i - 1].text == "=");
                    let top = delim_stack.last_mut().expect("root frame");
                    if top.pending_decl != CfgPendingDecl::None
                        && top.header_angle_depth > 0
                        && !prev_arrow_or_fat
                    {
                        top.header_angle_depth -= 1;
                    }
                }
                ";" => {
                    let top = delim_stack.last_mut().expect("root frame");
                    top.pending_decl = CfgPendingDecl::None;
                    top.in_where = false;
                    top.header_angle_depth = 0;
                }
                "," => {
                    let top = delim_stack.last_mut().expect("root frame");
                    if top.kind == CfgDelimKind::EnumBody {
                        top.enum_expect_variant_brace = false;
                        top.enum_in_discriminant = false;
                    }
                }
                "=" => {
                    let top = delim_stack.last_mut().expect("root frame");
                    if top.kind == CfgDelimKind::EnumBody {
                        top.enum_expect_variant_brace = false;
                        top.enum_in_discriminant = true;
                    }
                    if top.pending_decl == CfgPendingDecl::GenericHeader
                        && top.header_angle_depth == 0
                    {
                        top.pending_decl = CfgPendingDecl::None;
                        top.in_where = false;
                    }
                }
                "(" => {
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
                "[" => {
                    let top = delim_stack.last_mut().expect("root frame");
                    if top.kind == CfgDelimKind::EnumBody {
                        top.enum_expect_variant_brace = false;
                    }
                    delim_stack.push(CfgDelimFrame::new(CfgDelimKind::Other));
                }
                "{" => {
                    let top = delim_stack.last_mut().expect("root frame");
                    let child_kind = if top.header_angle_depth == 0
                        && top.pending_decl == CfgPendingDecl::StructOrUnion
                    {
                        top.pending_decl = CfgPendingDecl::None;
                        top.in_where = false;
                        CfgDelimKind::StructBody
                    } else if top.header_angle_depth == 0
                        && top.pending_decl == CfgPendingDecl::Enum
                    {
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
                ")" | "]" | "}" if delim_stack.len() > 1 => {
                    delim_stack.pop();
                }
                _ => {}
            }
        }
        out.push(tokens[i].clone());
        i += 1;
    }
    Ok(())
}

fn strip_cfg_test_modules(tokens: &[Tok]) -> Result<(Vec<Tok>, Vec<String>), String> {
    strip_cfg_test_modules_with_macro_mode(tokens, true)
}

fn resolve_test_only_external_modules(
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

fn strip_cfg_test_modules_with_macro_mode(
    tokens: &[Tok],
    strip_opaque_macros: bool,
) -> Result<(Vec<Tok>, Vec<String>), String> {
    let (out, external, _prod_external) =
        strip_cfg_test_modules_with_macro_mode_and_prod(tokens, strip_opaque_macros)?;
    Ok((out, external))
}

#[allow(clippy::type_complexity)]
fn strip_cfg_test_modules_with_macro_mode_and_prod(
    tokens: &[Tok],
    strip_opaque_macros: bool,
) -> Result<(Vec<Tok>, Vec<String>, Vec<String>), String> {
    let mut out = Vec::new();
    let mut external = Vec::new();
    let mut prod_external = Vec::new();
    let mut prod_inline = Vec::new();
    let mut module_path = Vec::new();
    strip_cfg_test_range(
        tokens,
        0,
        tokens.len(),
        &mut module_path,
        &mut out,
        &mut external,
        &mut prod_external,
        &mut prod_inline,
        strip_opaque_macros,
    )?;
    let external = resolve_test_only_external_modules(external, &prod_external, &prod_inline)?;
    Ok((out, external, prod_external))
}

fn module_logical_path(rel: &str) -> &str {
    rel.strip_suffix("/mod.rs")
        .or_else(|| rel.strip_suffix(".rs"))
        .unwrap_or(rel)
}

fn module_logical_depth(rel: &str) -> usize {
    module_logical_path(rel).split('/').count()
}

fn is_excluded_module_path(rel: &str, excluded: &[String]) -> bool {
    excluded.iter().any(|prefix| {
        if prefix.ends_with('/') {
            rel.starts_with(prefix.as_str())
        } else {
            rel == prefix.as_str()
        }
    })
}

fn module_child_base(rel: &str) -> String {
    if let Some(dir) = rel.strip_suffix("/mod.rs") {
        format!("{dir}/")
    } else if let Some(stem) = rel.strip_suffix(".rs") {
        format!("{stem}/")
    } else {
        format!("{rel}/")
    }
}

fn production_tokens_from_modules(
    sources: &[(&str, &str)],
) -> Result<Vec<(String, Vec<Tok>)>, String> {
    production_tokens_from_modules_with_macro_mode(sources, true)
}

fn production_tokens_from_modules_with_macro_mode(
    sources: &[(&str, &str)],
    strip_opaque_macros: bool,
) -> Result<Vec<(String, Vec<Tok>)>, String> {
    if sources.is_empty() {
        return Err("no Ladybug module sources found".to_string());
    }
    let mut order: Vec<usize> = (0..sources.len()).collect();
    order.sort_by(|&a, &b| {
        module_logical_depth(sources[a].0)
            .cmp(&module_logical_depth(sources[b].0))
            .then_with(|| sources[a].0.cmp(sources[b].0))
    });
    let mut retained: Vec<(usize, String, Vec<Tok>)> = Vec::new();
    let mut excluded: Vec<String> = Vec::new();
    let mut allowed: Vec<String> = Vec::new();
    if let Some(&root_idx) = order.first() {
        allowed.push(sources[root_idx].0.to_string());
    }
    for idx in order {
        let (rel, src) = sources[idx];
        if is_excluded_module_path(rel, &excluded) {
            continue;
        }
        if !allowed.iter().any(|allowed_rel| allowed_rel == rel) {
            return Err(format!(
                "orphan module file {rel}: not declared by any reachable module"
            ));
        }
        let tokens = lex_rust(src).map_err(|error| format!("{rel}: {error}"))?;
        let (code, external, prod_external) =
            strip_cfg_test_modules_with_macro_mode_and_prod(&tokens, strip_opaque_macros)
                .map_err(|error| format!("{rel}: {error}"))?;
        let base = module_child_base(rel);
        for external_path in &prod_external {
            for candidate in [
                format!("{base}{external_path}.rs"),
                format!("{base}{external_path}/mod.rs"),
            ] {
                if !allowed.iter().any(|allowed_rel| allowed_rel == &candidate) {
                    allowed.push(candidate);
                }
            }
        }
        for external_path in external {
            excluded.push(format!("{base}{external_path}.rs"));
            excluded.push(format!("{base}{external_path}/"));
        }
        if !code.is_empty() {
            retained.push((idx, rel.to_string(), code));
        }
    }
    if retained.is_empty() {
        return Err("no production Ladybug module sources found".to_string());
    }
    retained.sort_by_key(|(idx, _, _)| *idx);
    Ok(retained
        .into_iter()
        .map(|(_, rel, tokens)| (rel, tokens))
        .collect())
}

fn find_trait_body(tokens: &[Tok], trait_name: &str) -> Option<(usize, usize)> {
    let mut i = 0usize;
    while i + 1 < tokens.len() {
        if tokens_ident_is(tokens, i, "trait") && tokens_ident_is(tokens, i + 1, trait_name) {
            let mut j = i + 2;
            while j < tokens.len() {
                if tokens[j].kind == TokKind::Punct {
                    match tokens[j].text.as_str() {
                        "{" => {
                            let close = matching_delim_end(tokens, j, "{", "}")?;
                            return Some((j + 1, close - 1));
                        }
                        ";" => break,
                        "(" => {
                            j = matching_delim_end(tokens, j, "(", ")")?;
                            continue;
                        }
                        "[" => {
                            j = matching_delim_end(tokens, j, "[", "]")?;
                            continue;
                        }
                        _ => {}
                    }
                }
                j += 1;
            }
        }
        i += 1;
    }
    None
}

fn tokens_contain_trait_method_declaration(tokens: &[Tok], trait_name: &str, name: &str) -> bool {
    let Some((body_start, body_end)) = find_trait_body(tokens, trait_name) else {
        return false;
    };
    let mut i = body_start;
    let mut depth = 0usize;
    while i < body_end {
        if tokens[i].kind == TokKind::Punct {
            match tokens[i].text.as_str() {
                "{" => {
                    depth += 1;
                    i += 1;
                    continue;
                }
                "}" => {
                    depth = depth.saturating_sub(1);
                    i += 1;
                    continue;
                }
                "(" => {
                    let Some(end) = matching_delim_end(tokens, i, "(", ")") else {
                        return false;
                    };
                    i = end;
                    continue;
                }
                "[" => {
                    let Some(end) = matching_delim_end(tokens, i, "[", "]") else {
                        return false;
                    };
                    i = end;
                    continue;
                }
                _ => {}
            }
        }
        if depth == 0
            && tokens_ident_is(tokens, i, "fn")
            && tokens_ident_is(tokens, i + 1, name)
            && matches!(
                tokens.get(i + 2),
                Some(tok) if tok.kind == TokKind::Punct && (tok.text == "(" || tok.text == "<")
            )
        {
            return true;
        }
        i += 1;
    }
    false
}

fn tokens_contain_top_level_pub_struct(tokens: &[Tok], name: &str) -> bool {
    let mut i = 0usize;
    let mut depth = 0usize;
    while i < tokens.len() {
        if tokens[i].kind == TokKind::Punct {
            match tokens[i].text.as_str() {
                "{" => {
                    depth += 1;
                    i += 1;
                    continue;
                }
                "}" => {
                    depth = depth.saturating_sub(1);
                    i += 1;
                    continue;
                }
                "(" => {
                    let Some(end) = matching_delim_end(tokens, i, "(", ")") else {
                        return false;
                    };
                    i = end;
                    continue;
                }
                "[" => {
                    let Some(end) = matching_delim_end(tokens, i, "[", "]") else {
                        return false;
                    };
                    i = end;
                    continue;
                }
                _ => {}
            }
        }
        if depth == 0
            && tokens_ident_is(tokens, i, "pub")
            && tokens_ident_is(tokens, i + 1, "struct")
            && tokens_ident_is(tokens, i + 2, name)
        {
            return true;
        }
        i += 1;
    }
    false
}

/// The equality predicate must sit inside `find_active_exact_content` itself.
/// The module tree holds a second `AND m.content = '{}'`, so a whole-tree
/// search cannot tell which statement carries it.
fn check_exact_content_item(modules: &[(&str, &str)]) -> Result<(), String> {
    let mut bodies = 0;
    for (rel, tokens) in production_tokens_from_modules(modules)? {
        for start in 0..tokens.len().saturating_sub(1) {
            if tokens[start].text != "fn" || tokens[start + 1].text != "find_active_exact_content" {
                continue;
            }
            let end = find_item_block_or_semi_end(&tokens, start)
                .ok_or_else(|| format!("{rel}: find_active_exact_content has no end"))?;
            if tokens[end - 1].text != "}" {
                continue;
            }
            bodies += 1;
            let body = tokens[start..end]
                .iter()
                .map(|tok| tok.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            if !body.contains("AND m.content = '{}'") {
                return Err(format!(
                    "{rel}: find_active_exact_content must match content by equality"
                ));
            }
        }
    }
    if bodies == 0 {
        return Err("no find_active_exact_content body in the Ladybug modules".to_string());
    }
    Ok(())
}

fn check_raw_distance_semantic_contract(
    modules: &[(&str, &str)],
    traits: &str,
) -> Result<(), String> {
    let production = production_tokens_from_modules(modules)?;
    let join_ladybug = |production: &[(String, Vec<Tok>)]| {
        production
            .iter()
            .map(|(_, tokens)| {
                tokens
                    .iter()
                    .map(|tok| tok.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let ladybug = join_ladybug(&production);
    let negative_production = production_tokens_from_modules_with_macro_mode(modules, false)?;
    let negative_ladybug = join_ladybug(&negative_production);
    // Exact-identifier lane: equality matching, not substring matching.
    if !ladybug.contains("AND m.content = '{}'") {
        return Err("exact-content dedup must match content by equality".to_string());
    }
    if ladybug.contains("m.content LIKE") || negative_ladybug.contains("m.content LIKE") {
        return Err("the dedup lane must never degrade to LIKE matching".to_string());
    }

    // Raw-distance lane: ordered by the raw distance itself, ties broken by
    // the deterministic id ordering, never by a boosted score.
    if !ladybug.contains("ORDER BY dist ASC, m.id ASC") {
        return Err(
            "raw distance candidates must be ordered by raw distance ASC with deterministic id tie-break"
                .to_string(),
        );
    }
    if !ladybug.contains("array_distance(m.embedding, ") {
        return Err(
            "raw distance must be measured by the engine's array_distance, not recomputed"
                .to_string(),
        );
    }

    // R16: a vector written into SQL is always decimal (0 → "0.0"), so the
    // ARRAY_DISTANCE binder never sees a pure-integer array.
    if !(ladybug.contains("\".0\"") || ladybug.contains("\"0.0\"")) {
        return Err("R16 decimalization of integer vector components must ship".to_string());
    }

    // The trait surface the lane implements, read from production tokens so
    // comments, doc comments, and string literals cannot satisfy it.
    let trait_tokens = lex_rust(traits)?;
    let (trait_code, _) = strip_cfg_test_modules(&trait_tokens)?;
    for name in ["nearest_by_raw_distance", "find_active_exact_content"] {
        if !tokens_contain_trait_method_declaration(&trait_code, "VectorStore", name) {
            return Err(format!("traits.rs must declare the contract name: {name}"));
        }
    }
    for name in [
        "RawDistanceQuery",
        "RawDistanceCandidate",
        "ExactContentCandidate",
    ] {
        if !tokens_contain_top_level_pub_struct(&trait_code, name) {
            return Err(format!("traits.rs must declare the contract name: {name}"));
        }
    }
    Ok(())
}

/// The shipped source of the exact-identifier/raw-distance lane carries its
/// semantic contract: exact `=` content matching (not a LIKE/prefix match),
/// raw-distance ASC ordering with a deterministic tie-break on id, and the R16
/// integer-array decimalization that keeps the ARRAY_DISTANCE binder valid.
#[test]
fn undeclared_child_module_cannot_supply_lane_contract() {
    let tree = write_temp_tree(
        "orphan-recall-child",
        &[
            ("ladybug.rs", "pub mod live;\n"),
            ("ladybug/live.rs", "pub fn live() {}\n"),
            ("ladybug/aaa.rs", valid_lane_source()),
        ],
    );
    let modules = read_module_tree(&tree.join("ladybug.rs")).expect("fixture module tree readable");
    let sources = as_sources(&modules);
    let error = check_raw_distance_semantic_contract(&sources, valid_traits_source())
        .expect_err("an undeclared orphan child module must not satisfy the lane contract");
    let _ = std::fs::remove_dir_all(&tree);
    assert!(
        error.contains("orphan module file ladybug/aaa.rs"),
        "error must name the orphan module: {error}"
    );
}

#[test]
fn raw_distance_lane_source_carries_the_semantic_contract() {
    let root_file = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/store/ladybug.rs");
    let modules = read_module_tree(&root_file).expect("Ladybug module tree readable");
    let sources = as_sources(&modules);
    let traits = std::fs::read_to_string("src/traits.rs").expect("traits.rs readable");
    check_raw_distance_semantic_contract(&sources, &traits)
        .unwrap_or_else(|error| panic!("{error}"));
    check_exact_content_item(&sources).unwrap_or_else(|error| panic!("{error}"));
}

fn valid_lane_source() -> &'static str {
    "const EXACT: &str = \"AND m.content = '{}'\";\n\
     const ORDER: &str = \"ORDER BY dist ASC, m.id ASC\";\n\
     const DIST: &str = \"array_distance(m.embedding, {})\";\n\
     const DECIMAL: &str = \"0.0\";\n"
}

fn valid_traits_source() -> &'static str {
    "pub trait VectorStore {\n\
         fn nearest_by_raw_distance();\n\
         fn find_active_exact_content();\n\
     }\n\
     pub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\n\
     pub struct ExactContentCandidate;\n"
}

#[test]
fn mutated_raw_distance_contracts_are_rejected() {
    let traits = valid_traits_source();
    check_raw_distance_semantic_contract(&[("ladybug.rs", valid_lane_source())], traits)
        .expect("control fixture must pass");

    // Item-level check: a second copy of the predicate elsewhere in the tree
    // must not stand in for the one inside `find_active_exact_content`.
    let good = "fn find_active_exact_content() { let q = \"AND m.content = '{}'\"; }\n";
    check_exact_content_item(&[("ladybug.rs", good)]).expect("control item must pass");
    let decoy = "fn find_active_exact_content() { let q = \"AND m.content CONTAINS '{}'\"; }\n\
                 fn other() { let q = \"AND m.content = '{}'\"; }\n";
    let error = check_exact_content_item(&[("ladybug.rs", decoy)])
        .expect_err("a predicate outside the item must not satisfy it");
    assert!(error.contains("must match content by equality"), "{error}");
    let declaration_only = "trait T { fn find_active_exact_content(); }\n";
    check_exact_content_item(&[("ladybug.rs", declaration_only)])
        .expect_err("a declaration without a body must not satisfy the check");

    // Text the compiler drops must not stand in for the predicate either.
    for (label, body) in [
        (
            "comment",
            "// AND m.content = '{}'\n let q = \"AND m.content CONTAINS '{}'\";",
        ),
        (
            "cfg(test)",
            "#[cfg(test)] let t = \"AND m.content = '{}'\"; let q = \"AND m.content CONTAINS '{}'\";",
        ),
    ] {
        let source = format!("fn find_active_exact_content() {{ {body} }}\n");
        check_exact_content_item(&[("ladybug.rs", source.as_str())]).expect_err(&format!(
            "a predicate in a {label} must not satisfy the check"
        ));
    }

    let cases: [(&str, &str, &str); 5] = [
        (
            "AND m.content = '{}'",
            "AND m.content LIKE '{}'",
            "exact-content dedup must match content by equality",
        ),
        (
            "const DECIMAL: &str = \"0.0\";",
            "const DECIMAL: &str = \"0.0\";\nconst LIKE: &str = \"AND m.content LIKE '{}'\";",
            "must never degrade to LIKE",
        ),
        (
            "ORDER BY dist ASC, m.id ASC",
            "ORDER BY score DESC, m.id ASC",
            "ordered by raw distance ASC",
        ),
        (
            "array_distance(m.embedding, {}",
            "dot_product(m.embedding, {}",
            "array_distance",
        ),
        (
            "const DECIMAL: &str = \"0.0\";",
            "const DECIMAL: &str = \"0\";",
            "R16 decimalization",
        ),
    ];
    for (old, replace_with, expected_error) in cases {
        let mutated = valid_lane_source().replace(old, replace_with);
        assert_ne!(
            mutated,
            valid_lane_source(),
            "mutation fixture must change source: {expected_error}"
        );
        let error = check_raw_distance_semantic_contract(&[("ladybug.rs", &mutated)], traits)
            .expect_err("mutated contract must fail");
        assert!(
            error.contains(expected_error),
            "error should name {expected_error:?}, got: {error}"
        );
    }
    for missing in [
        "nearest_by_raw_distance",
        "find_active_exact_content",
        "RawDistanceQuery",
        "RawDistanceCandidate",
        "ExactContentCandidate",
    ] {
        let mutated_traits = valid_traits_source().replace(missing, "removed_name");
        let error = check_raw_distance_semantic_contract(
            &[("ladybug.rs", valid_lane_source())],
            &mutated_traits,
        )
        .expect_err("missing trait contract name must fail");
        assert!(
            error.contains(missing),
            "error should name the missing trait name {missing}: {error}"
        );
    }
}

#[test]
fn cfg_test_item_stripper_removes_all_item_kinds() {
    let source = "pub fn keep_production() {}\n\
        #[cfg(test)] impl GoneImpl { fn gone_method() {} }\n\
        #[cfg(test)] fn gone_fn() {}\n\
        #[cfg(test)] const GONE_CONST: &str = \"gone\";\n\
        #[cfg(test)] static GONE_STATIC: usize = 0;\n\
        #[cfg(test)] struct GoneStruct;\n\
        #[cfg(test)] enum GoneEnum { A }\n\
        #[cfg(test)] type GoneType = usize;\n\
        #[cfg(test)] trait GoneTrait { fn gone_trait_fn(); }\n\
        #[cfg(test)] use std::fmt::Debug as GoneUse;\n\
        #[cfg(test)] mod gone_module;\n\
        #[cfg(test)] tokio::task_local! { static GONE_MACRO: i32; }\n\
        #[cfg(test)] thread_local! { static GONE_THREAD: i32 = const { 0 }; }\n\
        #[cfg(test)] path::to::item_mac! { fn gone_macro_fn() {} }\n\
        #[cfg(test)] paren_mac!(GONE_PAREN);\n\
        #[cfg(test)] bracket_mac![GONE_BRACKET];\n\
        #[cfg(test)] spaced :: path :: mac ! { fn gone_spaced_fn() {} }\n";
    let (code, external) = strip_cfg_test_modules(&lex_rust(source).expect("fixture must lex"))
        .expect("fixture cfg items must parse");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        text.contains("keep_production"),
        "production item must remain"
    );
    for removed in [
        "GoneImpl",
        "gone_method",
        "gone_fn",
        "GONE_CONST",
        "GONE_STATIC",
        "GoneStruct",
        "GoneEnum",
        "GoneType",
        "GoneTrait",
        "gone_trait_fn",
        "GoneUse",
        "GONE_MACRO",
        "GONE_THREAD",
        "gone_macro_fn",
        "GONE_PAREN",
        "GONE_BRACKET",
        "gone_spaced_fn",
    ] {
        assert!(
            !text.contains(removed),
            "cfg(test) item {removed} must be stripped: {text}"
        );
    }
    assert_eq!(external, vec!["gone_module".to_string()]);
}

#[test]
fn unparseable_cfg_test_items_fail_closed() {
    for (label, source) in [
        (
            "unclosed item macro",
            "pub fn keep() {}\n#[cfg(test)]\ntokio::task_local! {\n    static X: i32;\n",
        ),
        (
            "macro missing delimiter",
            "pub fn keep() {}\n#[cfg(test)]\ntokio::task_local!\n",
        ),
        (
            "malformed fn item",
            "pub fn keep() {}\n#[cfg(test)]\nfn broken(\n",
        ),
        (
            "unknown item-like syntax",
            "pub fn keep() {}\n#[cfg(test)]\nunsupported_junk item;\n",
        ),
    ] {
        let error = production_tokens_from_modules(&[("ladybug.rs", source)])
            .expect_err(&format!("{label} must fail closed"));
        assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "{label}: error must name the cfg(test) parse failure: {error}"
        );
    }
}

#[test]
fn comment_only_or_test_only_lane_does_not_satisfy_contract() {
    let traits = valid_traits_source();

    let lane_cases = [
        (
            "exact equality",
            "const EXACT: &str = \"AND m.content = '{}'\";",
            "const EXACT: &str = \"AND m.content = 'other'\";",
            "AND m.content = '{}'",
            "exact-content dedup must match content by equality",
        ),
        (
            "raw-distance ordering",
            "const ORDER: &str = \"ORDER BY dist ASC, m.id ASC\";",
            "const ORDER: &str = \"ORDER BY id\";",
            "ORDER BY dist ASC, m.id ASC",
            "ordered by raw distance ASC",
        ),
        (
            "array_distance",
            "const DIST: &str = \"array_distance(m.embedding, {})\";",
            "const DIST: &str = \"dot_product(m.embedding, {})\";",
            "array_distance(m.embedding, ",
            "array_distance",
        ),
        (
            "R16 decimalization",
            "const DECIMAL: &str = \"0.0\";",
            "const DECIMAL: &str = \"0\";",
            "\"0.0\"",
            "R16 decimalization",
        ),
    ];
    for (assertion, production_line, mutated_line, needle, expected_error) in lane_cases {
        let production = valid_lane_source().replace(production_line, mutated_line);
        assert_ne!(
            production,
            *valid_lane_source(),
            "{assertion}: fixture must remove the production marker"
        );
        let fixtures = [
            ("line comment", format!("// {needle}")),
            ("block comment", format!("/* {needle} */")),
            (
                "cfg(test) const",
                format!("#[cfg(test)] const FAKE: &str = r#\"{needle}\"#;"),
            ),
            (
                "cfg(test) module",
                format!("#[cfg(test)] mod tests {{ const FAKE: &str = r#\"{needle}\"#; }}"),
            ),
            (
                "cfg(test) macro invocation",
                format!("#[cfg(test)] tokio::task_local! {{ static FAKE: () = r#\"{needle}\"#; }}"),
            ),
            (
                "path-qualified cfg(test) macro invocation",
                format!("#[cfg(test)] std::thread_local! {{ static FAKE: () = r#\"{needle}\"#; }}"),
            ),
            (
                "cfg(test) attributed let",
                format!("#[cfg(test)] let _ = r#\"{needle}\"#;"),
            ),
        ];
        for (label, extra) in fixtures {
            let fixture = format!("{production}\n{extra}\n");
            let error = check_raw_distance_semantic_contract(&[("ladybug.rs", &fixture)], traits)
                .expect_err(
                "marker present only in a comment or test-only item must not satisfy the lane contract",
            );
            assert!(
                error.contains(expected_error),
                "{assertion} via {label}: expected {expected_error:?}, got: {error}"
            );
        }
        let path_source = format!("fn lane() {{ let _ = r#\"{needle}\"#; }}\n");
        let path_root = format!("{production}\n#[cfg(test)]\nmod tests {{ mod vector_store; }}\n");
        let path_modules = [
            ("ladybug.rs", path_root.as_str()),
            ("ladybug/tests/vector_store.rs", path_source.as_str()),
        ];
        let error = check_raw_distance_semantic_contract(&path_modules, traits)
            .expect_err("marker under a tests module path must not satisfy the lane contract");
        assert!(
            error.contains(expected_error),
            "{assertion} via tests path: expected {expected_error:?}, got: {error}"
        );
        let external_root = format!("{production}\n#[cfg(test)]\nmod tests;\n");
        let external_modules = [
            ("ladybug.rs", external_root.as_str()),
            ("ladybug/tests.rs", path_source.as_str()),
        ];
        let error = check_raw_distance_semantic_contract(&external_modules, traits).expect_err(
            "marker in an external cfg(test) module must not satisfy the lane contract",
        );
        assert!(
            error.contains(expected_error),
            "{assertion} via external cfg(test) module: expected {expected_error:?}, got: {error}"
        );
    }

    let path_only = [
        (
            "ladybug.rs",
            "pub struct LadybugStore;\n#[cfg(test)]\nmod tests { mod vector_store; }\n",
        ),
        (
            "ladybug/tests/vector_store.rs",
            "fn lane() {\n    let a = \"AND m.content = '{}'\";\n    let b = \"ORDER BY dist ASC, m.id ASC\";\n    let c = \"array_distance(m.embedding, {})\";\n    let d = \"0.0\";\n}\n",
        ),
    ];
    let error = check_raw_distance_semantic_contract(&path_only, traits)
        .expect_err("lane tokens under a tests module path must not satisfy the contract");
    assert!(
        error.contains("exact-content dedup must match content by equality"),
        "error should name equality: {error}"
    );

    let external_test_only = [
        (
            "ladybug.rs",
            "pub struct LadybugStore;\n#[cfg(test)]\nmod tests;\n",
        ),
        (
            "ladybug/tests.rs",
            "fn lane() {\n    let a = \"AND m.content = '{}'\";\n    let b = \"ORDER BY dist ASC, m.id ASC\";\n    let c = \"array_distance(m.embedding, {})\";\n    let d = \"0.0\";\n}\n",
        ),
    ];
    let error = check_raw_distance_semantic_contract(&external_test_only, traits)
        .expect_err("external #[cfg(test)] module lane must not satisfy the contract");
    assert!(
        error.contains("exact-content dedup must match content by equality"),
        "error should name equality: {error}"
    );
}

#[test]
fn nested_external_cfg_test_module_does_not_supply_lane_evidence() {
    let traits = valid_traits_source();
    let cases = [
        (
            "nested-inline-fake",
            "pub struct LadybugStore;\nmod inline {\n    #[cfg(test)]\n    mod fake;\n}\n",
            "ladybug/inline/fake.rs",
        ),
        (
            "deeply-nested-inline-fake",
            "pub struct LadybugStore;\nmod outer {\n    mod inner {\n        #[cfg(test)]\n        mod fake;\n    }\n}\n",
            "ladybug/outer/inner/fake.rs",
        ),
    ];
    for (label, root_source, child_rel) in cases {
        let modules = [
            ("ladybug.rs", root_source),
            (child_rel, valid_lane_source()),
        ];
        let error = check_raw_distance_semantic_contract(&modules, traits).expect_err(
            "lane markers in a nested externally declared cfg(test) module must not satisfy the contract",
        );
        assert!(
            error.contains("exact-content dedup must match content by equality"),
            "{label}: error should name equality: {error}"
        );
    }
    let dir_modules = [
        (
            "ladybug.rs",
            "pub struct LadybugStore;\nmod inline {\n    #[cfg(test)]\n    mod fake;\n}\n",
        ),
        ("ladybug/inline/fake/nested.rs", valid_lane_source()),
    ];
    let error = check_raw_distance_semantic_contract(&dir_modules, traits)
        .expect_err("a nested cfg(test) module directory must not satisfy the lane contract");
    assert!(
        error.contains("exact-content dedup must match content by equality"),
        "error should name equality: {error}"
    );

    let positive = [
        (
            "ladybug.rs",
            "pub struct LadybugStore;\nmod inline {\n    mod good;\n}\n",
        ),
        ("ladybug/inline/good.rs", valid_lane_source()),
    ];
    check_raw_distance_semantic_contract(&positive, traits)
        .expect("lane markers in a real nested production module must satisfy the contract");
}

#[test]
fn cfg_test_inline_parent_subtree_is_excluded_by_recall_guard() {
    let traits = valid_traits_source();
    let cases = [
        (
            "test-inline-parent-fake",
            "pub struct LadybugStore;\n#[cfg(test)]\nmod cfg_tests {\n    mod fake;\n}\n",
            "ladybug/cfg_tests/fake.rs",
        ),
        (
            "test-inline-parent-nested-fake",
            "pub struct LadybugStore;\n#[cfg(test)]\nmod cfg_tests {\n    mod fake;\n}\n",
            "ladybug/cfg_tests/fake/deeper.rs",
        ),
        (
            "test-inline-parent-deep-inline",
            "pub struct LadybugStore;\n#[cfg(test)]\nmod outer {\n    mod inner {\n        mod fake;\n    }\n}\n",
            "ladybug/outer/inner/fake.rs",
        ),
    ];
    for (label, root_source, child_rel) in cases {
        let modules = [
            ("ladybug.rs", root_source),
            (child_rel, valid_lane_source()),
        ];
        let error = check_raw_distance_semantic_contract(&modules, traits).expect_err(
            "lane evidence inside a test-only inline module child must not satisfy the contract",
        );
        assert!(
            error.contains("exact-content dedup must match content by equality"),
            "{label}: error should name equality: {error}"
        );
    }
}

#[test]
fn attributed_cfg_test_let_statements_do_not_supply_recall_guard_evidence() {
    let production_without_exact =
        valid_lane_source().replace("AND m.content = '{}'", "AND m.content = 'other'");
    let attributed_only = format!(
        "{production_without_exact}\nfn holder() {{\n    #[cfg(test)]\n    let _ = \"AND m.content = '{{}}'\";\n}}\n"
    );
    let error = check_raw_distance_semantic_contract(
        &[("ladybug.rs", attributed_only.as_str())],
        valid_traits_source(),
    )
    .expect_err("an attributed cfg(test) let statement must not supply lane evidence");
    assert!(
        error.contains("exact-content dedup must match content by equality"),
        "error should name equality: {error}"
    );

    let production_statement = format!(
        "{production_without_exact}\nfn holder() {{\n    #[cfg(not(test))]\n    let _ = \"AND m.content = '{{}}'\";\n}}\n"
    );
    check_raw_distance_semantic_contract(
        &[("ladybug.rs", production_statement.as_str())],
        valid_traits_source(),
    )
    .expect("a non-test attributed statement must stay production evidence");
}

#[test]
fn attributed_cfg_test_expression_statements_do_not_supply_recall_guard_evidence() {
    let production_without_exact =
        valid_lane_source().replace("AND m.content = '{}'", "AND m.content = 'other'");
    for (label, statement) in [
        ("assignment", "x = \"AND m.content = '{}'\";"),
        ("literal", "\"AND m.content = '{}'\";"),
        ("punctuation", "&\"AND m.content = '{}'\";"),
    ] {
        let attributed_only = format!(
            "{production_without_exact}\nfn holder() {{\n    #[cfg(test)]\n    {statement}\n}}\n"
        );
        let error = check_raw_distance_semantic_contract(
            &[("ladybug.rs", attributed_only.as_str())],
            valid_traits_source(),
        )
        .expect_err(&format!(
            "{label}: attributed cfg(test) statement must not supply lane evidence"
        ));
        assert!(
            error.contains("exact-content dedup must match content by equality"),
            "{label}: error should name equality: {error}"
        );
    }

    let balanced_fixture = "#[cfg(test)]\nif flag == \"{\" {\n} else if other == \"{}\" {\n    let _ = \"AND m.content = '{}'\";\n} else {\n}\n";
    let balanced = format!("{production_without_exact}\n{balanced_fixture}");
    let error = check_raw_distance_semantic_contract(
        &[("ladybug.rs", balanced.as_str())],
        valid_traits_source(),
    )
    .expect_err("balanced-brace string condition body must not supply lane evidence");
    assert!(
        error.contains("exact-content dedup must match content by equality"),
        "balanced-brace string condition: error should name equality: {error}"
    );

    for (label, statement) in [
        ("assignment", "x = \"AND m.content = '{}'\";"),
        ("literal", "\"AND m.content = '{}'\";"),
        ("punctuation", "&\"AND m.content = '{}'\";"),
    ] {
        let production_statement = format!(
            "{production_without_exact}\nfn holder() {{\n    #[cfg(not(test))]\n    {statement}\n}}\n"
        );
        check_raw_distance_semantic_contract(
            &[("ladybug.rs", production_statement.as_str())],
            valid_traits_source(),
        )
        .unwrap_or_else(|error| {
            panic!(
                "{label}: non-test attributed expression statement must stay production: {error}"
            )
        });
    }
}

#[test]
fn attributed_cfg_test_generics_and_block_expressions_do_not_supply_recall_guard_evidence() {
    let production_without_exact =
        valid_lane_source().replace("AND m.content = '{}'", "AND m.content = 'other'");
    let trait_fixture = "pub trait VectorStore {\n    fn nearest_by_raw_distance();\n    fn find_active_exact_content();\n}\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\nstruct Holder {\n    #[cfg(test)]\n    field: HashMap<String, Vec<HashMap<u8, RawDistanceQuery>>>,\n}\n";
    let error =
        check_raw_distance_semantic_contract(&[("ladybug.rs", valid_lane_source())], trait_fixture)
            .expect_err(
                "a generic field comma must not leave RawDistanceQuery in trait production",
            );
    assert!(
        error.contains("RawDistanceQuery"),
        "error must say RawDistanceQuery is missing: {error}"
    );
    let trait_tokens = lex_rust(trait_fixture).expect("trait generic field fixture lexes");
    let (trait_code, _) = strip_cfg_test_modules(&trait_tokens).expect("trait fixture strips");
    let trait_text = trait_code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !trait_text.contains("RawDistanceQuery"),
        "generic field remainder leaked into trait production: {trait_text}"
    );

    for (label, fixture) in [
        (
            "turbofish assignment",
            format!(
                "{production_without_exact}\nfn holder() {{\n    #[cfg(test)]\n    x = foo::<Vec<HashMap<u8, u16>>, {{ let _ = \"AND m.content = '{{}}'\"; 0 }}>();\n}}\n"
            ),
        ),
        (
            "block method chain",
            format!(
                "{production_without_exact}\nfn holder() {{\n    #[cfg(test)]\n    {{}}.method({{ let _ = \"AND m.content = '{{}}'\"; 0 }});\n}}\n"
            ),
        ),
        (
            "block operator chain",
            format!(
                "{production_without_exact}\nfn holder() {{\n    #[cfg(test)]\n    {{ 0 }} + {{ let _ = \"AND m.content = '{{}}'\"; 0 }};\n}}\n"
            ),
        ),
        (
            "control operator chain",
            format!(
                "{production_without_exact}\nfn holder() {{\n    #[cfg(test)]\n    if flag {{ 0 }} else {{ 1 }} as usize + {{ let _ = \"AND m.content = '{{}}'\"; 0 }};\n}}\n"
            ),
        ),
    ] {
        let error = check_raw_distance_semantic_contract(
            &[("ladybug.rs", fixture.as_str())],
            valid_traits_source(),
        )
        .expect_err(&format!(
            "{label}: attributed cfg(test) expression must not supply lane evidence"
        ));
        assert!(
            error.contains("exact-content dedup must match content by equality"),
            "{label}: error should name equality: {error}"
        );
    }

    for (label, source) in [
        (
            "block postfix chain",
            "pub fn keep() {}\n#[cfg(test)]\n{}.method(\"AND m.content = '{}'\").next();\n",
        ),
        (
            "block cast chain",
            "pub fn keep() {}\n#[cfg(test)]\n{ 0 } as usize + \"AND m.content = '{}'\";\n",
        ),
        (
            "control operator chain",
            "pub fn keep() {}\n#[cfg(test)]\nif flag { 0 } else { 1 } as usize + \"AND m.content = '{}'\";\n",
        ),
    ] {
        let tokens = lex_rust(source).unwrap_or_else(|error| panic!("{label}: must lex: {error}"));
        let (code, _) = strip_cfg_test_modules(&tokens)
            .unwrap_or_else(|error| panic!("{label}: expression must strip: {error}"));
        let text = code
            .iter()
            .map(|tok| tok.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !text.contains("AND m.content = '{}'"),
            "{label}: postfix/operator chain must be stripped: {text}"
        );
    }

    for (label, source) in [
        (
            "block-led missing terminator",
            "pub fn keep() {}\n#[cfg(test)]\n{}.method(\"AND m.content = '{}'\") let x = 1;\n",
        ),
        (
            "control missing terminator",
            "pub fn keep() {}\n#[cfg(test)]\nif flag { } + 1 let x = 1;\n",
        ),
        (
            "block-led EOF",
            "pub fn keep() {}\n#[cfg(test)]\n{}.method(\"AND m.content = '{}'\")\n",
        ),
    ] {
        let error = production_tokens_from_modules(&[("ladybug.rs", source)])
            .expect_err(&format!("{label}: missing terminator must fail closed"));
        assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "{label}: error must name cfg(test): {error}"
        );
    }

    let preserve = "struct Holder {\n    #[cfg(test)]\n    field: HashMap<String, RawDistanceQuery>,\n    production: HashMap<String, usize>,\n}\n";
    let tokens = lex_rust(preserve).expect("preserve fixture lexes");
    let (code, _) = strip_cfg_test_modules(&tokens).expect("preserve fixture strips");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("RawDistanceQuery"),
        "generic test field remainder leaked into production: {text}"
    );
    assert!(
        text.contains("production") && text.contains("usize"),
        "production generic field after test field must remain: {text}"
    );

    let non_test = "struct Holder {\n    #[cfg(not(test))]\n    field: HashMap<String, RawDistanceQuery>,\n}\n";
    let tokens = lex_rust(non_test).expect("non-test fixture lexes");
    let (code, _) = strip_cfg_test_modules(&tokens).expect("non-test fixture strips");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        text.contains("HashMap") && text.contains("RawDistanceQuery"),
        "non-test generic field must remain production: {text}"
    );
}

#[test]
fn attributed_cfg_test_generic_cast_statements_fail_closed_without_leaking_recall_guard_evidence() {
    let production_without_exact =
        valid_lane_source().replace("AND m.content = '{}'", "AND m.content = 'other'");
    for (label, expression) in [
        (
            "parenthesized cast",
            "(ptr) as *const HashMap<String, RawDistanceQuery>;",
        ),
        (
            "reference cast",
            "&ptr as *const HashMap<String, RawDistanceQuery>;",
        ),
        (
            "literal cast",
            "\"literal\" as *const HashMap<String, RawDistanceQuery>;",
        ),
        (
            "call cast",
            "foo() as *const HashMap<String, RawDistanceQuery>;",
        ),
        (
            "method cast",
            "ptr.method() as *const HashMap<String, RawDistanceQuery>;",
        ),
        (
            "closure generic return",
            "|x| -> HashMap<String, RawDistanceQuery> { x };",
        ),
    ] {
        let fixture = format!(
            "{production_without_exact}\nfn holder(ptr: usize) {{\n    #[cfg(test)]\n    {expression}\n}}\n"
        );
        match production_tokens_from_modules(&[("ladybug.rs", fixture.as_str())]) {
            Err(error) => assert!(
                error.to_ascii_lowercase().contains("cfg(test)"),
                "{label}: fail-closed error must name cfg(test): {error}"
            ),
            Ok(production) => {
                let text = production
                    .iter()
                    .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(
                    !text.contains("RawDistanceQuery"),
                    "{label}: generic cast/expression body leaked into production: {text}"
                );
                let error = check_raw_distance_semantic_contract(
                    &[("ladybug.rs", fixture.as_str())],
                    valid_traits_source(),
                )
                .expect_err("generic cast type must not supply recall evidence");
                assert!(
                    error.contains("RawDistanceQuery") || error.contains("cfg(test)"),
                    "{label}: error must name the missing trait or cfg(test): {error}"
                );
            }
        }
    }

    let non_test = format!(
        "{production_without_exact}\nfn holder(ptr: usize) {{\n    #[cfg(not(test))]\n    (ptr) as *const HashMap<String, usize>;\n}}\n"
    );
    let production = production_tokens_from_modules(&[("ladybug.rs", non_test.as_str())])
        .expect("non-test cast must remain readable production");
    let text = production
        .iter()
        .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        text.contains("HashMap") && text.contains("usize") && text.contains("as"),
        "non-test cast expression must remain production: {text}"
    );
    let non_test_contract = format!(
        "{}\nfn holder(ptr: usize) {{\n    #[cfg(not(test))]\n    (ptr) as *const HashMap<String, usize>;\n}}\n",
        valid_lane_source()
    );
    check_raw_distance_semantic_contract(
        &[("ladybug.rs", non_test_contract.as_str())],
        valid_traits_source(),
    )
    .expect("non-test cast expression must not fail the recall contract");
}

#[test]
fn attributed_cfg_test_macro_tail_expressions_do_not_supply_recall_guard_evidence() {
    let production_without_exact =
        valid_lane_source().replace("AND m.content = '{}'", "AND m.content = 'other'");
    for (label, expression) in [
        (
            "brace method chain",
            "mac! {}.method({ let _ = \"AND m.content = '{}'\"; 0 });",
        ),
        (
            "brace operator chain",
            "mac! {} + { let _ = \"AND m.content = '{}'\"; 0 };",
        ),
        (
            "paren method chain",
            "mac!(1).method({ let _ = \"AND m.content = '{}'\"; 0 });",
        ),
        (
            "paren operator chain",
            "mac!(1) + { let _ = \"AND m.content = '{}'\"; 0 };",
        ),
        (
            "bracket method chain",
            "mac![1].method({ let _ = \"AND m.content = '{}'\"; 0 });",
        ),
        (
            "bracket operator chain",
            "mac![1] + { let _ = \"AND m.content = '{}'\"; 0 };",
        ),
    ] {
        let fixture = format!(
            "{production_without_exact}\nfn holder() {{\n    #[cfg(test)]\n    {expression}\n}}\n"
        );
        match production_tokens_from_modules(&[("ladybug.rs", fixture.as_str())]) {
            Err(error) => assert!(
                error.to_ascii_lowercase().contains("cfg(test)"),
                "{label}: fail-closed error must name cfg(test): {error}"
            ),
            Ok(production) => {
                let text = production
                    .iter()
                    .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(
                    !text.contains("AND m.content = '{}'"),
                    "{label}: macro tail leaked into production: {text}"
                );
                let error = check_raw_distance_semantic_contract(
                    &[("ladybug.rs", fixture.as_str())],
                    valid_traits_source(),
                )
                .expect_err("macro tail must not supply lane evidence");
                assert!(
                    error.contains("exact-content dedup must match content by equality"),
                    "{label}: error should name equality: {error}"
                );
            }
        }
    }

    for (label, source) in [
        (
            "brace method missing terminator",
            "pub fn keep() {}\n#[cfg(test)]\nmac! {}.method(\"AND m.content = '{}'\") let x = 1;\n",
        ),
        (
            "brace operator missing terminator",
            "pub fn keep() {}\n#[cfg(test)]\nmac! {} + \"AND m.content = '{}'\" let x = 1;\n",
        ),
    ] {
        let tokens = lex_rust(source).unwrap_or_else(|error| panic!("{label}: must lex: {error}"));
        match strip_cfg_test_modules(&tokens) {
            Err(error) => assert!(
                error.to_ascii_lowercase().contains("cfg(test)"),
                "{label}: fail-closed error must name cfg(test): {error}"
            ),
            Ok((code, _)) => {
                let text = code
                    .iter()
                    .map(|tok| tok.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(
                    !text.contains("AND m.content = '{}'"),
                    "{label}: macro tail leaked into production: {text}"
                );
            }
        }
    }

    let positive = format!(
        "{}\n#[cfg(test)]\ntokio::task_local! {{ static MAC_TAIL_A: i32; }}\n#[cfg(test)]\nparen_mac!(MAC_TAIL_B);\n#[cfg(test)]\nbracket_mac![MAC_TAIL_C];\n",
        valid_lane_source()
    );
    let production = production_tokens_from_modules(&[("ladybug.rs", positive.as_str())])
        .expect("valid macro positives must strip");
    let text = production
        .iter()
        .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("MAC_TAIL")
            && !text.contains("paren_mac")
            && !text.contains("bracket_mac")
            && !text.contains("task_local"),
        "valid macro invocations must be stripped: {text}"
    );
    check_raw_distance_semantic_contract(
        &[("ladybug.rs", positive.as_str())],
        valid_traits_source(),
    )
    .expect("production lane must remain after stripping valid macros");
}

#[test]
fn attributed_cfg_test_block_tails_stop_before_statement_starting_tokens() {
    let traits = valid_traits_source();
    let mut missed = Vec::new();
    for (label, statement) in [
        ("paren open", "if true {} (\"AND m.content LIKE '{}'\");"),
        ("bracket open", "if true {} [\"AND m.content LIKE '{}'\"];"),
        ("ref open", "if true {} &\"AND m.content LIKE '{}'\";"),
        (
            "double-ref open",
            "if true {} &&\"AND m.content LIKE '{}'\";",
        ),
        ("deref open", "if true {} *\"AND m.content LIKE '{}'\";"),
        ("neg open", "if true {} -\"AND m.content LIKE '{}'\";"),
        ("closure open", "if true {} || \"AND m.content LIKE '{}'\";"),
        (
            "closure-arg open",
            "if true {} |_| \"AND m.content LIKE '{}'\";",
        ),
        ("block open", "{} (\"AND m.content LIKE '{}'\");"),
        (
            "brace macro open",
            "decoy! {} (\"AND m.content LIKE '{}'\");",
        ),
    ] {
        let fixture = format!(
            "{}\nfn extra() {{\n    #[cfg(test)] {statement}\n}}\n",
            valid_lane_source()
        );
        match check_raw_distance_semantic_contract(&[("ladybug.rs", fixture.as_str())], traits) {
            Err(error) if error.contains("must never degrade to LIKE") => {}
            Err(error) => missed.push(format!("{label}: wrong error: {error}")),
            Ok(()) => missed.push(format!("{label}: accepted")),
        }
    }
    assert!(
        missed.is_empty(),
        "statement-starting tails must leave LIKE in production: {missed:?}"
    );
    for (label, statement) in [
        (
            "paren macro control",
            "decoy!()(\"AND m.content LIKE '{}'\");",
        ),
        (
            "method chain control",
            "{}.method(\"AND m.content LIKE '{}'\");",
        ),
    ] {
        let fixture = format!(
            "{}\nfn extra() {{\n    #[cfg(test)] {statement}\n}}\n",
            valid_lane_source()
        );
        check_raw_distance_semantic_contract(&[("ladybug.rs", fixture.as_str())], traits)
            .unwrap_or_else(|error| panic!("{label}: control must strip cleanly: {error}"));
    }
}

#[test]
fn attributed_cfg_test_preceding_attributes_do_not_leak_recall_guard_evidence() {
    let production_without_exact =
        valid_lane_source().replace("AND m.content = '{}'", "AND m.content = 'other'");
    for (label, attributes) in [
        (
            "doc before cfg(test)",
            "#[doc = \"AND m.content = '{}'\"]\n#[cfg(test)]\nconst FAKE: &str = \"test-only\";\n",
        ),
        (
            "allow and doc before cfg(test)",
            "#[allow(dead_code)]\n#[doc = \"AND m.content = '{}'\"]\n#[cfg(test)]\nconst FAKE: &str = \"test-only\";\n",
        ),
    ] {
        let fixture = format!("{production_without_exact}\n{attributes}");
        match production_tokens_from_modules(&[("ladybug.rs", fixture.as_str())]) {
            Err(error) => assert!(
                error.to_ascii_lowercase().contains("cfg(test)"),
                "{label}: fail-closed error must name cfg(test): {error}"
            ),
            Ok(production) => {
                let text = production
                    .iter()
                    .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(
                    !text.contains("AND m.content = '{}'")
                        && !text.contains("dead_code")
                        && !text.contains("FAKE")
                        && !text.contains("allow"),
                    "{label}: preceding attributes leaked from cfg(test) item: {text}"
                );
                let error = check_raw_distance_semantic_contract(
                    &[("ladybug.rs", fixture.as_str())],
                    valid_traits_source(),
                )
                .expect_err("preceding attributes must not satisfy lane evidence");
                assert!(
                    error.contains("exact-content dedup must match content by equality"),
                    "{label}: error should name equality: {error}"
                );
            }
        }
    }

    for (label, mixed) in [
        (
            "mixed non-test cfg before cfg(test)",
            "#[cfg(not(test))]\n#[cfg(test)]\nconst FAKE: &str = \"AND m.content = '{}'\";\n",
        ),
        (
            "cfg_attr test mixed chain",
            "#[cfg_attr(test, doc = \"AND m.content = '{}'\")]\nconst FAKE: &str = \"test-only\";\n",
        ),
    ] {
        let fixture = format!("{production_without_exact}\n{mixed}");
        match production_tokens_from_modules(&[("ladybug.rs", fixture.as_str())]) {
            Err(error) => assert!(
                error.to_ascii_lowercase().contains("cfg"),
                "{label}: fail-closed error must name cfg: {error}"
            ),
            Ok(production) => {
                let text = production
                    .iter()
                    .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(
                    !text.contains("AND m.content = '{}'")
                        && !text.contains("cfg_attr")
                        && !text.contains("not ( test )"),
                    "{label}: mixed cfg chain leaked into production: {text}"
                );
            }
        }
    }

    let positive = format!(
        "{}\n#[doc = \"kept production doc\"]\n#[allow(dead_code)]\nconst KEPT: &str = \"ORDER BY dist ASC, m.id ASC\";\n",
        valid_lane_source()
    );
    let production = production_tokens_from_modules(&[("ladybug.rs", positive.as_str())])
        .expect("positive attribute fixture strips");
    let text = production
        .iter()
        .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("kept production doc")
            && !text.contains("allow")
            && !text.contains("dead_code"),
        "non-test attributes must be stripped from production evidence: {text}"
    );
    assert!(
        text.contains("KEPT"),
        "attributed production item must remain in evidence: {text}"
    );
    check_raw_distance_semantic_contract(
        &[("ladybug.rs", positive.as_str())],
        valid_traits_source(),
    )
    .expect("production lane with non-test attributes must remain evidence");

    let mixed_positive = format!(
        "{}\n#[cfg(not(test))]\n#[allow(dead_code)]\n#[doc = \"kept mixed doc\"]\nconst KEPT_MIXED: &str = \"ORDER BY dist ASC, m.id ASC\";\n",
        valid_lane_source()
    );
    let production = production_tokens_from_modules(&[("ladybug.rs", mixed_positive.as_str())])
        .expect("mixed positive fixture strips");
    let text = production
        .iter()
        .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("kept mixed doc")
            && !text.contains("allow")
            && !text.contains("dead_code")
            && !text.contains("cfg"),
        "non-test mixed attribute chain must be stripped from production evidence: {text}"
    );
    assert!(
        text.contains("KEPT_MIXED"),
        "attributed production item must remain in evidence: {text}"
    );
    check_raw_distance_semantic_contract(
        &[("ladybug.rs", mixed_positive.as_str())],
        valid_traits_source(),
    )
    .expect("production lane with non-test cfg chain must remain evidence");
}

#[test]
fn benign_non_test_cfg_attr_strips_attribute_and_retains_recall_guard_evidence() {
    let without_exact =
        valid_lane_source().replace("const EXACT: &str = \"AND m.content = '{}'\";\n", "");
    assert_ne!(without_exact, valid_lane_source());
    for (label, attr) in [
        ("single allow", "#[cfg_attr(not(test), allow(dead_code))]\n"),
        (
            "multiple benign emitted attributes",
            "#[cfg_attr(not(test), allow(dead_code), must_use)]\n",
        ),
        (
            "all not(test) unix predicate",
            "#[cfg_attr(all(not(test), unix), allow(dead_code))]\n",
        ),
    ] {
        let source =
            format!("{without_exact}{attr}const EXACT: &str = \"AND m.content = '{{}}'\";\n");
        let production = production_tokens_from_modules(&[("ladybug.rs", source.as_str())])
            .unwrap_or_else(|error| {
                panic!("{label}: benign non-test cfg_attr must strip: {error}")
            });
        let text = production
            .iter()
            .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !text.contains("cfg_attr")
                && !text.contains("allow")
                && !text.contains("dead_code")
                && !text.contains("must_use")
                && !text.contains("not ( test )")
                && !text.contains("unix"),
            "{label}: benign cfg_attr attribute tokens leaked into production evidence: {text}"
        );
        assert!(
            text.contains("AND m.content = '{}'") && text.contains("EXACT"),
            "{label}: production item after benign cfg_attr must remain evidence: {text}"
        );
        check_raw_distance_semantic_contract(
            &[("ladybug.rs", source.as_str())],
            valid_traits_source(),
        )
        .unwrap_or_else(|error| {
            panic!("{label}: production lane with benign cfg_attr must pass: {error}")
        });
    }

    let inner_source = format!(
        "#![cfg_attr(not(test), allow(dead_code))]\n{}",
        valid_lane_source()
    );
    let production = production_tokens_from_modules(&[("ladybug.rs", inner_source.as_str())])
        .expect("inner benign non-test cfg_attr must strip cleanly");
    let text = production
        .iter()
        .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("cfg_attr")
            && !text.contains("allow")
            && !text.contains("dead_code")
            && !text.contains("# ! ["),
        "inner benign cfg_attr tokens leaked into production evidence: {text}"
    );
    check_raw_distance_semantic_contract(
        &[("ladybug.rs", inner_source.as_str())],
        valid_traits_source(),
    )
    .expect("production lane after inner benign cfg_attr must pass");

    let without_dist = valid_lane_source().replace(
        "const DIST: &str = \"array_distance(m.embedding, {})\";\n",
        "",
    );
    assert_ne!(without_dist, valid_lane_source());
    let doc_needle_source = format!(
        "{}\n#[cfg_attr(not(test), doc = \"array_distance(m.embedding, {{}})\")]\nconst DOC: &str = \"\";\n",
        without_dist
    );
    let production = production_tokens_from_modules(&[("ladybug.rs", doc_needle_source.as_str())])
        .expect("benign cfg_attr doc needle must strip cleanly");
    let text = production
        .iter()
        .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("array_distance(m.embedding, ")
            && !text.contains("cfg_attr")
            && text.contains("DOC"),
        "benign cfg_attr doc needle must not leak evidence but item must remain: {text}"
    );
    let error = check_raw_distance_semantic_contract(
        &[("ladybug.rs", doc_needle_source.as_str())],
        valid_traits_source(),
    )
    .expect_err("benign cfg_attr doc needle must not satisfy lane evidence");
    assert!(
        error.contains("array_distance"),
        "error should name array_distance: {error}"
    );
}

#[test]
fn dangerous_or_malformed_cfg_attr_containing_test_fails_closed_in_recall_guard() {
    for (label, attr) in [
        ("test predicate", "#[cfg_attr(test, allow(dead_code))]\n"),
        (
            "all test predicate",
            "#[cfg_attr(all(test, unix), allow(dead_code))]\n",
        ),
        ("emitted cfg", "#[cfg_attr(not(test), cfg(any()))]\n"),
        (
            "second emitted cfg",
            "#[cfg_attr(not(test), allow(dead_code), cfg(test))]\n",
        ),
        (
            "qualified emitted cfg",
            "#[cfg_attr(not(test), core::prelude::v1::cfg(any()))]\n",
        ),
        (
            "nested cfg_attr",
            "#[cfg_attr(not(test), cfg_attr(all(), allow(dead_code)))]\n",
        ),
        (
            "emitted path",
            "#[cfg_attr(not(test), path = \"other.rs\")]\n",
        ),
        (
            "all predicate emitted cfg",
            "#[cfg_attr(all(), cfg(test))]\n",
        ),
        ("missing comma", "#[cfg_attr(not(test))]\n"),
        ("non-ident emitted", "#[cfg_attr(not(test), 123)]\n"),
        ("raw cfg segment", "#[cfg_attr(not(test), r#cfg(any()))]\n"),
        (
            "inner test predicate",
            "#![cfg_attr(test, allow(dead_code))]\n",
        ),
    ] {
        let source = format!("{}{attr}const KEEP: &str = \"\";\n", valid_lane_source());
        match production_tokens_from_modules(&[("ladybug.rs", source.as_str())]) {
            Err(error) => {
                let lowered = error.to_ascii_lowercase();
                assert!(
                    lowered.contains("cfg_attr") || lowered.contains("cfg"),
                    "{label}: fail-closed error must name cfg/cfg_attr: {error}"
                );
            }
            Ok(production) => {
                let text = production
                    .iter()
                    .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
                    .collect::<Vec<_>>()
                    .join(" ");
                panic!("{label}: dangerous cfg_attr must fail closed, got: {text}");
            }
        }
    }
}

#[test]
fn non_test_attribute_evidence_does_not_supply_recall_guard_evidence() {
    let production_without_exact =
        valid_lane_source().replace("AND m.content = '{}'", "AND m.content = 'other'");
    let doc_equality = format!(
        "{}\n{}\n",
        production_without_exact, "#[doc = \"AND m.content = '{}'\"]\nconst DOC: &str = \"\";"
    );
    let tokens = lex_rust(&doc_equality).expect("doc equality fixture lexes");
    let (code, _) = strip_cfg_test_modules(&tokens).expect("doc equality fixture strips");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("AND m.content = '{}'") && text.contains("DOC"),
        "non-test doc attribute must not leak equality marker but item must remain: {text}"
    );
    let error = check_raw_distance_semantic_contract(
        &[("ladybug.rs", doc_equality.as_str())],
        valid_traits_source(),
    )
    .expect_err("attribute-only equality marker must not satisfy lane evidence");
    assert!(
        error.contains("exact-content dedup must match content by equality"),
        "error should name equality: {error}"
    );

    let doc_like = format!(
        "{}\n{}\n",
        valid_lane_source(),
        "#[doc = \"AND m.content LIKE '{}'\"]\nconst DOC: &str = \"\";"
    );
    let tokens = lex_rust(&doc_like).expect("doc like fixture lexes");
    let (code, _) = strip_cfg_test_modules(&tokens).expect("doc like fixture strips");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("m.content LIKE") && text.contains("DOC"),
        "non-test doc attribute LIKE marker must not leak: {text}"
    );
    check_raw_distance_semantic_contract(
        &[("ladybug.rs", doc_like.as_str())],
        valid_traits_source(),
    )
    .expect("attribute-only LIKE marker must not degrade the recall guard");

    let without_order =
        valid_lane_source().replace("const ORDER: &str = \"ORDER BY dist ASC, m.id ASC\";\n", "");
    assert_ne!(without_order, valid_lane_source());
    let doc_order = format!(
        "{}\n{}\n",
        without_order, "#[doc = \"ORDER BY dist ASC, m.id ASC\"]\nconst DOC: &str = \"\";"
    );
    let error = check_raw_distance_semantic_contract(
        &[("ladybug.rs", doc_order.as_str())],
        valid_traits_source(),
    )
    .expect_err("attribute-only ordering marker must not satisfy lane evidence");
    assert!(
        error.contains("ordered by raw distance"),
        "error should name ordering: {error}"
    );

    let without_dist = valid_lane_source().replace(
        "const DIST: &str = \"array_distance(m.embedding, {})\";\n",
        "",
    );
    assert_ne!(without_dist, valid_lane_source());
    let doc_dist = format!(
        "{}\n{}\n",
        without_dist, "#[doc = \"array_distance(m.embedding, {})\"]\nconst DOC: &str = \"\";"
    );
    let error = check_raw_distance_semantic_contract(
        &[("ladybug.rs", doc_dist.as_str())],
        valid_traits_source(),
    )
    .expect_err("attribute-only array_distance marker must not satisfy lane evidence");
    assert!(
        error.contains("array_distance"),
        "error should name array_distance: {error}"
    );

    let without_decimal = valid_lane_source().replace("const DECIMAL: &str = \"0.0\";\n", "");
    assert_ne!(without_decimal, valid_lane_source());
    let doc_decimal = format!(
        "{}\n{}\n",
        without_decimal, "#[doc = \"0.0\"]\nconst DOC: &str = \"\";"
    );
    let error = check_raw_distance_semantic_contract(
        &[("ladybug.rs", doc_decimal.as_str())],
        valid_traits_source(),
    )
    .expect_err("attribute-only decimal marker must not satisfy lane evidence");
    assert!(
        error.contains("R16"),
        "error should name R16 decimalization: {error}"
    );

    let trait_attr = "pub trait VectorStore {\n    fn nearest_by_raw_distance();\n    fn find_active_exact_content();\n}\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\n#[allow(RawDistanceQuery)]\nconst DOC: &str = \"\";\n";
    let trait_tokens = lex_rust(trait_attr).expect("trait attr fixture lexes");
    let (trait_code, _) = strip_cfg_test_modules(&trait_tokens).expect("trait attr fixture strips");
    let trait_text = trait_code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !trait_text.contains("RawDistanceQuery") && trait_text.contains("DOC"),
        "non-test attribute trait name must not leak but item must remain: {trait_text}"
    );
    let error =
        check_raw_distance_semantic_contract(&[("ladybug.rs", valid_lane_source())], trait_attr)
            .expect_err("attribute-only trait name must not satisfy trait declarations");
    assert!(
        error.contains("RawDistanceQuery"),
        "error should name RawDistanceQuery: {error}"
    );

    let positive = format!(
        "{}\n{}\n",
        without_order,
        "#[doc = \"kept production attr\"]\n#[allow(dead_code)]\nconst KEPT: &str = \"ORDER BY dist ASC, m.id ASC\";"
    );
    let tokens = lex_rust(&positive).expect("positive attribute fixture lexes");
    let (code, _) = strip_cfg_test_modules(&tokens).expect("positive attribute fixture strips");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("kept production attr")
            && !text.contains("allow")
            && !text.contains("dead_code"),
        "non-test attributes must be stripped from production evidence: {text}"
    );
    assert!(
        text.contains("KEPT") && text.contains("ORDER BY dist ASC, m.id ASC"),
        "attributed production item body must remain evidence: {text}"
    );
    check_raw_distance_semantic_contract(
        &[("ladybug.rs", positive.as_str())],
        valid_traits_source(),
    )
    .expect("attributed production item body must satisfy the recall contract");
}

#[test]
fn inner_attribute_evidence_does_not_supply_recall_guard_evidence() {
    let production_without_exact =
        valid_lane_source().replace("AND m.content = '{}'", "AND m.content = 'other'");
    let inner_equality =
        format!("#![doc = \"AND m.content = '{{}}'\"]\n{production_without_exact}\n");
    let tokens = lex_rust(&inner_equality).expect("inner equality fixture lexes");
    match strip_cfg_test_modules(&tokens) {
        Err(error) => assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "inner attribute fail-closed error must name cfg(test): {error}"
        ),
        Ok((code, _)) => {
            let text = code
                .iter()
                .map(|tok| tok.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                !text.contains("AND m.content = '{}'") && text.contains("const"),
                "inner doc attribute equality marker leaked: {text}"
            );
            let error = check_raw_distance_semantic_contract(
                &[("ladybug.rs", inner_equality.as_str())],
                valid_traits_source(),
            )
            .expect_err("inner attribute equality marker must not satisfy lane evidence");
            assert!(
                error.contains("exact-content dedup must match content by equality"),
                "error should name equality: {error}"
            );
        }
    }

    let inner_like = format!(
        "#![allow(\"AND m.content LIKE '{{}}'\")]\n{}\n",
        valid_lane_source()
    );
    let tokens = lex_rust(&inner_like).expect("inner like fixture lexes");
    let (code, _) = strip_cfg_test_modules(&tokens).expect("inner like fixture strips");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("m.content LIKE"),
        "inner attribute LIKE marker leaked into production: {text}"
    );
    check_raw_distance_semantic_contract(
        &[("ladybug.rs", inner_like.as_str())],
        valid_traits_source(),
    )
    .expect("inner attribute LIKE marker must not degrade the recall guard");

    let without_needles = valid_lane_source()
        .replace("const ORDER: &str = \"ORDER BY dist ASC, m.id ASC\";\n", "")
        .replace(
            "const DIST: &str = \"array_distance(m.embedding, {})\";\n",
            "",
        )
        .replace("const DECIMAL: &str = \"0.0\";\n", "");
    assert_ne!(without_needles, valid_lane_source());
    let inner_needles = format!(
        "#![allow(\"ORDER BY dist ASC, m.id ASC\", \"array_distance(m.embedding, {{}})\", \"0.0\")]\n{without_needles}\n"
    );
    let tokens = lex_rust(&inner_needles).expect("inner needles fixture lexes");
    let (code, _) = strip_cfg_test_modules(&tokens).expect("inner needles fixture strips");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("ORDER BY") && !text.contains("array_distance") && !text.contains("\"0.0\""),
        "inner attribute mutates/needles leaked into production: {text}"
    );
    let error = check_raw_distance_semantic_contract(
        &[("ladybug.rs", inner_needles.as_str())],
        valid_traits_source(),
    )
    .expect_err("inner attribute ordering/distance/decimal markers must not satisfy lane evidence");
    assert!(
        error.contains("ordered by raw distance")
            || error.contains("array_distance")
            || error.contains("R16"),
        "error should name a missing lane marker: {error}"
    );

    let trait_attribute = "#![allow(RawDistanceQuery)]\npub trait VectorStore {\n    fn nearest_by_raw_distance();\n    fn find_active_exact_content();\n}\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\nstruct DOC;\n";
    let trait_tokens = lex_rust(trait_attribute).expect("inner trait fixture lexes");
    let (trait_code, _) =
        strip_cfg_test_modules(&trait_tokens).expect("inner trait fixture strips");
    let trait_text = trait_code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !trait_text.contains("RawDistanceQuery"),
        "inner attribute trait name leaked: {trait_text}"
    );
    let error = check_raw_distance_semantic_contract(
        &[("ladybug.rs", valid_lane_source())],
        trait_attribute,
    )
    .expect_err("inner attribute trait name must not satisfy trait declarations");
    assert!(
        error.contains("RawDistanceQuery"),
        "error should name RawDistanceQuery: {error}"
    );

    for (label, source) in [
        (
            "inner cfg(test) attribute",
            "#![cfg(test)]\nconst KEEP: &str = \"ORDER BY dist ASC, m.id ASC\";\n",
        ),
        (
            "inner cfg_attr test attribute",
            "#![cfg_attr(test, doc = \"FORBIDDEN_INNER\")]\nconst KEEP: &str = \"ORDER BY dist ASC, m.id ASC\";\n",
        ),
    ] {
        match strip_cfg_test_modules(&lex_rust(source).expect("inner cfg fixture lexes")) {
            Err(error) => assert!(
                error.to_ascii_lowercase().contains("cfg"),
                "{label}: error must name cfg: {error}"
            ),
            Ok((code, _)) => {
                let text = code
                    .iter()
                    .map(|tok| tok.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(
                    !text.contains("FORBIDDEN_INNER") && !text.contains("test"),
                    "{label}: inner test cfg attribute leaked into production: {text}"
                );
            }
        }
    }

    let positive = format!(
        "#![doc = \"kept inner attr\"]\n#![allow(dead_code)]\n{}\n",
        valid_lane_source()
    );
    let tokens = lex_rust(&positive).expect("inner positive fixture lexes");
    let (code, _) = strip_cfg_test_modules(&tokens).expect("inner positive fixture strips");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("kept inner attr") && !text.contains("allow") && !text.contains("dead_code"),
        "inner non-test attributes must be stripped from production evidence: {text}"
    );
    assert!(
        text.contains("AND m.content = '{}'") && text.contains("ORDER BY dist ASC, m.id ASC"),
        "production lane items after inner attributes must remain evidence: {text}"
    );
    check_raw_distance_semantic_contract(
        &[("ladybug.rs", positive.as_str())],
        valid_traits_source(),
    )
    .expect("production lane after inner attributes must satisfy the contract");
}

#[test]
fn spaced_attribute_syntax_does_not_supply_recall_guard_evidence() {
    let production_without_exact =
        valid_lane_source().replace("AND m.content = '{}'", "AND m.content = 'other'");
    for (label, prefix) in [
        ("spaced inner doc", "# ! [doc = \"{}\"]\n"),
        ("newline inner doc", "#\n! [doc = \"{}\"]\n"),
    ] {
        let fixture = format!(
            "{}{}",
            prefix.replace("{}", "AND m.content = '{}'"),
            production_without_exact
        );
        match production_tokens_from_modules(&[("ladybug.rs", fixture.as_str())]) {
            Err(error) => assert!(
                error.to_ascii_lowercase().contains("cfg"),
                "{label}: fail-closed error must name cfg: {error}"
            ),
            Ok(production) => {
                let text = production
                    .iter()
                    .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(
                    !text.contains("AND m.content = '{}'") && text.contains("const"),
                    "{label}: spaced inner doc attribute leaked into production: {text}"
                );
                let error = check_raw_distance_semantic_contract(
                    &[("ladybug.rs", fixture.as_str())],
                    valid_traits_source(),
                )
                .expect_err("spaced inner doc marker must not satisfy lane evidence");
                assert!(
                    error.contains("exact-content dedup must match content by equality"),
                    "{label}: error should name equality: {error}"
                );
            }
        }
    }

    for (label, source) in [
        (
            "spaced outer doc",
            format!(
                "# [doc = \"FORBIDDEN_SPACED_ATTR\"]\n{}\n",
                valid_lane_source()
            ),
        ),
        (
            "newline outer doc",
            format!(
                "#\n[doc = \"FORBIDDEN_SPACED_ATTR\"]\n{}\n",
                valid_lane_source()
            ),
        ),
    ] {
        let tokens = lex_rust(&source).expect("spaced outer fixture lexes");
        let (code, _) = strip_cfg_test_modules(&tokens).expect("spaced outer fixture strips");
        let text = code
            .iter()
            .map(|tok| tok.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !text.contains("FORBIDDEN_SPACED_ATTR") && text.contains("AND m.content = '{}'"),
            "{label}: spaced outer attribute leaked or lane dropped: {text}"
        );
        check_raw_distance_semantic_contract(
            &[("ladybug.rs", source.as_str())],
            valid_traits_source(),
        )
        .expect("spaced outer doc attribute must not break the recall contract");
    }

    for (label, source) in [
        (
            "spaced inner cfg(test)",
            "# ! [cfg(test)]\nconst KEEP: &str = \"ORDER BY dist ASC, m.id ASC\";\n",
        ),
        (
            "newline inner cfg(test)",
            "#\n! [cfg(test)]\nconst KEEP: &str = \"ORDER BY dist ASC, m.id ASC\";\n",
        ),
        (
            "spaced inner cfg_attr(test)",
            "# ! [cfg_attr(test, doc = \"FORBIDDEN_SPACED_CFG\")]\nconst KEEP: &str = \"ORDER BY dist ASC, m.id ASC\";\n",
        ),
        (
            "newline inner cfg_attr(test)",
            "#\n! [cfg_attr(test, doc = \"FORBIDDEN_SPACED_CFG\")]\nconst KEEP: &str = \"ORDER BY dist ASC, m.id ASC\";\n",
        ),
    ] {
        match strip_cfg_test_modules(&lex_rust(source).expect("spaced cfg fixture lexes")) {
            Err(error) => assert!(
                error.to_ascii_lowercase().contains("cfg"),
                "{label}: fail-closed error must name cfg: {error}"
            ),
            Ok((code, _)) => {
                let text = code
                    .iter()
                    .map(|tok| tok.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(
                    !text.contains("FORBIDDEN_SPACED_CFG") && !text.contains("test"),
                    "{label}: spaced inner test cfg attribute leaked: {text}"
                );
            }
        }
    }

    let positive = format!(
        "# ! [doc = \"kept spaced inner\"]\n# [allow(dead_code)]\n{}\n",
        valid_lane_source()
    );
    let tokens = lex_rust(&positive).expect("spaced positive fixture lexes");
    let (code, _) = strip_cfg_test_modules(&tokens).expect("spaced positive fixture strips");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("kept spaced inner")
            && !text.contains("allow")
            && !text.contains("dead_code"),
        "spaced non-test attributes must be stripped from production evidence: {text}"
    );
    assert!(
        text.contains("AND m.content = '{}'") && text.contains("ORDER BY dist ASC, m.id ASC"),
        "production lane after spaced attributes must remain evidence: {text}"
    );
    check_raw_distance_semantic_contract(
        &[("ladybug.rs", positive.as_str())],
        valid_traits_source(),
    )
    .expect("production lane after spaced attributes must satisfy the contract");
}

#[test]
fn raw_module_identifiers_are_normalized_for_recall_cfg_test_exclusion() {
    let root_source =
        "pub struct LadybugStore;\nmod r#type {\n    #[cfg(test)]\n    mod fake;\n}\n";
    for (label, child_rel) in [
        ("file", "ladybug/type/fake.rs"),
        ("directory", "ladybug/type/fake/deeper.rs"),
    ] {
        let modules = [
            ("ladybug.rs", root_source),
            (child_rel, valid_lane_source()),
        ];
        let error = check_raw_distance_semantic_contract(&modules, valid_traits_source())
            .expect_err("cfg(test) child under raw-ident module must be excluded");
        assert!(
            error.contains("exact-content dedup must match content by equality"),
            "{label}: excluded child must leave equality missing: {error}"
        );
    }
    let nested_root = "pub struct LadybugStore;\nmod r#type {\n    mod inner {\n        #[cfg(test)]\n        mod fake;\n    }\n}\n";
    let nested_modules = [
        ("ladybug.rs", nested_root),
        ("ladybug/type/inner/fake.rs", valid_lane_source()),
    ];
    let error = check_raw_distance_semantic_contract(&nested_modules, valid_traits_source())
        .expect_err("nested cfg(test) child under raw-ident inline modules must be excluded");
    assert!(
        error.contains("exact-content dedup must match content by equality"),
        "nested: excluded child must leave equality missing: {error}"
    );
    let production_root = "pub struct LadybugStore;\nmod r#type {\n    pub mod real;\n}\n";
    let production_modules = [
        ("ladybug.rs", production_root),
        ("ladybug/type/real.rs", valid_lane_source()),
    ];
    check_raw_distance_semantic_contract(&production_modules, valid_traits_source())
        .expect("production child under raw-ident module must remain evidence");
}

#[test]
fn macro_bodies_and_invocations_do_not_supply_recall_guard_evidence() {
    let traits = valid_traits_source();
    let production_without_exact =
        valid_lane_source().replace("AND m.content = '{}'", "AND m.content = 'other'");
    for (label, prefix, suffix) in [
        (
            "macro_rules equality decoy",
            "macro_rules! decoy { () => { ",
            " }; }\n",
        ),
        ("macro call equality decoy", "decoy! { ", " }\n"),
    ] {
        let fixture = format!(
            "{production_without_exact}\n{prefix}const EXACT: &str = \"AND m.content = '{{}}'\";\n{suffix}"
        );
        let error =
            check_raw_distance_semantic_contract(&[("ladybug.rs", fixture.as_str())], traits)
                .expect_err("macro decoy must not supply equality evidence");
        assert!(
            error.contains("exact-content dedup must match content by equality"),
            "{label}: error should name equality: {error}"
        );
    }

    let trait_macro_decoy = "pub trait VectorStore { fn nearest_by_raw_distance(); fn find_active_exact_content(); }\nmacro_rules! decoy { () => { pub struct RawDistanceQuery; pub struct RawDistanceCandidate; pub struct ExactContentCandidate; }; }\n";
    let error = check_raw_distance_semantic_contract(
        &[("ladybug.rs", valid_lane_source())],
        trait_macro_decoy,
    )
    .expect_err("macro_rules body must not declare trait types");
    assert!(
        error.contains("RawDistanceQuery")
            || error.contains("RawDistanceCandidate")
            || error.contains("ExactContentCandidate"),
        "error must name the missing pub struct type: {error}"
    );
    let trait_macro_call = "pub trait VectorStore { fn nearest_by_raw_distance(); fn find_active_exact_content(); }\ndecoy! { pub struct RawDistanceQuery; pub struct RawDistanceCandidate; pub struct ExactContentCandidate; }\n";
    let error = check_raw_distance_semantic_contract(
        &[("ladybug.rs", valid_lane_source())],
        trait_macro_call,
    )
    .expect_err("macro invocation must not declare trait types");
    assert!(
        error.contains("RawDistanceQuery")
            || error.contains("RawDistanceCandidate")
            || error.contains("ExactContentCandidate"),
        "error must name the missing pub struct type: {error}"
    );

    let formatted_real_code = "fn lane(dim: usize) {\n    let q = format!(\"AND m.content = '{}' ORDER BY dist ASC, m.id ASC array_distance(m.embedding, {}) {}\", vec![\"0.0\"; dim].join(\",\"));\n    let _ = q;\n}\n";
    check_raw_distance_semantic_contract(&[("ladybug.rs", formatted_real_code)], traits)
        .expect("legitimate format!/vec! real code must remain guard evidence");
}

#[test]
fn trait_contract_requires_vector_store_body_and_exact_declaration_kinds() {
    let structs = "pub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\n";
    let wrong_scopes = [
        (
            "other trait",
            format!(
                "{structs}pub trait Other {{ fn nearest_by_raw_distance(); fn find_active_exact_content(); }}\n"
            ),
        ),
        (
            "free functions",
            format!(
                "{structs}fn nearest_by_raw_distance() {{}} fn find_active_exact_content() {{}}\n"
            ),
        ),
        (
            "const and type method names",
            format!(
                "{structs}const nearest_by_raw_distance: usize = 0; type find_active_exact_content = ();\n"
            ),
        ),
        (
            "wrong kind inside VectorStore",
            format!(
                "{structs}pub trait VectorStore {{ const nearest_by_raw_distance: usize; type find_active_exact_content; }}\n"
            ),
        ),
        (
            "nested functions in default method",
            format!(
                "{structs}pub trait VectorStore {{ fn other() {{ fn nearest_by_raw_distance() {{}} fn find_active_exact_content() {{}} }} }}\n"
            ),
        ),
    ];
    for (label, source) in wrong_scopes {
        let error =
            check_raw_distance_semantic_contract(&[("ladybug.rs", valid_lane_source())], &source)
                .expect_err("wrong-scope trait methods must fail");
        assert!(
            error.contains("nearest_by_raw_distance")
                || error.contains("find_active_exact_content"),
            "{label}: error must name the missing VectorStore method: {error}"
        );
    }

    let methods =
        "pub trait VectorStore { fn nearest_by_raw_distance(); fn find_active_exact_content(); }\n";
    for (label, source) in [
        (
            "const and type instead of pub struct",
            format!(
                "{methods}pub const RawDistanceQuery: usize = 0; pub type RawDistanceCandidate = (); pub enum ExactContentCandidate {{ A }}\n"
            ),
        ),
        (
            "non-pub struct",
            format!(
                "{methods}struct RawDistanceQuery; pub struct RawDistanceCandidate; pub struct ExactContentCandidate;\n"
            ),
        ),
        (
            "nested pub struct",
            format!(
                "{methods}fn holder() {{ pub struct RawDistanceQuery; }} pub struct RawDistanceCandidate; pub struct ExactContentCandidate;\n"
            ),
        ),
    ] {
        let error =
            check_raw_distance_semantic_contract(&[("ladybug.rs", valid_lane_source())], &source)
                .expect_err("wrong-scope or wrong-kind type declarations must fail");
        assert!(
            error.contains("RawDistanceQuery")
                || error.contains("RawDistanceCandidate")
                || error.contains("ExactContentCandidate"),
            "{label}: error must name the missing pub struct: {error}"
        );
    }

    let valid_with_macro_decoy_like = valid_traits_source();
    check_raw_distance_semantic_contract(
        &[("ladybug.rs", valid_lane_source())],
        valid_with_macro_decoy_like,
    )
    .expect("valid VectorStore and pub struct fixture must pass");
}

#[test]
fn unterminated_rust_lexemes_are_rejected_by_recall_guard() {
    let cases = [
        (
            "raw string",
            "pub fn other() { let _ = r#\"unterminated; }\n",
        ),
        (
            "block comment",
            "pub fn other() {}\n/* unterminated comment\n",
        ),
        (
            "normal string",
            "pub fn other() { let _ = \"unterminated; }\n",
        ),
        (
            "byte string",
            "pub fn other() { let _ = b\"unterminated; }\n",
        ),
        ("C string", "pub fn other() { let _ = c\"unterminated; }\n"),
        (
            "raw byte string",
            "pub fn other() { let _ = br#\"unterminated; }\n",
        ),
        (
            "raw C string",
            "pub fn other() { let _ = cr#\"unterminated; }\n",
        ),
        ("char literal", "pub fn other() { let _ = 'x; }\n"),
    ];
    for (label, source) in cases {
        let error = production_tokens_from_modules(&[("ladybug.rs", source)])
            .expect_err(&format!("{label} must fail lexing"));
        assert!(
            error.to_ascii_lowercase().contains("unterminated"),
            "{label}: error must say unterminated: {error}"
        );
    }
}

#[test]
fn equivalent_cfg_test_predicates_are_stripped_by_recall_guard() {
    let production_without_exact =
        valid_lane_source().replace("AND m.content = '{}'", "AND m.content = 'other'");
    for predicate in ["cfg(any(test))", "cfg(all(test))", "cfg(all(test, unix))"] {
        let fixture = format!(
            "{production_without_exact}\n#[{predicate}]\nconst FAKE: &str = \"AND m.content = '{{}}'\";\n"
        );
        let error = check_raw_distance_semantic_contract(
            &[("ladybug.rs", fixture.as_str())],
            valid_traits_source(),
        )
        .expect_err("equivalent test-only cfg predicate must not supply lane evidence");
        assert!(
            error.contains("exact-content dedup must match content by equality"),
            "{predicate}: error should name equality: {error}"
        );
    }
    for predicate in ["cfg(not(test))", "cfg(unix)", "cfg(any(test, unix))"] {
        let fixture = format!(
            "{production_without_exact}\n#[{predicate}]\nconst FAKE: &str = \"AND m.content = '{{}}'\";\n"
        );
        check_raw_distance_semantic_contract(
            &[("ladybug.rs", fixture.as_str())],
            valid_traits_source(),
        )
        .unwrap_or_else(|error| panic!("{predicate} must remain production evidence: {error}"));
    }
    for unsupported in [
        format!(
            "{}\n#[cfg(foo(test))]\nconst FAKE: &str = \"AND m.content LIKE '{{}}'\";\n",
            valid_lane_source()
        ),
        format!(
            "{}\n#[cfg(foo = test)]\nconst FAKE: &str = \"AND m.content LIKE '{{}}'\";\n",
            valid_lane_source()
        ),
    ] {
        let error = check_raw_distance_semantic_contract(
            &[("ladybug.rs", unsupported.as_str())],
            valid_traits_source(),
        )
        .expect_err("unsupported test-containing cfg form must fail closed");
        assert!(
            error.to_ascii_lowercase().contains("cfg"),
            "error must name the cfg failure: {error}"
        );
    }
}

#[test]
fn trait_contract_each_name_is_production_only() {
    let names = [
        "nearest_by_raw_distance",
        "find_active_exact_content",
        "RawDistanceQuery",
        "RawDistanceCandidate",
        "ExactContentCandidate",
    ];
    for name in names {
        let production = valid_traits_source().replace(name, "removed_name");
        assert_ne!(
            production,
            *valid_traits_source(),
            "fixture must remove {name} from production traits"
        );
        let fixtures = [
            ("line comment", format!("// {name}")),
            ("block comment", format!("/* {name} */")),
            ("string literal", format!("const FAKE: &str = \"{name}\";")),
            (
                "cfg(test) const item",
                format!("#[cfg(test)] const {name}: usize = 1;"),
            ),
            (
                "cfg(test) module",
                format!("#[cfg(test)] mod tests {{ const {name}: usize = 1; }}"),
            ),
            (
                "cfg(test) macro invocation",
                format!("#[cfg(test)] tokio::task_local! {{ static FAKE: () = {name}; }}"),
            ),
            (
                "cfg(test) attributed let",
                format!("#[cfg(test)] let _ = {name};"),
            ),
        ];
        for (label, extra) in fixtures {
            let fixture = format!("{production}\n{extra}\n");
            let error = check_raw_distance_semantic_contract(
                &[("ladybug.rs", valid_lane_source())],
                &fixture,
            )
            .expect_err("trait name present only in a comment or test-only item must fail");
            let expected = format!("traits.rs must declare the contract name: {name}");
            assert!(
                error.contains(&expected),
                "{name} via {label}: expected {expected:?}, got: {error}"
            );
        }
    }
}

#[test]
fn comment_mentioning_forbidden_like_is_not_degradation() {
    let production_like = format!(
        "{}\nconst LIKE: &str = \"AND m.content LIKE '{{}}'\";\n",
        valid_lane_source()
    );
    let error = check_raw_distance_semantic_contract(
        &[("ladybug.rs", &production_like)],
        valid_traits_source(),
    )
    .expect_err("production LIKE SQL must fail");
    assert!(
        error.contains("must never degrade to LIKE"),
        "error must name LIKE degradation: {error}"
    );

    let non_production_like = [
        "// comment mentioning m.content LIKE".to_string(),
        "#[cfg(test)] const LIKE: &str = \"AND m.content LIKE '{}'\";".to_string(),
        "#[cfg(test)] mod tests { const LIKE: &str = \"AND m.content LIKE '{}'\"; }".to_string(),
        "#[cfg(test)] thread_local! { static LIKE: () = \"AND m.content LIKE '{}'\"; }".to_string(),
        "#[cfg(test)] let _ = \"AND m.content LIKE '{}'\";".to_string(),
    ];
    for extra in non_production_like {
        let fixture = format!("{}\n{extra}\n", valid_lane_source());
        check_raw_distance_semantic_contract(&[("ladybug.rs", &fixture)], valid_traits_source())
            .unwrap_or_else(|error| {
                panic!("comment/test-only LIKE is not production SQL: {error}")
            });
    }
}

#[test]
fn relocated_lane_in_child_module_satisfies_contract() {
    let tree = write_temp_tree(
        "relocated-lane",
        &[
            (
                "ladybug.rs",
                "pub struct LadybugStore;\npub mod vector_store;\n",
            ),
            (
                "ladybug/vector_store.rs",
                "fn lane() {\n    let a = \"AND m.content = '{}'\";\n    let b = \"ORDER BY dist ASC, m.id ASC\";\n    let c = \"array_distance(m.embedding, {})\";\n    let d = \"0.0\";\n}\n",
            ),
        ],
    );
    let modules = read_module_tree(&tree.join("ladybug.rs")).expect("fixture module tree readable");
    assert!(
        modules
            .iter()
            .any(|(path, _)| path == "ladybug/vector_store.rs"),
        "reader must include child module files"
    );
    let sources = as_sources(&modules);
    check_raw_distance_semantic_contract(&sources, valid_traits_source())
        .expect("contract tokens found in child module must pass");
    let _ = std::fs::remove_dir_all(&tree);
}

#[cfg(unix)]
#[test]
fn symlinked_module_paths_are_rejected_by_recall_reader() {
    use std::os::unix::fs::symlink;

    let tree = write_temp_tree(
        "recall-symlink-dir",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    let real_dir = write_temp_tree(
        "recall-symlink-target",
        &[(
            "ladybug/vector_store.rs",
            "fn lane() {\n    let a = \"AND m.content = '{}'\";\n}\n",
        )],
    );
    symlink(real_dir.join("ladybug"), tree.join("ladybug"))
        .expect("symlink module directory fixture");
    let result = read_module_tree(&tree.join("ladybug.rs"));
    let _ = std::fs::remove_dir_all(&tree);
    let _ = std::fs::remove_dir_all(&real_dir);
    let error = result.expect_err("symlinked module dir must fail");
    assert!(
        error.contains("symlink"),
        "error must name the symlink module directory: {error}"
    );

    let tree = write_temp_tree(
        "recall-symlink-child",
        &[
            ("ladybug.rs", "pub struct LadybugStore;\n"),
            ("ladybug/real.rs", "fn lane() {}\n"),
        ],
    );
    symlink("real.rs", tree.join("ladybug/linked.rs")).expect("symlink child fixture");
    let result = read_module_tree(&tree.join("ladybug.rs"));
    let _ = std::fs::remove_dir_all(&tree);
    let error = result.expect_err("symlinked child module must fail");
    assert!(
        error.contains("symlink"),
        "error must name the symlink child: {error}"
    );

    let parent_target = write_temp_tree(
        "recall-symlink-parent-target",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    let parent_tree = write_temp_tree("recall-symlink-parent", &[("placeholder.txt", "")]);
    symlink(&parent_target, parent_tree.join("linked_parent")).expect("symlink parent fixture");
    let result = read_module_tree(&parent_tree.join("linked_parent/ladybug.rs"));
    let _ = std::fs::remove_dir_all(&parent_tree);
    let _ = std::fs::remove_dir_all(&parent_target);
    let error = result.expect_err("symlinked parent component must fail");
    assert!(
        error.contains("symlink"),
        "error must name the symlinked parent component: {error}"
    );

    let outside_base = ["/private/var/tmp", "/var/tmp"]
        .into_iter()
        .map(Path::new)
        .find(|path| path.is_dir())
        .map(|path| {
            path.join(format!(
                "ns-recall-unanchored-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ))
        })
        .expect("outside-anchor temp directory");
    std::fs::create_dir_all(&outside_base).expect("create outside-anchor fixture directory");
    std::fs::write(outside_base.join("real.rs"), "fn real() {}\n")
        .expect("write outside-anchor fixture");
    symlink("real.rs", outside_base.join("linked.rs")).expect("outside-anchor symlink fixture");
    let error = check_module_path_components(&outside_base.join("linked.rs"))
        .expect_err("unanchored absolute symlink path must fail closed");
    let _ = std::fs::remove_dir_all(&outside_base);
    assert!(
        error.to_ascii_lowercase().contains("unanchor")
            || error.to_ascii_lowercase().contains("symlink"),
        "error must name unanchored or symlink rejection: {error}"
    );

    let valid_tree = write_temp_tree(
        "recall-valid-anchor",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    check_module_path_components(&valid_tree.join("ladybug.rs"))
        .expect("canonicalized temp anchor path must pass");
    let _ = std::fs::remove_dir_all(&valid_tree);

    let metadata_tree = write_temp_tree(
        "recall-missing-meta",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    let error = check_module_path_components(&metadata_tree.join("missing.rs"))
        .expect_err("missing path component metadata must fail closed");
    let _ = std::fs::remove_dir_all(&metadata_tree);
    assert!(
        error.to_ascii_lowercase().contains("unreadable"),
        "error must name metadata failure: {error}"
    );

    let symlink_anchor_tree = write_temp_tree("recall-symlink-anchor", &[("placeholder.txt", "")]);
    let symlink_anchor_target = write_temp_tree(
        "recall-symlink-anchor-target",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    symlink(
        &symlink_anchor_target,
        symlink_anchor_tree.join("linked_anchor"),
    )
    .expect("symlinked anchor fixture");
    let error = check_module_path_components(&symlink_anchor_tree.join("linked_anchor/ladybug.rs"))
        .expect_err("symlinked anchor directory must fail closed");
    let _ = std::fs::remove_dir_all(&symlink_anchor_tree);
    let _ = std::fs::remove_dir_all(&symlink_anchor_target);
    assert!(
        error.contains("symlink"),
        "error must name the symlinked anchor directory: {error}"
    );
}

// ── 3. exact-identifier / exact-match behavioral lane ───────────────────────

/// The exact-matching predicate behavior, exercised on the real shipped
/// `src/search.rs` compiled from its source path above: identifiers match by
/// exact equality (never by substring or case-folding), the path prefix is a
/// real boundary-prefix match, a fact's shape is keyed by the exact
/// `decision` object presence, and staleness excludes exact "changed" source
/// currency only when semantic verification is not "verified".
#[test]
fn exact_match_predicates_match_exactly_and_nothing_else() {
    // Exact type identity: a declared list matches those types and only
    // those; a case variant is a different identifier and must not pass.
    let filters = SearchFilters {
        memory_types: vec!["fact".to_string()],
        fact_shape: None,
        path_prefix: None,
        path_prefix_forms: Vec::new(),
        exclude_stale: false,
        include_code_ast: false,
    };
    assert!(type_allowed("fact", &filters));
    assert!(!type_allowed("Fact", &filters), "match is case-exact");
    assert!(
        !type_allowed("factor", &filters),
        "match is not a substring"
    );
    assert!(!type_allowed("code_ast", &filters));

    // code_ast stays opt-in.
    let with_ast = SearchFilters {
        memory_types: vec![],
        fact_shape: None,
        path_prefix: None,
        path_prefix_forms: Vec::new(),
        exclude_stale: false,
        include_code_ast: true,
    };
    assert!(type_allowed("fact", &with_ast));
    assert!(type_allowed("code_ast", &with_ast));

    // Path prefix: a real segment-boundary-anchored starts_with, empty
    // prefix means "no filter", not "match nothing".
    assert!(path_prefix_matches("src/store/ladybug.rs", Some("src/")));
    assert!(
        !path_prefix_matches("src/store/ladybug.rs", Some("sources/")),
        "a wrong prefix must not match"
    );
    assert!(path_prefix_matches("anything", Some("")));
    assert!(path_prefix_matches("anything", None));

    // Fact shape: exact-shaped keys, checked on the decision object itself.
    assert!(fact_shape_matches(
        &serde_json::json!({"decision": {"component": "c"}}),
        "decision"
    ));
    assert!(
        !fact_shape_matches(&serde_json::json!({"Decision": {}}), "decision"),
        "key is exact"
    );
    assert!(
        !fact_shape_matches(&serde_json::json!({"decision": null}), "decision"),
        "a null key is absent"
    );
    assert!(fact_shape_matches(
        &serde_json::json!({"topology": {}}),
        "topology"
    ));
    assert!(fact_shape_matches(&serde_json::json!({}), "any"));

    // Staleness: exclude exactly "changed"-unless-verified, nothing else.
    let changed_unverified =
        serde_json::json!({"source_currency": "changed", "verification": {"status": "unverified"}});
    let changed_verified =
        serde_json::json!({"source_currency": "changed", "verification": {"status": "verified"}});
    let untouched = serde_json::json!({"source_currency": "unchanged"});
    assert!(is_stale_for_filter(&changed_unverified));
    assert!(!is_stale_for_filter(&changed_verified));
    assert!(!is_stale_for_filter(&untouched));
    assert!(!is_stale_for_filter(&serde_json::json!({})));
}

#[test]
fn control_flow_negation_is_not_a_macro_invocation_in_recall_guard() {
    let traits = valid_traits_source();
    for (label, extra) in [
        (
            "if negation",
            "if !(q.contains(\"AND m.content LIKE '{}'\")) {}",
        ),
        (
            "while negation",
            "while !(q.contains(\"AND m.content LIKE '{}'\")) {}",
        ),
        (
            "else block negation",
            "else !{ let _ = q.contains(\"AND m.content LIKE '{}'\"); }",
        ),
    ] {
        let source = format!("{}\nfn lane() {{ {extra} }}\n", valid_lane_source());
        let error = check_raw_distance_semantic_contract(&[("ladybug.rs", &source)], traits)
            .expect_err(&format!(
                "{label}: LIKE inside control-flow negation must fail the recall guard"
            ));
        assert!(
            error.contains("must never degrade to LIKE"),
            "{label}: error must name LIKE degradation: {error}"
        );
    }

    let without_equal =
        valid_lane_source().replace("const EXACT: &str = \"AND m.content = '{}'\";\n", "");
    assert_ne!(without_equal, valid_lane_source());
    let raw_macro_only = format!(
        "{without_equal}\nr#match! {{ const EXACT: &str = \"AND m.content = '{{}}'\"; }}\n"
    );
    let error = check_raw_distance_semantic_contract(&[("ladybug.rs", &raw_macro_only)], traits)
        .expect_err("raw-keyword macro must still be excluded from positive evidence");
    assert!(
        error.contains("exact-content dedup must match content by equality"),
        "error must say equality evidence is missing: {error}"
    );
}

#[test]
fn recall_negative_census_preserves_macro_arguments() {
    let traits = valid_traits_source();
    for (label, extra) in [
        (
            "tracing debug macro",
            "fn extra() { tracing::debug!(\"AND m.content LIKE '{}'\"); }\n",
        ),
        (
            "custom macro",
            "fn extra() { custom_macro!(\"AND m.content LIKE '{}'\"); }\n",
        ),
    ] {
        let source = format!("{}{extra}", valid_lane_source());
        let error = check_raw_distance_semantic_contract(&[("ladybug.rs", &source)], traits)
            .expect_err(&format!(
                "{label}: LIKE inside an executable macro argument must fail the recall guard"
            ));
        assert!(
            error.contains("must never degrade to LIKE"),
            "{label}: error must name LIKE degradation: {error}"
        );
    }

    let without_equal =
        valid_lane_source().replace("const EXACT: &str = \"AND m.content = '{}'\";\n", "");
    assert_ne!(without_equal, valid_lane_source());
    let decoy =
        format!("{without_equal}\ndecoy! {{ const EXACT: &str = \"AND m.content = '{{}}'\"; }}\n");
    let error = check_raw_distance_semantic_contract(&[("ladybug.rs", &decoy)], traits)
        .expect_err("an opaque macro must not satisfy positive equality evidence");
    assert!(
        error.contains("exact-content dedup must match content by equality"),
        "error must say equality evidence is missing: {error}"
    );

    let cfg_test_macro = format!(
        "{}\n#[cfg(test)] fn t() {{ tracing::debug!(\"AND m.content LIKE '{{}}'\"); }}\n",
        valid_lane_source()
    );
    check_raw_distance_semantic_contract(&[("ladybug.rs", &cfg_test_macro)], traits)
        .expect("cfg(test) macro arguments are excluded from both projections");

    let macro_rules_decoy = format!(
        "{}\nmacro_rules! decoy {{ () => {{ \"AND m.content LIKE '{{}}'\" }}; }}\n",
        valid_lane_source()
    );
    let error = check_raw_distance_semantic_contract(&[("ladybug.rs", &macro_rules_decoy)], traits)
        .expect_err("production macro_rules bodies remain in the negative recall census");
    assert!(error.contains("must never degrade to LIKE"), "{error}");
}

#[test]
fn allowlisted_macro_arguments_stay_opaque_in_both_recall_projections() {
    let source = format!(
        "{}\nfn extra() {{ vec!(#[cfg(test)] fn hidden() {{}}); }}\n",
        valid_lane_source()
    );
    for strip_opaque_macros in [true, false] {
        let production = production_tokens_from_modules_with_macro_mode(
            &[("ladybug.rs", source.as_str())],
            strip_opaque_macros,
        )
        .expect("production scan");
        let text = production
            .iter()
            .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            text.contains("hidden"),
            "allowlisted macro arguments must stay verbatim in both projections (strip_opaque_macros={strip_opaque_macros}): {text}"
        );
    }
}

#[test]
fn recall_negative_census_retains_production_macro_rules_bodies() {
    let traits = valid_traits_source();
    let hide_like = format!(
        "{}\nmacro_rules! hide_like {{ () => {{ \"AND m.content LIKE '{{}}'\" }}; }}\nfn extra() {{ let _ = hide_like!(); }}\n",
        valid_lane_source()
    );
    let error = check_raw_distance_semantic_contract(&[("ladybug.rs", &hide_like)], traits)
        .expect_err("invoked macro_rules expanding to a LIKE literal must fail");
    assert!(error.contains("must never degrade to LIKE"), "{error}");

    let cfg_test_only = format!(
        "{}\n#[cfg(test)] macro_rules! test_like {{ () => {{ \"AND m.content LIKE '{{}}'\" }}; }}\n",
        valid_lane_source()
    );
    check_raw_distance_semantic_contract(&[("ladybug.rs", &cfg_test_only)], traits)
        .expect("cfg(test) macro_rules definitions are excluded from both projections");

    let harmless = format!(
        "{}\nmacro_rules! harmless {{ () => {{ \"ok\" }}; }}\n",
        valid_lane_source()
    );
    check_raw_distance_semantic_contract(&[("ladybug.rs", &harmless)], traits)
        .expect("harmless production macro_rules bodies pass the negative recall census");

    let without_equal =
        valid_lane_source().replace("const EXACT: &str = \"AND m.content = '{}'\";\n", "");
    assert_ne!(without_equal, valid_lane_source());
    let positive_decoy = format!(
        "{without_equal}\nmacro_rules! decoy {{ () => {{ const EXACT: &str = \"AND m.content = '{{}}'\"; }}; }}\n"
    );
    let error = check_raw_distance_semantic_contract(&[("ladybug.rs", &positive_decoy)], traits)
        .expect_err("production macro_rules bodies must not satisfy positive equality evidence");
    assert!(
        error.contains("exact-content dedup must match content by equality"),
        "{error}"
    );
}

#[test]
fn macro_path_edge_cases_are_classified_conservatively() {
    for (label, source) in [
        ("standalone super", "super!(Database::new(path, config));"),
        ("standalone crate", "crate!(Database::new(path, config));"),
        (
            "non-raw keyword segment",
            "foo::if!(Database::new(path, config));",
        ),
    ] {
        let tokens = lex_rust(source).expect("fixture lexes");
        assert!(
            production_macro_invocation_end(&tokens, 0)
                .expect("macro scan must not fail")
                .is_none(),
            "{label}: invalid macro path must not be treated as a macro: {source}"
        );
        let production =
            production_tokens_from_modules(&[("ladybug.rs", source)]).expect("source readable");
        let text = production
            .iter()
            .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            text.contains("Database : : new"),
            "{label}: unclassified macro path must remain visible evidence: {text}"
        );
    }
    for prefix in ["self::decoy!", "super::decoy!"] {
        let source = format!(
            "{}\n{prefix} {{ const DECOY: &str = \"AND m.content LIKE '{{}}'\"; }}\n",
            valid_lane_source()
        );
        let production = production_tokens_from_modules(&[("ladybug.rs", source.as_str())])
            .expect("source readable");
        let text = production
            .iter()
            .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !text.contains("LIKE") && !text.contains("DECOY"),
            "{prefix}: validated-root macro must be excluded from positive evidence: {text}"
        );
    }
}

#[test]
fn recall_negative_census_preserves_opaque_macro_tokens() {
    let traits = valid_traits_source();
    for (label, extra) in [
        (
            "cfg(test) statement inside opaque macro",
            "fn extra() { erase_cfg! { #[cfg(test)] let _ = \"AND m.content LIKE '{}'\"; } }\n",
        ),
        (
            "macro_rules inside opaque macro",
            "fn extra() { erase_cfg! { macro_rules! inner { () => { \"AND m.content LIKE '{}'\" }; } } }\n",
        ),
    ] {
        let source = format!("{}{extra}", valid_lane_source());
        let error = check_raw_distance_semantic_contract(&[("ladybug.rs", &source)], traits)
            .expect_err(&format!(
                "{label}: LIKE inside opaque macro must fail the negative recall guard"
            ));
        assert!(
            error.contains("must never degrade to LIKE"),
            "{label}: error must name LIKE degradation: {error}"
        );
    }

    let error =
        production_tokens_from_modules_with_macro_mode(&[("ladybug.rs", "erase_cfg! { x")], false)
            .expect_err("unclosed opaque macro must fail negative projection");
    assert!(
        error.contains("unclosed") && error.contains("macro"),
        "error must name the unclosed macro: {error}"
    );
}

#[test]
fn malformed_macro_rules_definition_missing_name_fails_closed() {
    let malformed = format!(
        "{}\nmacro_rules! 123 {{ () => {{ const EXACT: &str = \"AND m.content = '{{}}'\"; }}; }}\n",
        valid_lane_source()
    );
    let traits = valid_traits_source();
    let error = check_raw_distance_semantic_contract(&[("ladybug.rs", &malformed)], traits)
        .expect_err("malformed macro_rules must fail closed in positive projection");
    assert!(
        error.contains("malformed macro_rules"),
        "positive projection error must name malformed macro_rules: {error}"
    );
    let error =
        production_tokens_from_modules_with_macro_mode(&[("ladybug.rs", &malformed)], false)
            .expect_err("malformed macro_rules must fail closed in negative projection");
    assert!(
        error.contains("malformed macro_rules"),
        "negative projection error must name malformed macro_rules: {error}"
    );
}

#[test]
fn raw_ident_cfg_cfg_attr_and_range_tails_are_normalized_and_tightened_in_recall_guard() {
    let traits = valid_traits_source();
    let production_without_exact =
        valid_lane_source().replace("AND m.content = '{}'", "AND m.content = 'other'");
    for (label, attr) in [
        ("raw cfg attribute name", "#[r#cfg(test)]\n"),
        ("raw test predicate", "#[cfg(r#test)]\n"),
        ("raw all test predicate", "#[cfg(r#all(r#test))]\n"),
    ] {
        let fixture = format!(
            "{production_without_exact}\n{attr}const FAKE: &str = \"AND m.content = '{{}}'\";\n"
        );
        let production = production_tokens_from_modules(&[("ladybug.rs", fixture.as_str())])
            .unwrap_or_else(|error| panic!("{label}: raw test-only cfg must strip: {error}"));
        let text = production
            .iter()
            .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !text.contains("AND m.content = '{}'")
                && !text.contains("cfg")
                && !text.contains("FAKE"),
            "{label}: raw test-only cfg leaked equality evidence: {text}"
        );
        let error =
            check_raw_distance_semantic_contract(&[("ladybug.rs", fixture.as_str())], traits)
                .expect_err("raw test-only cfg must not satisfy equality evidence");
        assert!(
            error.contains("exact-content dedup must match content by equality"),
            "{label}: error should name equality: {error}"
        );
    }

    let without_exact =
        valid_lane_source().replace("const EXACT: &str = \"AND m.content = '{}'\";\n", "");
    assert_ne!(without_exact, valid_lane_source());
    for (label, attr) in [
        ("raw not test predicate", "#[cfg(r#not(r#test))]\n"),
        (
            "raw cfg_attr attribute name",
            "#[r#cfg_attr(not(test), allow(dead_code))]\n",
        ),
    ] {
        let fixture =
            format!("{without_exact}\n{attr}const EXACT: &str = \"AND m.content = '{{}}'\";\n");
        let production = production_tokens_from_modules(&[("ladybug.rs", fixture.as_str())])
            .unwrap_or_else(|error| panic!("{label}: non-test raw cfg must strip: {error}"));
        let text = production
            .iter()
            .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !text.contains("r#")
                && !text.contains("cfg")
                && !text.contains("allow")
                && !text.contains("dead_code")
                && !text.contains("not ( test )"),
            "{label}: non-test raw cfg attribute tokens leaked: {text}"
        );
        assert!(
            text.contains("AND m.content = '{}'") && text.contains("EXACT"),
            "{label}: production EXACT item must remain evidence: {text}"
        );
        check_raw_distance_semantic_contract(&[("ladybug.rs", fixture.as_str())], traits)
            .unwrap_or_else(|error| panic!("{label}: production lane must pass guard: {error}"));
    }

    for (label, attr) in [
        (
            "raw cfg_attr emitted path",
            "#[r#cfg_attr(not(test), path = \"other.rs\")]\n",
        ),
        (
            "raw test predicate cfg_attr",
            "#[cfg_attr(r#test, allow(dead_code))]\n",
        ),
        (
            "raw test predicate cfg_attr path",
            "#[cfg_attr(r#test, path = \"other.rs\")]\n",
        ),
        (
            "missing comma between emitted meta items",
            "#[cfg_attr(not(test), allow(dead_code) cfg(test))]\n",
        ),
    ] {
        let fixture = format!("{}\n{attr}const KEEP: &str = \"\";\n", valid_lane_source());
        match production_tokens_from_modules(&[("ladybug.rs", fixture.as_str())]) {
            Err(error) => assert!(
                error.to_ascii_lowercase().contains("cfg"),
                "{label}: fail-closed error must name cfg/cfg_attr: {error}"
            ),
            Ok(production) => {
                let text = production
                    .iter()
                    .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
                    .collect::<Vec<_>>()
                    .join(" ");
                panic!("{label}: dangerous or malformed cfg_attr must fail closed, got: {text}");
            }
        }
    }

    for (label, statement) in [
        (
            "range tail",
            "fn extra() { #[cfg(test)] if true {} ..\"AND m.content LIKE '{}'\"; }",
        ),
        (
            "inclusive range tail",
            "fn extra() { #[cfg(test)] if true {} ..=\"AND m.content LIKE '{}'\"; }",
        ),
    ] {
        let fixture = format!("{}\n{statement}\n", valid_lane_source());
        let production = production_tokens_from_modules(&[("ladybug.rs", fixture.as_str())])
            .unwrap_or_else(|error| panic!("{label}: range tail must strip cleanly: {error}"));
        let text = production
            .iter()
            .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            text.contains("AND m.content LIKE '{}'"),
            "{label}: range statement must remain production evidence: {text}"
        );
        let error =
            check_raw_distance_semantic_contract(&[("ladybug.rs", fixture.as_str())], traits)
                .expect_err("range tail must leave LIKE visible to the negative recall census");
        assert!(
            error.contains("must never degrade to LIKE"),
            "{label}: error must name LIKE degradation: {error}"
        );
    }
}

#[test]
fn cfg_test_item_const_expr_braces_do_not_swallow_production() {
    let exact_source = format!(
        "#[cfg(test)]\nstruct Marker<const B: bool = {{ 1 < 2 }}>;\n{}let _ = 1 > 0;\n",
        valid_lane_source()
    );
    let production = production_tokens_from_modules(&[("ladybug.rs", exact_source.as_str())])
        .unwrap_or_else(|error| panic!("const-expr cfg(test) struct must strip cleanly: {error}"));
    let text = production
        .iter()
        .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("Marker"),
        "cfg(test) marker must be stripped: {text}"
    );
    assert!(
        text.contains("AND m.content = '{}'"),
        "raw-distance lane must remain evidence: {text}"
    );
    assert!(
        text.contains("1 > 0"),
        "trailing comparison must remain production evidence: {text}"
    );
    let negative = production_tokens_from_modules_with_macro_mode(
        &[("ladybug.rs", exact_source.as_str())],
        false,
    )
    .unwrap_or_else(|error| {
        panic!("negative projection must parse const-expr cfg(test) struct: {error}")
    });
    let negative_text = negative
        .iter()
        .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !negative_text.contains("Marker")
            && negative_text.contains("AND m.content = '{}'")
            && negative_text.contains("1 > 0"),
        "negative projection must retain production lane and comparison: {negative_text}"
    );
    check_raw_distance_semantic_contract(
        &[("ladybug.rs", exact_source.as_str())],
        valid_traits_source(),
    )
    .unwrap_or_else(|error| {
        panic!("production lane after const-expr cfg(test) struct must satisfy contract: {error}")
    });

    let cases = [
        (
            "struct unit",
            "struct MarkerUnit<const B: bool = { 1 < 2 }>;",
            "MarkerUnit",
        ),
        (
            "struct tuple",
            "struct MarkerTuple<const B: bool = { 1 > 2 }>(u8);",
            "MarkerTuple",
        ),
        (
            "struct braced",
            "struct MarkerBraced<const B: bool = { 1 <= 2 }> { field: u8 }",
            "MarkerBraced",
        ),
        (
            "nested braces",
            "struct MarkerNested<const B: bool = { { 1 >= 2 } }>;",
            "MarkerNested",
        ),
        (
            "shifts",
            "struct MarkerShifts<const B: bool = { (1 << 2) > (1 >> 3) }>;",
            "MarkerShifts",
        ),
        (
            "fat arrow",
            "struct MarkerArrow<const B: bool = { match 1 { _ => 2 } == 2 }>;",
            "MarkerArrow",
        ),
        (
            "semicolon",
            "struct MarkerSemi<const B: bool = { let _ = 1; 1 < 2 }>;",
            "MarkerSemi",
        ),
        (
            "fn item",
            "fn marker_fn<const B: bool = { 1 < 2 }>() {}",
            "marker_fn",
        ),
        ("impl item", "impl MarkerImpl<{ 1 < 2 }> {}", "MarkerImpl"),
        (
            "trait item",
            "trait MarkerTrait<const B: bool = { 1 < 2 }> { fn m(); }",
            "MarkerTrait",
        ),
        (
            "enum item",
            "enum MarkerEnum<const B: bool = { 1 < 2 }> { A }",
            "MarkerEnum",
        ),
        (
            "where fn",
            "fn marker_where<T>() where T: Marker<{ 1 < 2 }> {}",
            "marker_where",
        ),
        (
            "where struct",
            "struct MarkerWhere<T> where T: Marker<{ 1 < 2 }> { field: T }",
            "MarkerWhere",
        ),
    ];
    for (label, item, needle) in cases {
        let source = format!(
            "#[cfg(test)]\n{item}\n{}\nlet _ = 1 > 0;\n",
            valid_lane_source()
        );
        for (projection, production) in [
            (
                "positive",
                production_tokens_from_modules(&[("ladybug.rs", source.as_str())]),
            ),
            (
                "negative",
                production_tokens_from_modules_with_macro_mode(
                    &[("ladybug.rs", source.as_str())],
                    false,
                ),
            ),
        ] {
            let production = production.unwrap_or_else(|error| {
                panic!(
                    "{label} ({projection}): const-expr cfg(test) item must strip cleanly: {error}"
                )
            });
            let text = production
                .iter()
                .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                !text.contains(needle),
                "{label} ({projection}): cfg(test) item must be stripped: {text}"
            );
            assert!(
                text.contains("AND m.content = '{}'"),
                "{label} ({projection}): production lane must remain: {text}"
            );
            assert!(
                text.contains("1 > 0"),
                "{label} ({projection}): production comparison must remain: {text}"
            );
        }
    }

    for (label, statement) in [
        (
            "turbofish const brace",
            "#[cfg(test)]\nif Foo::<{ 1 < 2 }>::ok() {}\n",
        ),
        (
            "nested turbofish const brace",
            "#[cfg(test)]\nif Foo::<{ { 1 < 2 } }>::ok() {}\n",
        ),
    ] {
        let source = format!("{statement}{}", valid_lane_source());
        let production = production_tokens_from_modules(&[("ladybug.rs", source.as_str())])
            .unwrap_or_else(|error| {
                panic!("{label}: attributed if statement must strip cleanly: {error}")
            });
        let text = production
            .iter()
            .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !text.contains("Foo") && !text.contains("ok"),
            "{label}: cfg(test) turbofish statement must be stripped: {text}"
        );
        assert!(
            text.contains("AND m.content = '{}'"),
            "{label}: production lane must remain: {text}"
        );
    }
}

#[test]
fn cfg_test_item_const_expr_braces_fail_closed() {
    for (label, item) in [
        (
            "unclosed const-expr brace",
            "struct Bad<const B: bool = { 1 < 2>;",
        ),
        (
            "extra closing angle",
            "struct Bad<const B: bool = { 1 < 2 }>>;",
        ),
        ("unmatched close paren", "struct Bad);"),
        ("unmatched close bracket", "struct Bad];"),
        ("unmatched close angle", "struct Bad>;"),
        ("unmatched close brace", "struct Bad};"),
    ] {
        let source = format!(
            "{}#[cfg(test)]\n{item}\npub fn keep() {{}}\n",
            valid_lane_source()
        );
        let Err(error) = production_tokens_from_modules(&[("ladybug.rs", source.as_str())]) else {
            panic!("{label} must fail closed");
        };
        assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "{label}: error must name the cfg(test) parse failure: {error}"
        );
    }
}

#[test]
fn production_scan_cfg_gated_test_modules_exclude_without_parse_errors() {
    let hidden = "#![cfg(test)]\n#[cfg_attr(test, allow(unused))]\nfn hidden() { let _ = \"AND m.content LIKE '{}'\"; }\n";
    let helper_production = format!("{}#[cfg(test)]\nmod tests;\n", valid_lane_source());
    let mod_production = format!(
        "#[cfg(test)]\nmod tests;\n#[cfg(test)]\nmod alpha;\n{}",
        valid_lane_source()
    );
    let cases = [
        (
            "helper.rs gated tests module",
            vec![
                ("ladybug.rs", "pub mod helper;\n"),
                ("ladybug/helper/tests/alpha.rs", hidden),
                ("ladybug/helper/tests.rs", hidden),
                ("ladybug/helper.rs", helper_production.as_str()),
            ],
        ),
        (
            "helper/mod.rs gated tests and sibling alpha",
            vec![
                ("ladybug.rs", "pub mod helper;\n"),
                ("ladybug/helper/alpha.rs", hidden),
                ("ladybug/helper/tests/alpha.rs", hidden),
                ("ladybug/helper/tests.rs", hidden),
                ("ladybug/helper/mod.rs", mod_production.as_str()),
            ],
        ),
    ];
    for (label, modules) in cases {
        for (projection, production) in [
            ("positive", production_tokens_from_modules(&modules)),
            (
                "negative",
                production_tokens_from_modules_with_macro_mode(&modules, false),
            ),
        ] {
            let production = production.unwrap_or_else(|error| {
                panic!("{label} ({projection}): cfg(test)-gated modules must parse: {error}")
            });
            let rels: Vec<&str> = production.iter().map(|(rel, _)| rel.as_str()).collect();
            for banned in [
                "ladybug/helper/tests.rs",
                "ladybug/helper/tests/alpha.rs",
                "ladybug/helper/alpha.rs",
            ] {
                assert!(
                    !rels.contains(&banned),
                    "{label} ({projection}): {banned} must be excluded: {rels:?}"
                );
            }
            let text = production
                .iter()
                .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                !text.contains("hidden") && !text.contains("LIKE"),
                "{label} ({projection}): hidden test file contents must not leak: {text}"
            );
        }
        check_raw_distance_semantic_contract(&modules, valid_traits_source()).unwrap_or_else(
            |error| panic!("{label}: production lane must satisfy contract: {error}"),
        );
    }
}

#[test]
fn production_scan_unconditional_tests_modules_remain_production_evidence() {
    let hidden = "#![cfg(test)]\n#[cfg_attr(test, allow(unused))]\nfn hidden() { let _ = \"AND m.content LIKE '{}'\"; }\n";

    let tests_rs = [
        ("ladybug.rs", "pub mod tests;\n"),
        ("ladybug/tests.rs", valid_lane_source()),
    ];
    check_raw_distance_semantic_contract(&tests_rs, valid_traits_source())
        .expect("unconditionally declared tests.rs must remain production evidence");
    for (projection, production) in [
        ("positive", production_tokens_from_modules(&tests_rs)),
        (
            "negative",
            production_tokens_from_modules_with_macro_mode(&tests_rs, false),
        ),
    ] {
        let production = production.expect("unconditional tests.rs");
        assert!(
            production.iter().any(|(rel, _)| rel == "ladybug/tests.rs"),
            "{projection}: unconditional tests.rs must not be excluded by path"
        );
    }

    let nested_tests = [
        ("ladybug.rs", "pub mod tests;\n"),
        ("ladybug/tests/mod.rs", "pub mod nested;\n"),
        ("ladybug/tests/nested.rs", valid_lane_source()),
    ];
    check_raw_distance_semantic_contract(&nested_tests, valid_traits_source())
        .expect("unconditional tests/nested.rs must remain production evidence");
    for (projection, production) in [
        ("positive", production_tokens_from_modules(&nested_tests)),
        (
            "negative",
            production_tokens_from_modules_with_macro_mode(&nested_tests, false),
        ),
    ] {
        let production = production.expect("unconditional nested");
        let rels: Vec<&str> = production.iter().map(|(rel, _)| rel.as_str()).collect();
        assert!(
            rels.contains(&"ladybug/tests/mod.rs") && rels.contains(&"ladybug/tests/nested.rs"),
            "{projection}: unconditional nested test directory must not be excluded: {rels:?}"
        );
    }

    let non_collision = [
        ("ladybug.rs", "#[cfg(test)]\nmod test;\npub mod tests;\n"),
        ("ladybug/test.rs", hidden),
        ("ladybug/tests.rs", valid_lane_source()),
    ];
    check_raw_distance_semantic_contract(&non_collision, valid_traits_source())
        .expect("cfg(test) mod test must not exclude unconditional tests.rs");
    for (projection, production) in [
        ("positive", production_tokens_from_modules(&non_collision)),
        (
            "negative",
            production_tokens_from_modules_with_macro_mode(&non_collision, false),
        ),
    ] {
        let production = production.expect("non-collision");
        let rels: Vec<&str> = production.iter().map(|(rel, _)| rel.as_str()).collect();
        assert!(
            rels.contains(&"ladybug/tests.rs") && !rels.contains(&"ladybug/test.rs"),
            "{projection}: only cfg(test) mod test.rs may be excluded: {rels:?}"
        );
    }

    let helper_tests = [
        ("ladybug.rs", "pub mod helper;\n"),
        ("ladybug/helper.rs", "pub mod tests;\n"),
        ("ladybug/helper/tests.rs", valid_lane_source()),
    ];
    check_raw_distance_semantic_contract(&helper_tests, valid_traits_source())
        .expect("unconditional helper/tests.rs must not be excluded by path");
    let production = production_tokens_from_modules(&helper_tests).expect("helper/tests.rs");
    assert!(
        production
            .iter()
            .any(|(rel, _)| rel == "ladybug/helper/tests.rs"),
        "unconditional helper/tests.rs must remain production evidence"
    );

    let helper_with_lane = format!("{}pub mod tests;\n", valid_lane_source());
    let helper_tests_forbidden = [
        ("ladybug.rs", "pub mod helper;\n"),
        ("ladybug/helper.rs", helper_with_lane.as_str()),
        (
            "ladybug/helper/tests.rs",
            "const BAD: &str = \"AND m.content LIKE '{}'\";\n",
        ),
    ];
    let error =
        check_raw_distance_semantic_contract(&helper_tests_forbidden, valid_traits_source())
            .expect_err("forbidden LIKE in unconditional helper/tests.rs must fail contract");
    assert!(
        error.contains("LIKE"),
        "error must name the LIKE regression: {error}"
    );
    let unconditional_inner_attr = [
        ("ladybug.rs", "pub mod helper;\n"),
        ("ladybug/helper.rs", helper_with_lane.as_str()),
        ("ladybug/helper/tests.rs", hidden),
    ];
    let error = production_tokens_from_modules(&unconditional_inner_attr)
        .expect_err("unconditional child with test-only inner attrs must fail closed");
    assert!(
        error.to_ascii_lowercase().contains("cfg(test)"),
        "error must name cfg(test): {error}"
    );
}

#[test]
fn cfg_test_path_attribute_modules_fail_closed() {
    let exact_repro = [
        (
            "ladybug.rs",
            "#[cfg(test)]\n#[path = \"ladybug/custom.rs\"]\nmod tests;\n",
        ),
        ("ladybug/custom.rs", valid_lane_source()),
    ];
    let Err(error) = production_tokens_from_modules(&exact_repro) else {
        panic!("exact #[cfg(test)] #[path = ...] repro must fail closed");
    };
    assert!(error.contains("path"), "error must name path: {error}");
    let Err(error) = production_tokens_from_modules_with_macro_mode(&exact_repro, false) else {
        panic!("negative projection must fail closed on #[path]");
    };
    assert!(error.contains("path"), "error must name path: {error}");
    let Err(error) = check_raw_distance_semantic_contract(&exact_repro, valid_traits_source())
    else {
        panic!("raw-distance semantic guard must fail closed on #[path]");
    };
    assert!(error.contains("path"), "error must name path: {error}");

    let cases = [
        (
            "path before cfg(test)",
            "#[path = \"ladybug/custom.rs\"]\n#[cfg(test)]\nmod tests;\n",
            "path",
        ),
        (
            "raw r#path attribute",
            "#[cfg(test)]\n#[r#path = \"ladybug/custom.rs\"]\nmod tests;\n",
            "path",
        ),
        (
            "cfg_attr path",
            "#[cfg(test)]\n#[cfg_attr(all(), path = \"ladybug/custom.rs\")]\nmod tests;\n",
            "cfg_attr",
        ),
        (
            "inline cfg(test) mod with path",
            "#[cfg(test)]\nmod tests {\n    #[path = \"custom.rs\"]\n    mod sub;\n}\n",
            "path",
        ),
        (
            "inline cfg(test) mod with cfg_attr path",
            "#[cfg(test)]\nmod tests {\n    #[cfg_attr(all(), path = \"custom.rs\")]\n    mod sub;\n}\n",
            "path",
        ),
        (
            "parent module with path",
            "#[path = \"other/mod.rs\"]\nmod helper {\n    #[cfg(test)]\n    mod tests;\n}\n",
            "path",
        ),
    ];
    for (label, root_source, expected) in cases {
        let modules = [
            ("ladybug.rs", root_source),
            ("ladybug/custom.rs", valid_lane_source()),
        ];
        let Err(error) = production_tokens_from_modules(&modules) else {
            panic!("{label} must fail closed");
        };
        assert!(
            error.contains(expected),
            "{label}: expected error containing {expected:?}, got: {error}"
        );
    }

    let positive = format!("#[path::custom_attr]\n{}", valid_lane_source());
    check_raw_distance_semantic_contract(
        &[("ladybug.rs", positive.as_str())],
        valid_traits_source(),
    )
    .expect("namespaced #[path::custom_attr] must not be rejected as #[path]");
}

#[test]
fn negative_projection_preserves_executable_attribute_arguments_in_recall_guard() {
    let exact_repro = format!(
        "{}\n#[tracing::instrument(skip_all, fields(q = \"AND m.content LIKE '{{}}'\"))]\nfn traced() {{}}\n",
        valid_lane_source()
    );
    let positive = production_tokens_from_modules(&[("ladybug.rs", exact_repro.as_str())])
        .expect("positive projection must strip tracing::instrument");
    let positive_text = positive
        .iter()
        .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !positive_text.contains("instrument"),
        "positive projection must strip attribute: {positive_text}"
    );
    let Err(error) = check_raw_distance_semantic_contract(
        &[("ladybug.rs", exact_repro.as_str())],
        valid_traits_source(),
    ) else {
        panic!("exact tracing::instrument LIKE repro must fail recall contract");
    };
    assert!(
        error.contains("LIKE"),
        "error must name LIKE regression: {error}"
    );

    for (label, snippet) in [
        (
            "single-segment proc macro",
            "#[instrument(fields(q = \"AND m.content LIKE '{}'\"))]\nfn traced() {}\n",
        ),
        (
            "cfg_attr wrapping executable attribute",
            "#[cfg_attr(not(test), tracing::instrument(fields(q = \"AND m.content LIKE '{}'\")))]\nfn traced() {}\n",
        ),
        (
            "executable attribute before cfg(test)",
            "#[tracing::instrument(fields(q = \"AND m.content LIKE '{}'\"))]\n#[cfg(test)]\nfn sneaky() {}\n",
        ),
        (
            "doc macro expression",
            "#[doc = my_macro!(\"AND m.content LIKE '{}'\")]\nfn documented() {}\n",
        ),
    ] {
        let source = format!("{}\n{snippet}", valid_lane_source());
        let Err(error) = check_raw_distance_semantic_contract(
            &[("ladybug.rs", source.as_str())],
            valid_traits_source(),
        ) else {
            panic!("{label} must fail recall contract");
        };
        assert!(
            error.contains("LIKE"),
            "{label}: error must name LIKE regression: {error}"
        );
    }

    for (label, snippet) in [
        (
            "cfg(test) before executable attribute",
            "#[cfg(test)]\n#[tracing::instrument(fields(q = \"AND m.content LIKE '{}'\"))]\nfn real_test() {}\n",
        ),
        (
            "plain doc literal",
            "#[doc = \"AND m.content LIKE '{}'\"]\nconst DOC: &str = \"\";\n",
        ),
    ] {
        let source = format!("{}\n{snippet}", valid_lane_source());
        check_raw_distance_semantic_contract(
            &[("ladybug.rs", source.as_str())],
            valid_traits_source(),
        )
        .unwrap_or_else(|error| panic!("{label} must pass recall contract: {error}"));
    }
}

#[test]
fn cfg_test_inline_const_and_async_move_blocks_preserve_following_statements_in_recall_guard() {
    for (label, snippet) in [
        (
            "inline const block before LIKE",
            "fn f() {\n    #[cfg(test)] const { () } let _ = \"AND m.content LIKE '{}'\";\n}\n",
        ),
        (
            "inline const block with semicolon before LIKE",
            "fn f() {\n    #[cfg(test)] const { () }; let _ = \"AND m.content LIKE '{}'\";\n}\n",
        ),
        (
            "inline const block before parenthesized LIKE",
            "fn f() {\n    #[cfg(test)] const { () } (\"AND m.content LIKE '{}'\");\n}\n",
        ),
        (
            "inline async move block before LIKE",
            "fn f() {\n    #[cfg(test)] async move { () } let _ = \"AND m.content LIKE '{}'\";\n}\n",
        ),
    ] {
        let source = format!("{}\n{snippet}", valid_lane_source());
        let Err(error) = check_raw_distance_semantic_contract(
            &[("ladybug.rs", source.as_str())],
            valid_traits_source(),
        ) else {
            panic!("{label}: recall contract must catch following LIKE regression");
        };
        assert!(
            error.contains("LIKE"),
            "{label}: error must name LIKE regression: {error}"
        );
    }

    for (label, snippet) in [
        (
            "inline const block method tail",
            "fn f() {\n    #[cfg(test)] const { \"AND m.content LIKE '{}'\" }.len(); pub fn keep() {}\n}\n",
        ),
        (
            "const item with brace initializer",
            "#[cfg(test)] const BAD: &str = { \"AND m.content LIKE '{}'\" }; pub fn keep() {}\n",
        ),
        (
            "const underscore item",
            "#[cfg(test)] const _: &str = { \"AND m.content LIKE '{}'\" }; pub fn keep() {}\n",
        ),
    ] {
        let source = format!("{}\n{snippet}", valid_lane_source());
        check_raw_distance_semantic_contract(
            &[("ladybug.rs", source.as_str())],
            valid_traits_source(),
        )
        .unwrap_or_else(|error| panic!("{label}: must pass recall contract: {error}"));
    }
}

#[test]
fn cfg_test_control_flow_condition_blocks_fail_closed_in_recall_guard() {
    for (label, snippet) in [
        ("if block condition", "#[cfg(test)] if { true } { () }"),
        (
            "if negated block condition",
            "#[cfg(test)] if !{ false } { () }",
        ),
        (
            "if rhs block condition",
            "#[cfg(test)] if a && { true } { () }",
        ),
        (
            "if const block condition",
            "#[cfg(test)] if const { true } { () }",
        ),
        (
            "if unsafe block condition",
            "#[cfg(test)] if unsafe { true } { () }",
        ),
        (
            "if labeled block condition",
            "#[cfg(test)] if 'a: { true } { () }",
        ),
        (
            "if attr block condition",
            "#[cfg(test)] if #[allow(unused)] { true } { () }",
        ),
        (
            "if let struct pattern",
            "#[cfg(test)] if let Foo { a } = x { () }",
        ),
        (
            "if let block rhs",
            "#[cfg(test)] if let Some(x) = { opt } { () }",
        ),
        (
            "while block condition",
            "#[cfg(test)] while { true } { () }",
        ),
        (
            "match block scrutinee",
            "#[cfg(test)] match { x } { _ => () }",
        ),
        (
            "match closure return arrow",
            "#[cfg(test)] match |x: i32| -> i32 { x } { _ => () }",
        ),
        (
            "for block iterator",
            "#[cfg(test)] for x in { items } { () }",
        ),
        (
            "for struct pattern",
            "#[cfg(test)] for Foo { a } in items { () }",
        ),
        (
            "else if block condition",
            "#[cfg(test)] if false {} else if { true } { () }",
        ),
    ] {
        let source = format!("{}\nfn f() {{\n    {snippet}\n}}\n", valid_lane_source());
        let Err(error) = production_tokens_from_modules(&[("ladybug.rs", source.as_str())]) else {
            panic!("{label}: production_tokens_from_modules must fail closed");
        };
        assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "{label}: error must name cfg(test): {error}"
        );
        let Err(error) = check_raw_distance_semantic_contract(
            &[("ladybug.rs", source.as_str())],
            valid_traits_source(),
        ) else {
            panic!("{label}: recall contract must fail closed");
        };
        assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "{label}: recall error must name cfg(test): {error}"
        );
    }

    let following_block = format!(
        "{}\nfn f() {{\n    #[cfg(test)] if true {{ () }} {{ let _ = \"AND m.content LIKE '{{}}'\"; }}\n}}\n",
        valid_lane_source()
    );
    let Err(error) = check_raw_distance_semantic_contract(
        &[("ladybug.rs", following_block.as_str())],
        valid_traits_source(),
    ) else {
        panic!("following production block after if true must be preserved and rejected");
    };
    assert!(
        error.contains("LIKE"),
        "error must name LIKE regression: {error}"
    );

    for (label, snippet) in [
        (
            "if let range pattern and turbofish const block",
            "fn f() {\n    #[cfg(test)] if let 1..=3 = x { () } else if foo::<{ 1 }>() { () } else { () } pub fn keep() {}\n}\n",
        ),
        (
            "if cast with static lifetime",
            "fn f() {\n    #[cfg(test)] if x as &'static str == \"\" { () } pub fn keep() {}\n}\n",
        ),
        (
            "if raw match identifier",
            "fn f() {\n    #[cfg(test)] if r#match { () } pub fn keep() {}\n}\n",
        ),
    ] {
        let source = format!("{}\n{snippet}", valid_lane_source());
        check_raw_distance_semantic_contract(
            &[("ladybug.rs", source.as_str())],
            valid_traits_source(),
        )
        .unwrap_or_else(|error| panic!("{label}: must pass recall contract: {error}"));
    }
}

#[test]
fn cfg_test_match_arm_boundaries_fail_closed_in_recall_guard() {
    for (label, snippet) in [
        (
            "exact block-bodied match arm repro",
            "match value { #[cfg(test)] None => {} _ => { let _ = \"AND m.content LIKE '{}'\"; } }",
        ),
        (
            "guarded match arm",
            "match value { #[cfg(test)] Some(x) if x > 0 => {} _ => { let _ = \"AND m.content LIKE '{}'\"; } }",
        ),
        (
            "leading or-pattern match arm",
            "match value { #[cfg(test)] | None | Some(_) => {} _ => { let _ = \"AND m.content LIKE '{}'\"; } }",
        ),
        (
            "inline const block pattern arm",
            "match value { #[cfg(test)] const { 1 } => {} _ => { let _ = \"AND m.content LIKE '{}'\"; } }",
        ),
        (
            "inline const block or-pattern arm",
            "match value { #[cfg(test)] const { 1 } | const { 2 } => {} _ => { let _ = \"AND m.content LIKE '{}'\"; } }",
        ),
        (
            "inline const block guarded arm",
            "match value { #[cfg(test)] const { 1 } if flag => {} _ => { let _ = \"AND m.content LIKE '{}'\"; } }",
        ),
        (
            "inline const block range arm",
            "match value { #[cfg(test)] const { 1 }..=const { 2 } => {} _ => { let _ = \"AND m.content LIKE '{}'\"; } }",
        ),
        (
            "brace macro pattern arm",
            "match value { #[cfg(test)] pat_mac! {} => {} _ => { let _ = \"AND m.content LIKE '{}'\"; } }",
        ),
        (
            "brace macro guarded turbofish arm",
            "match value { #[cfg(test)] pat_mac! {} if foo::<u8, u16>() => { let _ = \"AND m.content LIKE '{}'\"; } _ => {} }",
        ),
        (
            "inline const block guarded turbofish arm",
            "match value { #[cfg(test)] const { 1 } if foo::<u8, u16>() => { let _ = \"AND m.content LIKE '{}'\"; } _ => {} }",
        ),
        (
            "brace macro guarded qualified path arm",
            "match value { #[cfg(test)] pat_mac! {} if <A<B, C> as Trait>::check() => { let _ = \"AND m.content LIKE '{}'\"; } _ => {} }",
        ),
        (
            "comma-terminated match arm",
            "match value { #[cfg(test)] None => 1, _ => { let _ = \"AND m.content LIKE '{}'\"; } }",
        ),
    ] {
        let source = format!("{}\nfn f() {{\n    {snippet}\n}}\n", valid_lane_source());
        let tokens = lex_rust(&source).expect("fixture lexes");
        for strip_opaque_macros in [true, false] {
            let projection = if strip_opaque_macros {
                "positive"
            } else {
                "negative"
            };
            let Err(error) = strip_cfg_test_modules_with_macro_mode(&tokens, strip_opaque_macros)
            else {
                panic!("{label} ({projection}): match arm must fail closed");
            };
            assert!(
                error.to_ascii_lowercase().contains("cfg(test)"),
                "{label} ({projection}): error must name cfg(test): {error}"
            );
        }
        let Err(error) = check_raw_distance_semantic_contract(
            &[("ladybug.rs", source.as_str())],
            valid_traits_source(),
        ) else {
            panic!("{label}: recall contract must fail closed");
        };
        assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "{label}: recall error must name cfg(test): {error}"
        );
    }

    for (label, snippet) in [
        (
            "non-test match arm control",
            "fn f() { match value { #[cfg(not(test))] None => {} _ => { let _ = \"AND m.content LIKE '{}'\"; } } }",
        ),
        (
            "direct control",
            "fn f() { match value { None => {} _ => { let _ = \"AND m.content LIKE '{}'\"; } } }",
        ),
        (
            "nested block control",
            "fn f() { match value { None => { #[cfg(test)] if true {} let _ = \"AND m.content LIKE '{}'\"; } _ => {} } }",
        ),
        (
            "sequential if turbofish control",
            "fn f() { #[cfg(test)] if true {} if foo::<u8, u16>() { let _ = \"AND m.content LIKE '{}'\"; } }",
        ),
        (
            "sequential if comparison control",
            "fn f() { #[cfg(test)] if true {} if a < b { let _ = \"AND m.content LIKE '{}'\"; } }",
        ),
    ] {
        let source = format!("{}\n{snippet}\n", valid_lane_source());
        let Err(error) = check_raw_distance_semantic_contract(
            &[("ladybug.rs", source.as_str())],
            valid_traits_source(),
        ) else {
            panic!("{label}: recall contract must reject extra LIKE");
        };
        assert!(
            error.contains("LIKE"),
            "{label}: error must name LIKE regression: {error}"
        );
    }
}

#[test]
fn cfg_test_struct_field_comparisons_preserve_following_fields_in_recall_guard() {
    for (label, snippet) in [
        (
            "exact struct-field comparison repro",
            "fn f() { let _ = State { #[cfg(test)] test: 1 < 2, db: \"AND m.content LIKE '{}'\", active: 2 > 1 }; }",
        ),
        (
            "identifier struct-field comparison",
            "fn f() { let _ = State { #[cfg(test)] test: a < b, db: \"AND m.content LIKE '{}'\", active: c > d }; }",
        ),
        (
            "true literal control",
            "fn f() { let _ = State { #[cfg(test)] test: true, db: \"AND m.content LIKE '{}'\", active: 2 > 1 }; }",
        ),
        (
            "turbofish inside struct literal",
            "fn f() { let _ = State { #[cfg(test)] test: foo::<HashMap<u8, u16>>(), db: \"AND m.content LIKE '{}'\" }; }",
        ),
        (
            "contextual union expression guard",
            "fn f() { if union { let _ = State { #[cfg(test)] test: 1 < 2, db: \"AND m.content LIKE '{}'\", active: 2 > 1 }; } }",
        ),
        (
            "nested struct const array literal",
            "struct Outer { arr: [u8; { let _ = State { #[cfg(test)] test: 1 < 2, db: \"AND m.content LIKE '{}'\", active: 2 > 1 }; 1 }], }",
        ),
        (
            "enum discriminant struct literal",
            "enum Outer { Disc = { let _ = State { #[cfg(test)] test: 1 < 2, db: \"AND m.content LIKE '{}'\", active: 2 > 1 }; 1 } }",
        ),
    ] {
        let source = format!("{}\n{snippet}\n", valid_lane_source());
        let tokens = lex_rust(&source).expect("fixture lexes");
        for strip_opaque_macros in [true, false] {
            let projection = if strip_opaque_macros {
                "positive"
            } else {
                "negative"
            };
            let (code, _) = strip_cfg_test_modules_with_macro_mode(&tokens, strip_opaque_macros)
                .unwrap_or_else(|error| panic!("{label} ({projection}): scan failed: {error}"));
            let rendered = code
                .iter()
                .map(|tok| tok.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                rendered.contains("db")
                    && rendered.contains("LIKE")
                    && !rendered.contains("1 < 2")
                    && !rendered.contains("a < b")
                    && !rendered.contains("HashMap"),
                "{label} ({projection}): expected test field stripped and db preserved, got: {rendered}"
            );
        }
        let Err(error) = check_raw_distance_semantic_contract(
            &[("ladybug.rs", source.as_str())],
            valid_traits_source(),
        ) else {
            panic!("{label}: recall contract must reject LIKE in preserved db field");
        };
        assert!(
            error.contains("LIKE"),
            "{label}: error must name LIKE regression: {error}"
        );
    }

    for (label, snippet) in [
        (
            "qualified path in struct field",
            "fn f() { let _ = State { #[cfg(test)] test: <HashMap<u8, u16> as Trait>::VALUE, db: \"AND m.content LIKE '{}'\" }; }",
        ),
        (
            "multi-arg closure in struct field",
            "fn f() { let _ = State { #[cfg(test)] test: |x, y| x + y, db: \"AND m.content LIKE '{}'\" }; }",
        ),
        (
            "closure return type in struct field",
            "fn f() { let _ = State { #[cfg(test)] test: |x| -> HashMap<u8, u16> { x }, db: \"AND m.content LIKE '{}'\" }; }",
        ),
        (
            "bit-shift in struct field",
            "fn f() { let _ = State { #[cfg(test)] test: a << 1, db: \"AND m.content LIKE '{}'\", active: b >> 1 }; }",
        ),
    ] {
        let source = format!("{}\n{snippet}\n", valid_lane_source());
        let tokens = lex_rust(&source).expect("fixture lexes");
        for strip_opaque_macros in [true, false] {
            let projection = if strip_opaque_macros {
                "positive"
            } else {
                "negative"
            };
            let Err(error) = strip_cfg_test_modules_with_macro_mode(&tokens, strip_opaque_macros)
            else {
                panic!("{label} ({projection}): ambiguous struct field must fail closed");
            };
            assert!(
                error.to_ascii_lowercase().contains("cfg(test)"),
                "{label} ({projection}): error must name cfg(test): {error}"
            );
        }
        let Err(error) = check_raw_distance_semantic_contract(
            &[("ladybug.rs", source.as_str())],
            valid_traits_source(),
        ) else {
            panic!("{label}: recall contract must fail closed");
        };
        assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "{label}: recall error must name cfg(test): {error}"
        );
    }

    for (label, snippet, expected_preserved, forbidden) in [
        (
            "generic struct with where clause",
            "struct Holder<F> where F: Fn(u8) -> u8 { #[cfg(test)] field: HashMap<String, usize>, production: HashMap<u8, u16>, }",
            "production",
            &["String", "usize"][..],
        ),
        (
            "struct-like enum variant",
            "enum Holder { Variant { #[cfg(test)] field: HashMap<String, usize>, production: u8 } }",
            "production",
            &["HashMap", "String", "usize"][..],
        ),
        (
            "union declaration",
            "union Holder { #[cfg(test)] field: std::mem::ManuallyDrop<HashMap<String, usize>>, production: u8 }",
            "production",
            &["ManuallyDrop", "HashMap", "String", "usize"][..],
        ),
        (
            "fn parameter list",
            "fn helper(#[cfg(test)] field: HashMap<String, usize>, production: u8) {}",
            "production",
            &["HashMap", "String", "usize"][..],
        ),
        (
            "generic param with trait bound commas",
            "struct Holder<#[cfg(test)] T: Trait<AlphaArg, BetaArg>, U> { production: u8 }",
            "production",
            &["Trait", "AlphaArg", "BetaArg"][..],
        ),
        (
            "final generic param before closing angle",
            "struct Holder<U, #[cfg(test)] T: Trait<AlphaArg, BetaArg>> { production: u8 }",
            "production",
            &["Trait", "AlphaArg", "BetaArg"][..],
        ),
        (
            "generic param default type",
            "struct Holder<#[cfg(test)] T = DefaultType<AlphaArg, BetaArg>, U> { production: u8 }",
            "production",
            &["DefaultType", "AlphaArg", "BetaArg"][..],
        ),
        (
            "const generic param",
            "struct Holder<#[cfg(test)] const N: usize, U> { production: u8 }",
            "production",
            &["const", "usize"][..],
        ),
        (
            "impl header generic param",
            "impl<#[cfg(test)] T: Trait<AlphaArg, BetaArg>, U> Holder<U> { fn production(&self) {} }",
            "production",
            &["Trait", "AlphaArg", "BetaArg"][..],
        ),
        (
            "trait header generic param",
            "trait Bound<#[cfg(test)] T: Trait<AlphaArg, BetaArg>, U> { fn production(&self); }",
            "production",
            &["Trait", "AlphaArg", "BetaArg"][..],
        ),
        (
            "type alias generic param",
            "type Alias<#[cfg(test)] T: Trait<AlphaArg, BetaArg>, U> = Production<U>;",
            "Production",
            &["Trait", "AlphaArg", "BetaArg"][..],
        ),
    ] {
        let tokens = lex_rust(snippet).expect("type-decl control lexes");
        for strip_opaque_macros in [true, false] {
            let projection = if strip_opaque_macros {
                "positive"
            } else {
                "negative"
            };
            let (code, _) = strip_cfg_test_modules_with_macro_mode(&tokens, strip_opaque_macros)
                .unwrap_or_else(|error| panic!("{label} ({projection}): scan failed: {error}"));
            let rendered = code
                .iter()
                .map(|tok| tok.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                rendered.contains(expected_preserved),
                "{label} ({projection}): expected {expected_preserved:?} preserved, got: {rendered}"
            );
            for needle in forbidden {
                assert!(
                    !rendered.contains(needle),
                    "{label} ({projection}): leaked test token {needle:?}: {rendered}"
                );
            }
        }
    }

    let combined = format!(
        "{}\nfn helper<#[cfg(test)] T: Trait<AlphaArg, BetaArg>, U>(#[cfg(test)] field: HashMap<String, usize>, production: U) {{ let _ = State {{ #[cfg(test)] test: 1 < 2, db: \"AND m.content LIKE '{{}}'\", active: 2 > 1 }}; }}\n",
        valid_lane_source()
    );
    let combined_tokens = lex_rust(&combined).expect("combined fixture lexes");
    for strip_opaque_macros in [true, false] {
        let projection = if strip_opaque_macros {
            "positive"
        } else {
            "negative"
        };
        let (code, _) =
            strip_cfg_test_modules_with_macro_mode(&combined_tokens, strip_opaque_macros)
                .unwrap_or_else(|error| panic!("combined ({projection}): scan failed: {error}"));
        let rendered = code
            .iter()
            .map(|tok| tok.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            rendered.contains("production")
                && rendered.contains("db")
                && rendered.contains("LIKE")
                && !rendered.contains("Trait")
                && !rendered.contains("AlphaArg")
                && !rendered.contains("BetaArg")
                && !rendered.contains("HashMap")
                && !rendered.contains("1 < 2"),
            "combined ({projection}): unexpected projection: {rendered}"
        );
    }
    let Err(error) = check_raw_distance_semantic_contract(
        &[("ladybug.rs", combined.as_str())],
        valid_traits_source(),
    ) else {
        panic!("combined fixture must reject LIKE in preserved db field");
    };
    assert!(
        error.contains("LIKE"),
        "combined fixture error must name LIKE regression: {error}"
    );
}

#[test]
fn cfg_test_mutually_exclusive_module_declarations_retain_production_children() {
    let valid_lane = valid_lane_source();
    let bad_child = "pub fn bad() -> &'static str { \"AND m.content LIKE '{}'\" }\n";
    let clean_child = "pub fn ok() {}\n";

    for (label, decls, child_rel) in [
        (
            "not(test) then test",
            "#[cfg(not(test))] mod shared;\n#[cfg(test)] pub mod shared;\n",
            "ladybug/shared.rs",
        ),
        (
            "test then not(test)",
            "#[cfg(test)] pub mod shared;\n#[cfg(not(test))] mod shared;\n",
            "ladybug/shared.rs",
        ),
        (
            "raw not(test) then plain test",
            "#[cfg(not(test))] mod r#shared;\n#[cfg(test)] pub mod shared;\n",
            "ladybug/shared.rs",
        ),
        (
            "plain not(test) then raw test",
            "#[cfg(not(test))] mod shared;\n#[cfg(test)] pub mod r#shared;\n",
            "ladybug/shared.rs",
        ),
        (
            "nested inline mutually exclusive",
            "mod inner {\n    #[cfg(not(test))] mod shared;\n    #[cfg(test)] pub mod shared;\n}\n",
            "ladybug/inner/shared.rs",
        ),
    ] {
        let root_src = format!("{valid_lane}\n{decls}");
        let bad_sources = [("ladybug.rs", root_src.as_str()), (child_rel, bad_child)];
        let Err(error) = check_raw_distance_semantic_contract(&bad_sources, valid_traits_source())
        else {
            panic!("{label}: surviving production declaration must keep {child_rel}");
        };
        assert!(
            error.contains("LIKE"),
            "{label}: expected LIKE regression error, got: {error}"
        );
        for strip_opaque_macros in [true, false] {
            let projection = if strip_opaque_macros {
                "positive"
            } else {
                "negative"
            };
            let retained =
                production_tokens_from_modules_with_macro_mode(&bad_sources, strip_opaque_macros)
                    .unwrap_or_else(|error| panic!("{label} ({projection}): scan failed: {error}"));
            assert!(
                retained.iter().any(|(rel, _)| rel == child_rel),
                "{label} ({projection}): {child_rel} must be retained"
            );
        }

        let clean_sources = [("ladybug.rs", root_src.as_str()), (child_rel, clean_child)];
        check_raw_distance_semantic_contract(&clean_sources, valid_traits_source())
            .unwrap_or_else(|error| panic!("{label}: clean control must pass: {error}"));
        for strip_opaque_macros in [true, false] {
            let projection = if strip_opaque_macros {
                "positive"
            } else {
                "negative"
            };
            let retained =
                production_tokens_from_modules_with_macro_mode(&clean_sources, strip_opaque_macros)
                    .unwrap_or_else(|error| {
                        panic!("{label} ({projection}): clean scan failed: {error}")
                    });
            assert!(
                retained.iter().any(|(rel, _)| rel == child_rel),
                "{label} ({projection}): clean {child_rel} must be retained"
            );
        }
    }

    // Pure test-only declaration remains excluded.
    let test_only_root = format!("{valid_lane}\npub fn keep() {{}}\n#[cfg(test)] mod shared;\n");
    let test_only = [
        ("ladybug.rs", test_only_root.as_str()),
        ("ladybug/shared.rs", bad_child),
    ];
    check_raw_distance_semantic_contract(&test_only, valid_traits_source())
        .expect("test-only module must remain excluded from semantic contract");
    for strip_opaque_macros in [true, false] {
        let projection = if strip_opaque_macros {
            "positive"
        } else {
            "negative"
        };
        let retained =
            production_tokens_from_modules_with_macro_mode(&test_only, strip_opaque_macros)
                .unwrap_or_else(|error| panic!("test-only ({projection}): scan failed: {error}"));
        assert!(
            retained.iter().all(|(rel, _)| rel != "ladybug/shared.rs"),
            "test-only ({projection}): shared.rs must remain excluded"
        );
    }

    // Ambiguous inline/external overlap must fail closed in both projections.
    for (label, root_src) in [
        (
            "inline prod vs external test",
            "#[cfg(not(test))] mod shared { mod leaf; }\n#[cfg(test)] mod shared;\n",
        ),
        (
            "external prod vs inline test",
            "#[cfg(not(test))] mod shared;\n#[cfg(test)] mod shared { mod sub; }\n",
        ),
    ] {
        let sources = [("ladybug.rs", root_src), ("ladybug/shared.rs", clean_child)];
        for strip_opaque_macros in [true, false] {
            let projection = if strip_opaque_macros {
                "positive"
            } else {
                "negative"
            };
            let Err(error) =
                production_tokens_from_modules_with_macro_mode(&sources, strip_opaque_macros)
            else {
                panic!("{label} ({projection}): ambiguous module ownership must fail closed");
            };
            assert!(
                error.contains("ambiguous"),
                "{label} ({projection}): expected ambiguous error, got: {error}"
            );
        }
    }

    // Disjoint inline children retain prod_leaf and exclude test_leaf.
    let disjoint = [
        (
            "ladybug.rs",
            "#[cfg(not(test))] mod shared { mod prod_leaf; }\n#[cfg(test)] mod shared { mod test_leaf; }\n",
        ),
        ("ladybug/shared/prod_leaf.rs", clean_child),
        ("ladybug/shared/test_leaf.rs", bad_child),
    ];
    for strip_opaque_macros in [true, false] {
        let projection = if strip_opaque_macros {
            "positive"
        } else {
            "negative"
        };
        let retained =
            production_tokens_from_modules_with_macro_mode(&disjoint, strip_opaque_macros)
                .unwrap_or_else(|error| panic!("disjoint ({projection}): scan failed: {error}"));
        assert!(
            retained
                .iter()
                .any(|(rel, _)| rel == "ladybug/shared/prod_leaf.rs"),
            "disjoint ({projection}): prod_leaf.rs must be retained"
        );
        assert!(
            retained
                .iter()
                .all(|(rel, _)| rel != "ladybug/shared/test_leaf.rs"),
            "disjoint ({projection}): test_leaf.rs must be excluded"
        );
    }

    // Function-body mod statement must not spoof a module-level production declaration.
    let fn_spoof_root =
        format!("{valid_lane}\nfn f() {{ mod shared; }}\n#[cfg(test)] mod shared;\n");
    let fn_spoof = [
        ("ladybug.rs", fn_spoof_root.as_str()),
        ("ladybug/shared.rs", bad_child),
    ];
    check_raw_distance_semantic_contract(&fn_spoof, valid_traits_source())
        .expect("function-body mod must not retain #[cfg(test)] mod shared");
    for strip_opaque_macros in [true, false] {
        let projection = if strip_opaque_macros {
            "positive"
        } else {
            "negative"
        };
        let retained =
            production_tokens_from_modules_with_macro_mode(&fn_spoof, strip_opaque_macros)
                .unwrap_or_else(|error| panic!("fn-spoof ({projection}): scan failed: {error}"));
        assert!(
            retained.iter().all(|(rel, _)| rel != "ladybug/shared.rs"),
            "fn-spoof ({projection}): function-body mod must not retain #[cfg(test)] mod shared"
        );
    }
}

#[test]
fn cfg_test_type_position_macro_braces_are_stripped_with_item_body() {
    let bad_body = "{ let _ = \"AND m.content LIKE '{}'\"; }";
    let positive_cases = [
        (
            "exact-repro",
            format!("#[cfg(test)] fn helper() -> output_type!{{}} {bad_body}\n"),
        ),
        (
            "qualified-spaced",
            format!("#[cfg(test)] fn helper() -> ::foo::bar!  {{ usize }} {bad_body}\n"),
        ),
        (
            "raw-ident-nested",
            format!("#[cfg(test)] fn helper() -> r#type! {{ nested {{}} }} {bad_body}\n"),
        ),
        (
            "where-clause-fn",
            format!("#[cfg(test)] fn helper<T>() where T: bound_macro!{{}} {bad_body}\n"),
        ),
        (
            "struct-where-macro",
            "#[cfg(test)] struct S where T: bound!{} { leaked_tok: i32 }\n".to_string(),
        ),
        (
            "impl-trait-and-target-macro",
            format!("#[cfg(test)] impl trait_macro!{{}} for target_macro!{{}} {bad_body}\n"),
        ),
        (
            "bodyless-semi",
            "#[cfg(test)] fn helper() -> output_type!{};\n".to_string(),
        ),
        (
            "rust2021-gen-macro",
            format!("#[cfg(test)] fn helper() -> gen!{{}} {bad_body}\n"),
        ),
    ];
    for (label, gated_item) in positive_cases {
        let src = format!(
            "{}\n{gated_item}pub fn prod_marker() {{}}\n",
            valid_lane_source()
        );
        let sources = [("ladybug.rs", src.as_str())];
        for strip_opaque_macros in [true, false] {
            let projection = if strip_opaque_macros {
                "positive"
            } else {
                "negative"
            };
            let retained =
                production_tokens_from_modules_with_macro_mode(&sources, strip_opaque_macros)
                    .unwrap_or_else(|error| panic!("{label} ({projection}): scan failed: {error}"));
            let rendered = retained[0]
                .1
                .iter()
                .map(|tok| tok.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                rendered.contains("prod_marker"),
                "{label} ({projection}): prod_marker must survive: {rendered}"
            );
            assert!(
                !rendered.contains("LIKE") && !rendered.contains("leaked_tok"),
                "{label} ({projection}): leaked test body token: {rendered}"
            );
        }
        check_raw_distance_semantic_contract(&sources, valid_traits_source()).unwrap_or_else(
            |error| panic!("{label}: stripped #[cfg(test)] body must not trip contract: {error}"),
        );
    }

    let control_cases = [
        (
            "never-fn",
            "#[cfg(test)] fn diverger() -> ! { let leaked_tok = 1; panic!() }\n",
        ),
        (
            "ref-never-fn",
            "#[cfg(test)] fn ref_diverger<'a>() -> &'a ! { let leaked_tok = 1; panic!() }\n",
        ),
        (
            "static-ref-never-fn",
            "#[cfg(test)] fn static_ref_diverger() -> &'static ! { let leaked_tok = 1; panic!() }\n",
        ),
        (
            "impl-trait-for-never",
            "#[cfg(test)] impl Trait for ! { fn f() { let leaked_tok = 1; } }\n",
        ),
        (
            "impl-never",
            "#[cfg(test)] impl ! { fn f() { let leaked_tok = 1; } }\n",
        ),
        (
            "paren-macro-ret",
            "#[cfg(test)] fn paren_macro() -> output_type!() { let leaked_tok = 1; }\n",
        ),
        (
            "bracket-macro-ret",
            "#[cfg(test)] fn bracket_macro() -> output_type![] { let leaked_tok = 1; }\n",
        ),
        (
            "macro-rules",
            "#[cfg(test)] macro_rules! m { () => { let leaked_tok = 1; } }\n",
        ),
    ];
    for (label, gated_item) in control_cases {
        let src = format!("{gated_item}pub fn prod_marker() {{}}\n");
        let sources = [("ladybug.rs", src.as_str())];
        for strip_opaque_macros in [true, false] {
            let projection = if strip_opaque_macros {
                "positive"
            } else {
                "negative"
            };
            let retained =
                production_tokens_from_modules_with_macro_mode(&sources, strip_opaque_macros)
                    .unwrap_or_else(|error| panic!("{label} ({projection}): scan failed: {error}"));
            let rendered = retained[0]
                .1
                .iter()
                .map(|tok| tok.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                rendered.contains("prod_marker"),
                "{label} ({projection}): following prod_marker was swallowed: {rendered}"
            );
            assert!(
                !rendered.contains("leaked_tok"),
                "{label} ({projection}): leaked test body token: {rendered}"
            );
        }
    }

    let truncated = [(
        "ladybug.rs",
        "pub fn keep() {}\n#[cfg(test)] fn helper() -> output_type!{}",
    )];
    for strip_opaque_macros in [true, false] {
        let projection = if strip_opaque_macros {
            "positive"
        } else {
            "negative"
        };
        let Err(error) =
            production_tokens_from_modules_with_macro_mode(&truncated, strip_opaque_macros)
        else {
            panic!("{projection}: bodyless macro-return fn at EOF must fail closed");
        };
        assert!(
            error.contains("malformed"),
            "{projection}: expected malformed error, got: {error}"
        );
    }
}
