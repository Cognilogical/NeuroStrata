//! R12: Recall completeness + exact-identifier lane verification.
//!
//! Behavioral contract: the source files, trait definitions, and store
//! implementations that support the exact-identifier lane must exist and carry
//! the named interfaces. This file verifies those sources exist at the
//! declared paths, that the interfaces are *declared* (not merely mentioned in
//! a doc comment), and that `LadybugStore` actually overrides the empty trait
//! defaults (no runtime test execution needed).

use std::path::{Path, PathBuf};

/// The LadybugStore source must exist and contain the contract names.
#[test]
fn exact_identifier_source_paths_exist() {
    let paths = [
        "src/store/ladybug.rs",
        "src/traits.rs",
        "tests/raw_distance_contract.rs",
    ];
    for p in paths {
        let path = Path::new(p);
        let meta = std::fs::symlink_metadata(path)
            .unwrap_or_else(|e| panic!("Source file must exist: {p}: {e}"));
        assert!(
            !meta.file_type().is_symlink(),
            "Source file must not be a symlink: {p}"
        );
        assert!(meta.is_file(), "Source path must be a regular file: {p}");
    }
}

/// The trait source must *declare* the contract interfaces. A doc-comment
/// mention is not enough: the declaration itself (`fn <name>` / `pub struct
/// <name>`) must be present, so a removed or renamed method cannot pass by
/// leaving its name behind in a comment.
fn check_trait_declarations(traits_text: &str) -> Result<(), String> {
    let tokens = lex_rust(traits_text)?;
    let (code, _) = strip_cfg_test_modules(&tokens)?;
    // Method declarations. The `fn` token rules out doc-comment mentions and
    // string literals; comments are stripped by the lexer.
    for name in ["nearest_by_raw_distance", "find_active_exact_content"] {
        if !tokens_contain_trait_method_declaration(&code, "VectorStore", name) {
            return Err(format!("traits.rs must declare: fn {name}"));
        }
    }

    // Type declarations. The `pub struct` tokens rule out bare-name mentions.
    for name in [
        "RawDistanceQuery",
        "RawDistanceCandidate",
        "ExactContentCandidate",
    ] {
        if !tokens_contain_top_level_pub_struct(&code, name) {
            return Err(format!("traits.rs must declare: pub struct {name}"));
        }
    }
    Ok(())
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
fn trait_source_declares_contract_names() {
    let traits_text = std::fs::read_to_string("src/traits.rs").expect("traits.rs readable");
    check_trait_declarations(&traits_text).unwrap_or_else(|error| panic!("{error}"));
}

fn valid_traits_fixture() -> &'static str {
    "pub trait VectorStore {\n\
         fn nearest_by_raw_distance();\n\
         fn find_active_exact_content();\n\
     }\n\
     pub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\n\
     pub struct ExactContentCandidate;\n"
}

#[test]
fn trait_declarations_reject_comment_and_string_mentions() {
    check_trait_declarations(valid_traits_fixture()).expect("control fixture must pass");

    let declarations = [
        (
            "fn nearest_by_raw_distance();",
            "fn nearest_by_raw_distance() {}",
            "fn nearest_by_raw_distance",
        ),
        (
            "fn find_active_exact_content();",
            "fn find_active_exact_content() {}",
            "fn find_active_exact_content",
        ),
        (
            "pub struct RawDistanceQuery;",
            "pub struct RawDistanceQuery;",
            "pub struct RawDistanceQuery",
        ),
        (
            "pub struct RawDistanceCandidate;",
            "pub struct RawDistanceCandidate;",
            "pub struct RawDistanceCandidate",
        ),
        (
            "pub struct ExactContentCandidate;",
            "pub struct ExactContentCandidate;",
            "pub struct ExactContentCandidate",
        ),
    ];
    for (decl_line, item_decl, expected_decl) in declarations {
        let production = valid_traits_fixture().replace(decl_line, "");
        assert_ne!(
            production,
            *valid_traits_fixture(),
            "fixture must remove {decl_line}"
        );
        let cases = [
            ("line comment", format!("// {decl_line}")),
            ("block comment", format!("/* {decl_line} */")),
            (
                "string literal",
                format!("const FAKE: &str = \"{decl_line}\";"),
            ),
            ("cfg(test) item", format!("#[cfg(test)] {item_decl}")),
            (
                "cfg(test) module",
                format!("#[cfg(test)] mod tests {{ {item_decl} }}"),
            ),
            (
                "cfg(test) macro invocation",
                format!("#[cfg(test)] tokio::task_local! {{ static FAKE: () = {item_decl}; }}"),
            ),
            (
                "cfg(test) attributed let",
                format!("#[cfg(test)] let _ = {item_decl};"),
            ),
        ];
        for (label, extra) in cases {
            let fixture = format!("{production}\n{extra}\n");
            let error = check_trait_declarations(&fixture).expect_err(
                "declaration present only in a comment, string, or test-only item must fail",
            );
            let expected = format!("traits.rs must declare: {expected_decl}");
            assert!(
                error.contains(&expected),
                "{expected_decl} via {label}: expected {expected:?}, got: {error}"
            );
        }
    }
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

/// Reads the active Ladybug module tree: the root `ladybug.rs` plus every
/// regular `.rs` file beneath the sibling `ladybug/` directory recursively.
/// Symlinks are never followed.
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

fn repo_ladybug_module_sources() -> Vec<(String, String)> {
    let root_file = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/store/ladybug.rs");
    read_module_tree(&root_file).expect("Ladybug module tree is readable")
}

fn as_sources(modules: &[(String, String)]) -> Vec<(&str, &str)> {
    modules
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect()
}

fn write_temp_tree(label: &str, files: &[(&str, &str)]) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "ns-ladybug-guard-{}-{}-{}",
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
                )?;
                module_path.pop();
                out.push(tokens[close - 1].clone());
                i = close;
                continue;
            }
        }
        if let Some(def_end) = skip_production_macro_rules_definition(tokens, i)? {
            i = def_end;
            continue;
        }
        if let Some((macro_end, segments)) = production_macro_invocation_end(tokens, i)? {
            if !is_validated_macro_path(&segments) {
                i = macro_end;
                continue;
            } else {
                // Allowlisted macro invocation: preserve invocation tokens verbatim
                // in both projections instead of descending into argument tokens that
                // may contain #[cfg(test)] misinterpreted as real cfg attributes.
                out.extend_from_slice(&tokens[i..macro_end]);
                i = macro_end;
                continue;
            }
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

#[allow(clippy::type_complexity)]
fn strip_cfg_test_modules_with_prod_external(
    tokens: &[Tok],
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
    )?;
    let external = resolve_test_only_external_modules(external, &prod_external, &prod_inline)?;
    Ok((out, external, prod_external))
}

fn strip_cfg_test_modules(tokens: &[Tok]) -> Result<(Vec<Tok>, Vec<String>), String> {
    let (out, external, _prod_external) = strip_cfg_test_modules_with_prod_external(tokens)?;
    Ok((out, external))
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
        let (code, external, prod_external) = strip_cfg_test_modules_with_prod_external(&tokens)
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

fn impl_override_block(tokens: &[Tok]) -> Option<Vec<Tok>> {
    for i in 0..tokens.len() {
        if tokens_ident_is(tokens, i, "impl")
            && tokens_ident_is(tokens, i + 1, "VectorStore")
            && tokens_ident_is(tokens, i + 2, "for")
            && tokens_ident_is(tokens, i + 3, "LadybugStore")
        {
            let mut j = i + 4;
            while j < tokens.len() {
                if tokens_is(tokens, j, "{") {
                    let end = matching_delim_end(tokens, j, "{", "}")?;
                    return Some(tokens[j + 1..end - 1].to_vec());
                }
                if tokens_is(tokens, j, ";") {
                    break;
                }
                j += 1;
            }
        }
    }
    None
}

fn fn_names_in_impl_block(block: &[Tok]) -> Vec<String> {
    let mut names = Vec::new();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < block.len() {
        if block[i].kind == TokKind::Punct {
            if block[i].text == "{" {
                depth += 1;
                i += 1;
                continue;
            }
            if block[i].text == "}" {
                depth = depth.saturating_sub(1);
                i += 1;
                continue;
            }
        }
        if depth == 0 && tokens_ident_is(block, i, "fn") {
            if let Some(next) = block.get(i + 1) {
                if next.kind == TokKind::Ident {
                    names.push(next.text.clone());
                    i += 2;
                    continue;
                }
            }
        }
        i += 1;
    }
    names
}

fn check_contract_overrides(sources: &[(&str, &str)]) -> Result<(), String> {
    let production = production_tokens_from_modules(sources)?;
    let mut block = None;
    for (_, tokens) in &production {
        if let Some(found) = impl_override_block(tokens) {
            block = Some(found);
            break;
        }
    }
    let block = block.ok_or_else(|| {
        "LadybugStore must implement VectorStore (impl VectorStore for LadybugStore missing from module tree)"
            .to_string()
    })?;
    let names = fn_names_in_impl_block(&block);
    for name in ["nearest_by_raw_distance", "find_active_exact_content"] {
        if !names.iter().any(|found| found == name) {
            return Err(format!(
                "LadybugStore::impl VectorStore must override: fn {}",
                name
            ));
        }
    }
    Ok(())
}

/// `LadybugStore` must override the empty trait defaults, or the raw-distance
/// and exact-content recall candidates silently disappear while this contract
/// still passes. Assert both overrides live inside its `impl VectorStore`
/// block, wherever that block lives in the module tree.
#[test]
fn ladybug_store_overrides_contract_methods() {
    let modules = repo_ladybug_module_sources();
    let sources = as_sources(&modules);
    check_contract_overrides(&sources).expect("LadybugStore must implement VectorStore");
}

#[test]
fn comment_only_or_string_only_impl_is_not_evidence() {
    let cases = [
        (
            "line comments",
            "pub struct LadybugStore;\n// impl VectorStore for LadybugStore {\n//     async fn nearest_by_raw_distance(&self) {}\n//     async fn find_active_exact_content(&self) {}\n// }\n",
        ),
        (
            "doc comments",
            "pub struct LadybugStore;\n/// impl VectorStore for LadybugStore {\n/// async fn nearest_by_raw_distance(&self) {}\n/// async fn find_active_exact_content(&self) {}\n",
        ),
        (
            "block comment",
            "pub struct LadybugStore;\n/* impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n} */\n",
        ),
        (
            "string literal",
            "pub struct LadybugStore;\nconst FAKE: &str = \"impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} }\";\n",
        ),
        (
            "cfg(test) impl item",
            "pub struct LadybugStore;\n#[cfg(test)] impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} }\n",
        ),
        (
            "cfg(test) macro invocation",
            "pub struct LadybugStore;\n#[cfg(test)] tokio::task_local! { static FAKE: () = impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} }; }\n",
        ),
    ];
    for (label, source) in cases {
        let sources = [("ladybug.rs", source)];
        let error = check_contract_overrides(&sources)
            .expect_err("comment/string/test-only impl must not satisfy the contract");
        assert!(
            error.contains("impl VectorStore for LadybugStore"),
            "{label}: error must say the impl is missing: {error}"
        );
    }
}

#[test]
fn comment_only_method_inside_impl_is_not_an_override() {
    let cases = [
        (
            "nearest_by_raw_distance",
            "find_active_exact_content",
            [
                (
                    "line comment",
                    "    // async fn nearest_by_raw_distance(&self) {}\n",
                ),
                (
                    "block comment",
                    "    /* async fn nearest_by_raw_distance(&self) {} */\n",
                ),
                (
                    "string literal",
                    "    const FAKE: &str = \"async fn nearest_by_raw_distance(&self) {}\";\n",
                ),
                (
                    "cfg(test) method",
                    "    #[cfg(test)]\n    async fn nearest_by_raw_distance(&self) {}\n",
                ),
                (
                    "cfg(test) macro invocation",
                    "    #[cfg(test)]\n    tokio::task_local! { static FAKE: () = async fn nearest_by_raw_distance(&self) {}; }\n",
                ),
            ],
        ),
        (
            "find_active_exact_content",
            "nearest_by_raw_distance",
            [
                (
                    "line comment",
                    "    // async fn find_active_exact_content(&self) {}\n",
                ),
                (
                    "block comment",
                    "    /* async fn find_active_exact_content(&self) {} */\n",
                ),
                (
                    "string literal",
                    "    const FAKE: &str = \"async fn find_active_exact_content(&self) {}\";\n",
                ),
                (
                    "cfg(test) method",
                    "    #[cfg(test)]\n    async fn find_active_exact_content(&self) {}\n",
                ),
                (
                    "cfg(test) macro invocation",
                    "    #[cfg(test)]\n    tokio::task_local! { static FAKE: () = async fn find_active_exact_content(&self) {}; }\n",
                ),
            ],
        ),
    ];
    for (missing, present, variants) in cases {
        let present_line = format!("    async fn {present}(&self) {{}}\n");
        for (label, fragment) in variants {
            let source =
                format!("impl VectorStore for LadybugStore {{\n{present_line}{fragment}}}\n");
            let sources = [("ladybug.rs", source.as_str())];
            let error = check_contract_overrides(&sources).expect_err(
                "comment/string/test-only method inside a real impl must not count as an override",
            );
            let expected = format!("LadybugStore::impl VectorStore must override: fn {missing}");
            assert!(
                error.contains(&expected),
                "{missing} via {label}: expected {expected:?}, got: {error}"
            );
        }
    }
}

#[test]
fn test_only_impl_is_not_production_evidence() {
    let inline = "pub struct LadybugStore;\n#[cfg(test)]\nmod tests {\n    impl VectorStore for LadybugStore {\n        async fn nearest_by_raw_distance(&self) {}\n        async fn find_active_exact_content(&self) {}\n    }\n}\n";
    let sources = [("ladybug.rs", inline)];
    let error = check_contract_overrides(&sources)
        .expect_err("inline #[cfg(test)] impl must not satisfy the production contract");
    assert!(
        error.contains("impl VectorStore for LadybugStore"),
        "error must say the production impl is missing: {error}"
    );

    let impl_text = "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n";
    let path_only = [
        (
            "ladybug.rs",
            "pub struct LadybugStore;\n#[cfg(test)]\nmod tests { mod vector_store; }\n",
        ),
        ("ladybug/tests/vector_store.rs", impl_text),
    ];
    let error = check_contract_overrides(&path_only)
        .expect_err("an impl under a tests module path must not satisfy the contract");
    assert!(
        error.contains("impl VectorStore for LadybugStore"),
        "error must say the production impl is missing: {error}"
    );

    let external = [
        (
            "ladybug.rs",
            "pub struct LadybugStore;\n#[cfg(test)]\nmod tests;\n",
        ),
        ("ladybug/tests.rs", impl_text),
    ];
    let error = check_contract_overrides(&external).expect_err(
        "an externally declared #[cfg(test)] module impl must not satisfy the contract",
    );
    assert!(
        error.contains("impl VectorStore for LadybugStore"),
        "error must say the production impl is missing: {error}"
    );

    let no_production = [(
        "ladybug.rs",
        "#[cfg(test)]\nmod tests {\n    impl VectorStore for LadybugStore {\n        async fn nearest_by_raw_distance(&self) {}\n        async fn find_active_exact_content(&self) {}\n    }\n}\n",
    )];
    let error = check_contract_overrides(&no_production)
        .expect_err("a test-module-only tree must fail the non-empty production scan");
    assert!(
        error.contains("no production"),
        "error must say production sources are empty: {error}"
    );
}

#[test]
fn nested_external_cfg_test_module_does_not_supply_production_evidence() {
    let impl_text = "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n";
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
        let sources = [("ladybug.rs", root_source), (child_rel, impl_text)];
        let error = check_contract_overrides(&sources).expect_err(
            "a nested externally declared cfg(test) module impl must not satisfy the contract",
        );
        assert!(
            error.contains("impl VectorStore for LadybugStore"),
            "{label}: error must say the production impl is missing: {error}"
        );
    }
    let dir_sources = [
        (
            "ladybug.rs",
            "pub struct LadybugStore;\nmod inline {\n    #[cfg(test)]\n    mod fake;\n}\n",
        ),
        ("ladybug/inline/fake/nested.rs", impl_text),
    ];
    let error = check_contract_overrides(&dir_sources)
        .expect_err("a nested cfg(test) module directory must not satisfy the contract");
    assert!(
        error.contains("impl VectorStore for LadybugStore"),
        "error must say the production impl is missing: {error}"
    );

    let positive = [
        (
            "ladybug.rs",
            "pub struct LadybugStore;\nmod inline {\n    mod good;\n}\n",
        ),
        ("ladybug/inline/good.rs", impl_text),
    ];
    check_contract_overrides(&positive)
        .expect("impl in a real nested production module must satisfy the contract");
}

#[test]
fn cfg_test_inline_parent_subtree_is_excluded_by_raw_guard() {
    let impl_text = "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n";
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
        let sources = [("ladybug.rs", root_source), (child_rel, impl_text)];
        let error = check_contract_overrides(&sources).expect_err(
            "an external child inside a test-only inline module must not satisfy the contract",
        );
        assert!(
            error.contains("impl VectorStore for LadybugStore"),
            "{label}: error must say the production impl is missing: {error}"
        );
    }
}

#[test]
fn attributed_cfg_test_let_statements_do_not_supply_raw_guard_evidence() {
    let attributed_only = "pub struct LadybugStore;\nfn holder() {\n    #[cfg(test)]\n    let _ = impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} };\n}\n";
    let error = check_contract_overrides(&[("ladybug.rs", attributed_only)])
        .expect_err("an attributed cfg(test) let statement must not supply impl evidence");
    assert!(
        error.contains("impl VectorStore for LadybugStore"),
        "error must say the production impl is missing: {error}"
    );

    let production_statement = "pub struct LadybugStore;\nfn holder() {\n    #[cfg(not(test))]\n    let _ = 1;\n}\nimpl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n";
    check_contract_overrides(&[("ladybug.rs", production_statement)])
        .expect("a non-test attributed statement must stay production");
}

#[test]
fn attributed_cfg_test_expression_statements_do_not_supply_raw_guard_evidence() {
    let impl_body = "impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} }";
    let attribution_cases = [
        ("assignment", format!("x = {{ {impl_body} 0 }};")),
        ("punctuation", format!("&{{ {impl_body} 0 }};")),
    ];
    for (label, statement) in attribution_cases {
        let source = format!(
            "pub struct LadybugStore;\nfn holder() {{\n    #[cfg(test)]\n    {statement}\n}}\n"
        );
        let error = check_contract_overrides(&[("ladybug.rs", source.as_str())]).expect_err(
            &format!("{label}: attributed cfg(test) statement must not supply impl evidence"),
        );
        assert!(
            error.contains("impl VectorStore for LadybugStore"),
            "{label}: error must say the production impl is missing: {error}"
        );
    }

    for (label, source) in [
        (
            "literal",
            "pub fn keep() {}\n#[cfg(test)]\n\"FORBIDDEN_LITERAL\";\n",
        ),
        (
            "punctuation literal",
            "pub fn keep() {}\n#[cfg(test)]\n&\"FORBIDDEN_LITERAL\";\n",
        ),
        (
            "balanced-brace string condition",
            "pub fn keep() {}\n#[cfg(test)]\nif flag == \"{\" {\n} else if other == \"{}\" {\n    let _ = \"FORBIDDEN_LITERAL\";\n} else {\n}\n",
        ),
    ] {
        let tokens = lex_rust(source).unwrap_or_else(|error| panic!("{label}: must lex: {error}"));
        let (code, _) = strip_cfg_test_modules(&tokens)
            .unwrap_or_else(|error| panic!("{label}: statement must strip: {error}"));
        let text = code
            .iter()
            .map(|tok| tok.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !text.contains("FORBIDDEN_LITERAL"),
            "{label}: attributed cfg(test) statement must be stripped: {text}"
        );
    }

    let production = format!(
        "pub struct LadybugStore;\nfn holder() {{\n    #[cfg(not(test))]\n    x = {{ {impl_body} 0 }};\n}}\n"
    );
    check_contract_overrides(&[("ladybug.rs", production.as_str())])
        .expect("non-test attributed assignment must remain production evidence");
}

#[test]
fn attributed_cfg_test_generics_and_block_expressions_do_not_supply_raw_guard_evidence() {
    let impl_body = "impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} }";
    let generic_trait_field = "pub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\nstruct Holder {\n    #[cfg(test)]\n    field: HashMap<String, Vec<(fn nearest_by_raw_distance() -> usize, fn find_active_exact_content() -> usize)>>,\n}\n";
    let error = check_trait_declarations(generic_trait_field)
        .expect_err("a generic field comma must not leave trait declarations in production");
    assert!(
        error.contains("traits.rs must declare: fn nearest_by_raw_distance"),
        "error must say the trait declaration is missing: {error}"
    );
    let tokens = lex_rust(generic_trait_field).expect("generic field fixture lexes");
    let (code, _) = strip_cfg_test_modules(&tokens).expect("generic field fixture strips");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("nearest_by_raw_distance") && !text.contains("find_active_exact_content"),
        "generic field remainder leaked into production: {text}"
    );

    let turbofish = format!(
        "pub struct LadybugStore;\nfn holder() {{\n    #[cfg(test)]\n    x = foo::<Vec<HashMap<u8, u16>>, {{ {impl_body} 0 }}>();\n}}\n"
    );
    let error = check_contract_overrides(&[("ladybug.rs", turbofish.as_str())])
        .expect_err("a turbofish assignment must not leave impl evidence in production");
    assert!(
        error.contains("impl VectorStore for LadybugStore"),
        "error must say the production impl is missing: {error}"
    );

    let block_method = format!(
        "pub struct LadybugStore;\nfn holder() {{\n    #[cfg(test)]\n    {{}}.method({{ {impl_body} 0 }});\n}}\n"
    );
    let error = check_contract_overrides(&[("ladybug.rs", block_method.as_str())])
        .expect_err("a block-led method chain must not leave impl evidence in production");
    assert!(
        error.contains("impl VectorStore for LadybugStore"),
        "error must say the production impl is missing: {error}"
    );

    let block_operator = format!(
        "pub struct LadybugStore;\nfn holder() {{\n    #[cfg(test)]\n    {{ 0 }} + {{ {impl_body} 0 }};\n}}\n"
    );
    let error = check_contract_overrides(&[("ladybug.rs", block_operator.as_str())])
        .expect_err("a block-led operator chain must not leave impl evidence in production");
    assert!(
        error.contains("impl VectorStore for LadybugStore"),
        "error must say the production impl is missing: {error}"
    );

    let control_operator = format!(
        "pub struct LadybugStore;\nfn holder() {{\n    #[cfg(test)]\n    if flag {{ 0 }} else {{ 1 }} as usize + {{ {impl_body} 0 }};\n}}\n"
    );
    let error = check_contract_overrides(&[("ladybug.rs", control_operator.as_str())])
        .expect_err("a control-block operator chain must not leave impl evidence in production");
    assert!(
        error.contains("impl VectorStore for LadybugStore"),
        "error must say the production impl is missing: {error}"
    );

    for (label, source) in [
        (
            "block postfix chain",
            "pub fn keep() {}\n#[cfg(test)]\n{}.method(\"FORBIDDEN_LITERAL\").next();\n",
        ),
        (
            "block cast chain",
            "pub fn keep() {}\n#[cfg(test)]\n{ 0 } as usize + \"FORBIDDEN_LITERAL\";\n",
        ),
        (
            "control operator chain",
            "pub fn keep() {}\n#[cfg(test)]\nif flag { 0 } else { 1 } as usize + \"FORBIDDEN_LITERAL\";\n",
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
            !text.contains("FORBIDDEN_LITERAL"),
            "{label}: postfix/operator chain must be stripped: {text}"
        );
    }

    for (label, source) in [
        (
            "block-led missing terminator",
            "pub fn keep() {}\n#[cfg(test)]\n{}.method(\"FORBIDDEN_LITERAL\") let x = 1;\n",
        ),
        (
            "control missing terminator",
            "pub fn keep() {}\n#[cfg(test)]\nif flag { } + 1 let x = 1;\n",
        ),
        (
            "block-led EOF",
            "pub fn keep() {}\n#[cfg(test)]\n{}.method(\"FORBIDDEN_LITERAL\")\n",
        ),
    ] {
        let error = production_tokens_from_modules(&[("ladybug.rs", source)])
            .expect_err(&format!("{label}: missing terminator must fail closed"));
        assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "{label}: error must name cfg(test): {error}"
        );
    }

    let preserve = "struct Holder {\n    #[cfg(test)]\n    field: HashMap<String, usize>,\n    production: HashMap<u8, u16>,\n}\n";
    let tokens = lex_rust(preserve).expect("preserve fixture lexes");
    let (code, _) = strip_cfg_test_modules(&tokens).expect("preserve fixture strips");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("String") && !text.contains("usize"),
        "generic test field remainder leaked into production: {text}"
    );
    assert!(
        text.contains("production") && text.contains("u16"),
        "production generic field after test field must remain: {text}"
    );

    let non_test =
        "struct Holder {\n    #[cfg(not(test))]\n    field: HashMap<String, usize>,\n}\n";
    let tokens = lex_rust(non_test).expect("non-test fixture lexes");
    let (code, _) = strip_cfg_test_modules(&tokens).expect("non-test fixture strips");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        text.contains("HashMap") && text.contains("usize"),
        "non-test generic field must remain production: {text}"
    );
}

#[test]
fn attributed_cfg_test_generic_cast_statements_fail_closed_without_leaking_raw_guard_evidence() {
    let trait_needles = "(fn nearest_by_raw_distance(), fn find_active_exact_content())";
    for (label, expression) in [
        (
            "parenthesized cast",
            format!("(ptr) as *const HashMap<String, {trait_needles}>;"),
        ),
        (
            "reference cast",
            format!("&ptr as *const HashMap<String, {trait_needles}>;"),
        ),
        (
            "literal cast",
            format!("\"literal\" as *const HashMap<String, {trait_needles}>;"),
        ),
        (
            "call cast",
            format!("foo() as *const HashMap<String, {trait_needles}>;"),
        ),
        (
            "method cast",
            format!("ptr.method() as *const HashMap<String, {trait_needles}>;"),
        ),
        (
            "closure generic return",
            format!("|x| -> HashMap<String, {trait_needles}> {{ x }};"),
        ),
    ] {
        let source = format!(
            "pub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\nfn holder(ptr: usize) {{\n    #[cfg(test)]\n    {expression}\n}}\n"
        );
        match production_tokens_from_modules(&[("ladybug.rs", source.as_str())]) {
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
                    !text.contains("nearest_by_raw_distance")
                        && !text.contains("find_active_exact_content"),
                    "{label}: generic cast/expression body leaked into production: {text}"
                );
                let error = check_trait_declarations(&source)
                    .expect_err("generic cast type must not supply trait declarations");
                assert!(
                    error.contains("nearest_by_raw_distance")
                        || error.contains("find_active_exact_content"),
                    "{label}: error must name missing trait declaration: {error}"
                );
            }
        }
    }

    let non_test = "pub fn holder(ptr: usize) {\n    #[cfg(not(test))]\n    (ptr) as *const HashMap<String, usize>;\n}\n";
    let production = production_tokens_from_modules(&[("ladybug.rs", non_test)])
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
}

#[test]
fn attributed_cfg_test_macro_tail_expressions_do_not_supply_raw_guard_evidence() {
    let impl_body = "impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} }";
    for (label, expression) in [
        (
            "brace method chain",
            format!("mac! {{}}.method({{ {impl_body} 0 }});"),
        ),
        (
            "brace operator chain",
            format!("mac! {{}} + {{ {impl_body} 0 }};"),
        ),
        (
            "paren method chain",
            format!("mac!(1).method({{ {impl_body} 0 }});"),
        ),
        (
            "paren operator chain",
            format!("mac!(1) + {{ {impl_body} 0 }};"),
        ),
        (
            "bracket method chain",
            format!("mac![1].method({{ {impl_body} 0 }});"),
        ),
        (
            "bracket operator chain",
            format!("mac![1] + {{ {impl_body} 0 }};"),
        ),
    ] {
        let source = format!(
            "pub struct LadybugStore;\nfn holder() {{\n    #[cfg(test)]\n    {expression}\n}}\n"
        );
        match production_tokens_from_modules(&[("ladybug.rs", source.as_str())]) {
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
                    !text.contains("nearest_by_raw_distance")
                        && !text.contains("find_active_exact_content")
                        && !text.contains("impl VectorStore"),
                    "{label}: macro tail leaked into production: {text}"
                );
                let error = check_contract_overrides(&[("ladybug.rs", source.as_str())])
                    .expect_err("macro tail must not supply impl evidence");
                assert!(
                    error.contains("impl VectorStore for LadybugStore"),
                    "{label}: error must say the production impl is missing: {error}"
                );
            }
        }
    }

    for (label, source) in [
        (
            "brace method missing terminator",
            "pub fn keep() {}\n#[cfg(test)]\nmac! {}.method(\"FORBIDDEN_LITERAL\") let x = 1;\n",
        ),
        (
            "brace operator missing terminator",
            "pub fn keep() {}\n#[cfg(test)]\nmac! {} + \"FORBIDDEN_LITERAL\" let x = 1;\n",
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
                    !text.contains("FORBIDDEN_LITERAL"),
                    "{label}: macro tail leaked into production: {text}"
                );
            }
        }
    }

    let positive = "pub struct LadybugStore;\n#[cfg(test)]\ntokio::task_local! { static MAC_TAIL_A: i32; }\n#[cfg(test)]\nparen_mac!(MAC_TAIL_B);\n#[cfg(test)]\nbracket_mac![MAC_TAIL_C];\nimpl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} }\n";
    let production = production_tokens_from_modules(&[("ladybug.rs", positive)])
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
    check_contract_overrides(&[("ladybug.rs", positive)])
        .expect("production impl must remain after stripping valid macros");
}

#[test]
fn attributed_cfg_test_block_tails_stop_before_statement_starting_tokens() {
    let mut leaked = Vec::new();
    for (label, source) in [
        (
            "paren open",
            "fn f() { #[cfg(test)] if true {} (KEEP_EXPR); }",
        ),
        (
            "bracket open",
            "fn f() { #[cfg(test)] if true {} [KEEP_EXPR]; }",
        ),
        ("ref open", "fn f() { #[cfg(test)] if true {} &KEEP_EXPR; }"),
        (
            "double-ref open",
            "fn f() { #[cfg(test)] if true {} &&KEEP_EXPR; }",
        ),
        (
            "deref open",
            "fn f() { #[cfg(test)] if true {} *KEEP_EXPR; }",
        ),
        ("neg open", "fn f() { #[cfg(test)] if true {} -KEEP_EXPR; }"),
        (
            "closure open",
            "fn f() { #[cfg(test)] if true {} || KEEP_EXPR; }",
        ),
        (
            "closure-arg open",
            "fn f() { #[cfg(test)] if true {} |_| KEEP_EXPR; }",
        ),
        ("block open", "fn f() { #[cfg(test)] {} (KEEP_EXPR); }"),
        (
            "brace macro open",
            "fn f() { #[cfg(test)] decoy! {} (KEEP_EXPR); }",
        ),
    ] {
        let tokens = lex_rust(source).unwrap_or_else(|error| panic!("{label}: must lex: {error}"));
        match strip_cfg_test_modules(&tokens) {
            Ok((code, _)) => {
                let text = code
                    .iter()
                    .map(|tok| tok.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                if !text.contains("KEEP_EXPR") {
                    leaked.push(format!("{label}: KEEP_EXPR stripped: {text}"));
                }
            }
            Err(error) => leaked.push(format!("{label}: strip failed: {error}")),
        }
    }
    assert!(
        leaked.is_empty(),
        "statement-starting tails must remain in the stripped stream: {leaked:?}"
    );
    for (label, source) in [
        (
            "paren macro control",
            "fn f() { #[cfg(test)] decoy!()(DROP_EXPR); }",
        ),
        (
            "method chain control",
            "fn f() { #[cfg(test)] {}.method(DROP_EXPR); }",
        ),
    ] {
        let tokens = lex_rust(source).unwrap_or_else(|error| panic!("{label}: must lex: {error}"));
        let (code, _) = strip_cfg_test_modules(&tokens)
            .unwrap_or_else(|error| panic!("{label}: control must strip cleanly: {error}"));
        let text = code
            .iter()
            .map(|tok| tok.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !text.contains("DROP_EXPR"),
            "{label}: control must strip the test-only tail: {text}"
        );
    }
}

#[test]
fn attributed_cfg_test_preceding_attributes_do_not_leak_raw_guard_evidence() {
    let cases = [
        (
            "doc before cfg(test)",
            "#[doc = \"FORBIDDEN_ATTR_LITERAL\"]\n#[cfg(test)]\nconst FAKE: &str = \"test-only\";\n",
        ),
        (
            "allow and doc before cfg(test)",
            "#[allow(fn nearest_by_raw_distance, fn find_active_exact_content)]\n#[doc = \"FORBIDDEN_ATTR_LITERAL\"]\n#[cfg(test)]\nconst FAKE: &str = \"test-only\";\n",
        ),
    ];
    for (label, leaked_attribute) in cases {
        let source = format!(
            "pub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\n{leaked_attribute}"
        );
        let tokens = lex_rust(&source).unwrap_or_else(|error| panic!("{label}: must lex: {error}"));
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
                    !text.contains("FORBIDDEN_ATTR_LITERAL")
                        && !text.contains("nearest_by_raw_distance")
                        && !text.contains("find_active_exact_content")
                        && !text.contains("FAKE"),
                    "{label}: preceding attributes leaked from cfg(test) item: {text}"
                );
                let error = check_trait_declarations(&source)
                    .expect_err("preceding attributes must not satisfy trait declarations");
                assert!(
                    error.contains("nearest_by_raw_distance")
                        || error.contains("find_active_exact_content"),
                    "{label}: error must name the missing trait declaration: {error}"
                );
            }
        }
    }

    for (label, mixed) in [
        (
            "mixed non-test cfg before cfg(test)",
            "#[cfg(not(test))]\n#[cfg(test)]\nconst FAKE: &str = \"FORBIDDEN_ATTR_LITERAL\";\n",
        ),
        (
            "cfg_attr test mixed chain",
            "#[cfg_attr(test, doc = \"FORBIDDEN_ATTR_LITERAL\")]\nconst FAKE: &str = \"test-only\";\n",
        ),
    ] {
        let source = format!(
            "pub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\n{mixed}"
        );
        let tokens = lex_rust(&source).unwrap_or_else(|error| panic!("{label}: must lex: {error}"));
        match strip_cfg_test_modules(&tokens) {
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
                    !text.contains("FORBIDDEN_ATTR_LITERAL")
                        && !text.contains("cfg_attr")
                        && !text.contains("not ( test )"),
                    "{label}: mixed cfg chain leaked into production: {text}"
                );
            }
        }
    }

    let positive = "pub struct LadybugStore;\n#[doc = \"kept production attr\"]\n#[allow(dead_code)]\nimpl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n";
    let tokens = lex_rust(positive).expect("positive attribute fixture lexes");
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
        text.contains("impl VectorStore")
            && text.contains("nearest_by_raw_distance")
            && text.contains("find_active_exact_content"),
        "attributed production item body must remain evidence: {text}"
    );
    check_contract_overrides(&[("ladybug.rs", positive)])
        .expect("production impl with non-test attributes must remain evidence");

    let mixed_positive = "pub struct LadybugStore;\n#[cfg(not(test))]\n#[allow(dead_code)]\n#[doc = \"kept mixed attr\"]\nimpl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n";
    let tokens = lex_rust(mixed_positive).expect("mixed positive fixture lexes");
    let (code, _) = strip_cfg_test_modules(&tokens).expect("mixed positive fixture strips");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("kept mixed attr")
            && !text.contains("allow")
            && !text.contains("dead_code")
            && !text.contains("cfg"),
        "non-test mixed attribute chain must be stripped from production evidence: {text}"
    );
    assert!(
        text.contains("impl VectorStore")
            && text.contains("nearest_by_raw_distance")
            && text.contains("find_active_exact_content"),
        "attributed production item body must remain evidence: {text}"
    );
    check_contract_overrides(&[("ladybug.rs", mixed_positive)])
        .expect("production impl with non-test cfg chain must remain evidence");
}

#[test]
fn benign_non_test_cfg_attr_strips_attribute_and_retains_raw_guard_evidence() {
    let impl_body = "pub struct LadybugStore;\nimpl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n";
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
        let source = format!("{attr}{impl_body}");
        let tokens =
            lex_rust(&source).unwrap_or_else(|error| panic!("{label}: fixture must lex: {error}"));
        let (code, _) = strip_cfg_test_modules(&tokens).unwrap_or_else(|error| {
            panic!("{label}: benign non-test cfg_attr must strip: {error}")
        });
        let text = code
            .iter()
            .map(|tok| tok.text.as_str())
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
            text.contains("impl VectorStore")
                && text.contains("LadybugStore")
                && text.contains("nearest_by_raw_distance")
                && text.contains("find_active_exact_content"),
            "{label}: production impl after benign cfg_attr must remain evidence: {text}"
        );
        check_contract_overrides(&[("ladybug.rs", source.as_str())]).unwrap_or_else(|error| {
            panic!("{label}: production overrides must remain evidence: {error}")
        });
    }

    let inner_source = format!("#![cfg_attr(not(test), allow(dead_code))]\n{impl_body}");
    let tokens = lex_rust(&inner_source).expect("inner benign cfg_attr fixture lexes");
    let (code, _) =
        strip_cfg_test_modules(&tokens).expect("inner benign non-test cfg_attr must strip cleanly");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("cfg_attr")
            && !text.contains("allow")
            && !text.contains("dead_code")
            && !text.contains("# ! ["),
        "inner benign cfg_attr tokens leaked into production evidence: {text}"
    );
    assert!(
        text.contains("impl VectorStore")
            && text.contains("nearest_by_raw_distance")
            && text.contains("find_active_exact_content"),
        "production impl after inner benign cfg_attr must remain evidence: {text}"
    );
    check_contract_overrides(&[("ladybug.rs", inner_source.as_str())])
        .expect("production impl after inner benign cfg_attr must pass");

    let doc_needle = "pub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\n#[cfg_attr(not(test), doc = \"impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} }\")]\nconst DOC: &str = \"\";\n";
    let tokens = lex_rust(doc_needle).expect("cfg_attr doc needle fixture lexes");
    let (code, _) =
        strip_cfg_test_modules(&tokens).expect("benign cfg_attr doc needle must strip cleanly");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("cfg_attr")
            && !text.contains("impl VectorStore")
            && !text.contains("nearest_by_raw_distance")
            && text.contains("DOC"),
        "benign cfg_attr doc needle must not leak evidence but item must remain: {text}"
    );
    let error = check_contract_overrides(&[("ladybug.rs", doc_needle)])
        .expect_err("cfg_attr doc needle must not supply override evidence");
    assert!(
        error.contains("impl VectorStore for LadybugStore"),
        "error must say production impl missing: {error}"
    );
}

#[test]
fn dangerous_or_malformed_cfg_attr_containing_test_fails_closed_in_raw_guard() {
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
        let source = format!(
            "pub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\n{attr}const KEEP: &str = \"\";\n"
        );
        let tokens =
            lex_rust(&source).unwrap_or_else(|error| panic!("{label}: fixture must lex: {error}"));
        match strip_cfg_test_modules(&tokens) {
            Err(error) => {
                let lowered = error.to_ascii_lowercase();
                assert!(
                    lowered.contains("cfg_attr") || lowered.contains("cfg"),
                    "{label}: fail-closed error must name cfg/cfg_attr: {error}"
                );
            }
            Ok((code, _)) => {
                let text = code
                    .iter()
                    .map(|tok| tok.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                panic!("{label}: dangerous cfg_attr must fail closed, got: {text}");
            }
        }
    }
}

#[test]
fn non_test_attribute_evidence_does_not_supply_raw_guard_evidence() {
    for (label, attr, watch) in [
        (
            "allow fn tokens",
            "#[allow(fn nearest_by_raw_distance, fn find_active_exact_content)]\nconst DOC: &str = \"\";\n",
            ["nearest_by_raw_distance", "find_active_exact_content"],
        ),
        (
            "doc impl literal",
            "#[doc = \"impl VectorStore for LadybugStore\"]\nconst DOC: &str = \"\";\n",
            ["impl VectorStore", "LadybugStore"],
        ),
        (
            "custom attr impl tokens",
            "#[allow(impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} })]\nconst DOC: &str = \"\";\n",
            ["impl VectorStore", "nearest_by_raw_distance"],
        ),
    ] {
        let source = format!(
            "pub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\n{attr}"
        );
        let tokens = lex_rust(&source).unwrap_or_else(|error| panic!("{label}: must lex: {error}"));
        let (code, _) = strip_cfg_test_modules(&tokens)
            .unwrap_or_else(|error| panic!("{label}: must strip: {error}"));
        let text = code
            .iter()
            .map(|tok| tok.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        for needle in watch {
            assert!(
                !text.contains(needle),
                "{label}: non-test attribute token {needle:?} leaked into production evidence: {text}"
            );
        }
        assert!(
            text.contains("DOC"),
            "{label}: attributed production item must remain in evidence: {text}"
        );
        let trait_error = check_trait_declarations(&source)
            .expect_err("attribute-only tokens must not declare traits");
        assert!(
            trait_error.contains("nearest_by_raw_distance")
                || trait_error.contains("find_active_exact_content"),
            "{label}: error must name missing trait declaration: {trait_error}"
        );
        let impl_error = check_contract_overrides(&[("ladybug.rs", source.as_str())])
            .expect_err("attribute-only tokens must not supply impl evidence");
        assert!(
            impl_error.contains("impl VectorStore for LadybugStore"),
            "{label}: error must say production impl missing: {impl_error}"
        );
    }

    let positive_trait = "pub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\npub trait VectorStore {\n    #[allow(dead_code)]\n    fn nearest_by_raw_distance();\n    #[doc = \"kept production attr\"]\n    fn find_active_exact_content();\n}\n";
    let tokens = lex_rust(positive_trait).expect("positive trait fixture lexes");
    let (code, _) = strip_cfg_test_modules(&tokens).expect("positive trait fixture strips");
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
        text.contains("nearest_by_raw_distance") && text.contains("find_active_exact_content"),
        "attributed production trait item body must remain evidence: {text}"
    );
    check_trait_declarations(positive_trait)
        .expect("attributed production trait items must satisfy declarations");
}

#[test]
fn inner_attribute_evidence_does_not_supply_raw_guard_evidence() {
    let trait_source = "#![allow(fn nearest_by_raw_distance, fn find_active_exact_content)]\npub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\n";
    let tokens = lex_rust(trait_source).expect("inner trait fixture lexes");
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
                !text.contains("nearest_by_raw_distance")
                    && !text.contains("find_active_exact_content"),
                "inner attribute token evidence leaked into production: {text}"
            );
            assert!(
                text.contains("RawDistanceQuery")
                    && text.contains("RawDistanceCandidate")
                    && text.contains("ExactContentCandidate"),
                "production items after inner attribute must remain evidence: {text}"
            );
            let error = check_trait_declarations(trait_source)
                .expect_err("inner attribute tokens must not satisfy trait declarations");
            assert!(
                error.contains("nearest_by_raw_distance")
                    || error.contains("find_active_exact_content"),
                "error must name the missing trait declaration: {error}"
            );
        }
    }

    let impl_attribute = "#![allow(impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} })]\npub struct LadybugStore;\n";
    let tokens = lex_rust(impl_attribute).expect("inner impl fixture lexes");
    match strip_cfg_test_modules(&tokens) {
        Err(error) => assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "inner impl attribute fail-closed error must name cfg(test): {error}"
        ),
        Ok((code, _)) => {
            let text = code
                .iter()
                .map(|tok| tok.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                !text.contains("impl VectorStore") && text.contains("LadybugStore"),
                "inner impl attribute evidence leaked or item dropped: {text}"
            );
            let error = check_contract_overrides(&[("ladybug.rs", impl_attribute)])
                .expect_err("inner attribute tokens must not supply impl evidence");
            assert!(
                error.contains("impl VectorStore for LadybugStore"),
                "error must say production impl is missing: {error}"
            );
        }
    }

    let doc_attribute =
        "#![doc = \"impl VectorStore for LadybugStore\"]\npub struct LadybugStore;\n";
    let tokens = lex_rust(doc_attribute).expect("inner doc fixture lexes");
    let (code, _) = strip_cfg_test_modules(&tokens).expect("inner doc fixture strips");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !text.contains("impl VectorStore for LadybugStore") && text.contains("LadybugStore"),
        "inner doc attribute literal leaked into production: {text}"
    );

    for (label, source) in [
        (
            "inner cfg(test) attribute",
            "#![cfg(test)]\npub fn keep_production() {}\n",
        ),
        (
            "inner cfg_attr test attribute",
            "#![cfg_attr(test, doc = \"FORBIDDEN_INNER\")]\npub fn keep_production() {}\n",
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

    let positive = "#![doc = \"kept inner attr\"]\n#![allow(dead_code)]\npub struct LadybugStore;\nimpl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n";
    let tokens = lex_rust(positive).expect("inner positive fixture lexes");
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
        text.contains("impl VectorStore")
            && text.contains("nearest_by_raw_distance")
            && text.contains("find_active_exact_content"),
        "production item body after inner attributes must remain evidence: {text}"
    );
    check_contract_overrides(&[("ladybug.rs", positive)])
        .expect("production impl after inner attributes must remain evidence");
}

#[test]
fn spaced_attribute_syntax_does_not_supply_raw_guard_evidence() {
    for (label, source) in [
        (
            "spaced inner allow",
            "# ! [allow(fn nearest_by_raw_distance, fn find_active_exact_content)]\npub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\n",
        ),
        (
            "newline inner allow",
            "#\n! [allow(fn nearest_by_raw_distance, fn find_active_exact_content)]\npub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\n",
        ),
    ] {
        match strip_cfg_test_modules(&lex_rust(source).expect("spaced inner fixture lexes")) {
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
                    !text.contains("nearest_by_raw_distance")
                        && !text.contains("find_active_exact_content")
                        && text.contains("RawDistanceQuery"),
                    "{label}: spaced inner attribute evidence leaked or items dropped: {text}"
                );
                let error = check_trait_declarations(source)
                    .expect_err("spaced inner attribute tokens must not declare traits");
                assert!(
                    error.contains("nearest_by_raw_distance")
                        || error.contains("find_active_exact_content"),
                    "{label}: error must name missing trait declaration: {error}"
                );
            }
        }
    }

    for (label, source) in [
        (
            "spaced outer doc",
            "# [doc = \"FORBIDDEN_SPACED_ATTR\"]\nconst DOC: &str = \"\";\n",
        ),
        (
            "newline outer doc",
            "#\n[doc = \"FORBIDDEN_SPACED_ATTR\"]\nconst DOC: &str = \"\";\n",
        ),
    ] {
        let tokens = lex_rust(source).expect("spaced outer fixture lexes");
        let (code, _) = strip_cfg_test_modules(&tokens).expect("spaced outer fixture strips");
        let text = code
            .iter()
            .map(|tok| tok.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !text.contains("FORBIDDEN_SPACED_ATTR") && text.contains("DOC"),
            "{label}: spaced outer attribute leaked or item dropped: {text}"
        );
    }

    for (label, source) in [
        (
            "spaced inner cfg(test)",
            "# ! [cfg(test)]\npub fn keep() {}\n",
        ),
        (
            "newline inner cfg(test)",
            "#\n! [cfg(test)]\npub fn keep() {}\n",
        ),
        (
            "spaced inner cfg_attr(test)",
            "# ! [cfg_attr(test, doc = \"FORBIDDEN_SPACED_CFG\")]\npub fn keep() {}\n",
        ),
        (
            "newline inner cfg_attr(test)",
            "#\n! [cfg_attr(test, doc = \"FORBIDDEN_SPACED_CFG\")]\npub fn keep() {}\n",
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

    let positive = "# ! [doc = \"kept spaced inner\"]\n# [allow(dead_code)]\npub struct LadybugStore;\nimpl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n";
    let tokens = lex_rust(positive).expect("spaced positive fixture lexes");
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
        text.contains("impl VectorStore")
            && text.contains("nearest_by_raw_distance")
            && text.contains("find_active_exact_content"),
        "production impl after spaced attributes must remain evidence: {text}"
    );
    check_contract_overrides(&[("ladybug.rs", positive)])
        .expect("production impl after spaced attributes must remain evidence");
}

#[test]
fn raw_module_identifiers_are_normalized_for_cfg_test_exclusion() {
    let impl_body = "impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} }";
    let root_source =
        "pub struct LadybugStore;\nmod r#type {\n    #[cfg(test)]\n    mod fake;\n}\n";
    for (label, child_rel) in [
        ("file", "ladybug/type/fake.rs"),
        ("directory", "ladybug/type/fake/deeper.rs"),
    ] {
        let sources = [("ladybug.rs", root_source), (child_rel, impl_body)];
        let error = check_contract_overrides(&sources)
            .expect_err("cfg(test) child under raw-ident module must be excluded");
        assert!(
            error.contains("impl VectorStore for LadybugStore"),
            "{label}: error must say production impl is missing: {error}"
        );
    }
    let nested_root = "pub struct LadybugStore;\nmod r#type {\n    mod inner {\n        #[cfg(test)]\n        mod fake;\n    }\n}\n";
    let nested_sources = [
        ("ladybug.rs", nested_root),
        ("ladybug/type/inner/fake.rs", impl_body),
    ];
    let error = check_contract_overrides(&nested_sources)
        .expect_err("nested cfg(test) child under raw-ident inline modules must be excluded");
    assert!(
        error.contains("impl VectorStore for LadybugStore"),
        "nested: error must say production impl is missing: {error}"
    );
    let production_root = "pub struct LadybugStore;\nmod r#type {\n    pub mod real;\n}\n";
    let production_sources = [
        ("ladybug.rs", production_root),
        ("ladybug/type/real.rs", impl_body),
    ];
    check_contract_overrides(&production_sources)
        .expect("production child under raw-ident module must remain evidence");
}

#[test]
fn allowlisted_macro_arguments_stay_opaque_in_raw_distance_scan() {
    let source = "fn extra() { vec!(#[cfg(test)] fn hidden() {}); }\n";
    let production =
        production_tokens_from_modules(&[("ladybug.rs", source)]).expect("production scan");
    let text = production
        .iter()
        .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        text.contains("hidden"),
        "allowlisted macro arguments must stay verbatim, not stripped as cfg(test): {text}"
    );
}

#[test]
fn macro_bodies_and_invocations_do_not_supply_raw_guard_evidence() {
    let impl_body = "impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} }";
    let macro_rules_source =
        format!("pub struct LadybugStore;\nmacro_rules! decoy {{ () => {{ {impl_body} }}; }}\n");
    let error = check_contract_overrides(&[("ladybug.rs", macro_rules_source.as_str())])
        .expect_err("macro_rules body must not supply impl overrides");
    assert!(
        error.contains("impl VectorStore for LadybugStore"),
        "macro_rules: error must say production impl is missing: {error}"
    );
    let macro_call_source = format!("pub struct LadybugStore;\ndecoy! {{ {impl_body} }}\n");
    let error = check_contract_overrides(&[("ladybug.rs", macro_call_source.as_str())])
        .expect_err("unattributed macro invocation must not supply impl overrides");
    assert!(
        error.contains("impl VectorStore for LadybugStore"),
        "macro call: error must say production impl is missing: {error}"
    );

    for (label, decoy) in [
        (
            "macro_rules trait decoy",
            "macro_rules! decoy { () => { fn nearest_by_raw_distance() {} fn find_active_exact_content() {} }; }\n",
        ),
        (
            "macro call trait decoy",
            "decoy! { fn nearest_by_raw_distance() {} fn find_active_exact_content() {} }\n",
        ),
    ] {
        let source = format!(
            "pub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\npub trait VectorStore {{ fn other(); }}\n{decoy}"
        );
        let error = check_trait_declarations(&source)
            .expect_err("macro bodies must not declare trait methods");
        assert!(
            error.contains("nearest_by_raw_distance")
                || error.contains("find_active_exact_content"),
            "{label}: error must name the missing trait method: {error}"
        );
    }

    let positive = "pub struct LadybugStore;\nimpl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} }\n";
    check_contract_overrides(&[("ladybug.rs", positive)])
        .expect("normal impl code must remain production evidence");
}

#[test]
fn trait_declarations_reject_wrong_scope_and_wrong_kind_items() {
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
        let error = check_trait_declarations(&source)
            .expect_err("wrong-scope method declarations must not satisfy trait contract");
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
        let error = check_trait_declarations(&source)
            .expect_err("wrong-scope or wrong-kind type declarations must fail");
        assert!(
            error.contains("RawDistanceQuery")
                || error.contains("RawDistanceCandidate")
                || error.contains("ExactContentCandidate"),
            "{label}: error must name the missing pub struct: {error}"
        );
    }

    check_trait_declarations(valid_traits_fixture())
        .expect("valid VectorStore and pub struct fixture must pass");
}

#[test]
fn unterminated_rust_lexemes_are_rejected_by_raw_guard() {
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
fn equivalent_cfg_test_predicates_are_stripped_by_raw_guard() {
    let impl_text = "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n";
    for predicate in ["cfg(any(test))", "cfg(all(test))", "cfg(all(test, unix))"] {
        let source = format!("pub struct LadybugStore;\n#[{predicate}]\n{impl_text}");
        let error = check_contract_overrides(&[("ladybug.rs", source.as_str())])
            .expect_err("equivalent test-only cfg predicate impl must not satisfy the contract");
        assert!(
            error.contains("impl VectorStore for LadybugStore"),
            "{predicate}: error must say the production impl is missing: {error}"
        );
    }
    for predicate in ["cfg(not(test))", "cfg(unix)", "cfg(any(test, unix))"] {
        let source = format!("pub struct LadybugStore;\n#[{predicate}]\n{impl_text}");
        check_contract_overrides(&[("ladybug.rs", source.as_str())])
            .unwrap_or_else(|error| panic!("{predicate} must remain production evidence: {error}"));
    }
    for source in [
        "pub struct LadybugStore;\n#[cfg(foo(test))]\nfn weird() {}\n",
        "pub struct LadybugStore;\n#[cfg(foo = test)]\nfn weird() {}\n",
    ] {
        let error = production_tokens_from_modules(&[("ladybug.rs", source)])
            .expect_err("unsupported test-containing cfg form must fail closed");
        assert!(
            error.to_ascii_lowercase().contains("cfg"),
            "error must name the cfg failure: {error}"
        );
    }
}

#[test]
fn missing_trait_override_is_rejected() {
    let cases = [
        (
            "nearest_by_raw_distance",
            "impl VectorStore for LadybugStore {\n    async fn find_active_exact_content(&self) {}\n}\n",
        ),
        (
            "find_active_exact_content",
            "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n}\n",
        ),
        (
            "nearest_by_raw_distance",
            "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance_gone(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n",
        ),
        (
            "find_active_exact_content",
            "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content_gone(&self) {}\n}\n",
        ),
    ];
    for (missing, impl_text) in cases {
        let sources = [("src/store/ladybug/vector_store.rs", impl_text)];
        let error = check_contract_overrides(&sources)
            .expect_err("missing trait override must fail the guard");
        assert!(
            error.contains(missing),
            "error must name the missing override {missing}: {error}"
        );
    }
}

#[test]
fn missing_trait_impl_is_rejected() {
    let sources = [("src/store/ladybug.rs", "pub struct LadybugStore;\n")];
    let error = check_contract_overrides(&sources).expect_err("missing impl must fail");
    assert!(
        error.contains("impl VectorStore for LadybugStore"),
        "error must say the impl is missing: {error}"
    );
}

#[test]
fn undeclared_child_module_is_rejected_as_production_evidence() {
    let tree = write_temp_tree(
        "orphan-raw-child",
        &[
            ("ladybug.rs", "pub mod live;\n"),
            ("ladybug/live.rs", "impl VectorStore for LadybugStore {}\n"),
            (
                "ladybug/aaa.rs",
                "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n",
            ),
        ],
    );
    let modules = read_module_tree(&tree.join("ladybug.rs")).expect("fixture module tree readable");
    let sources = as_sources(&modules);
    let error = check_contract_overrides(&sources)
        .expect_err("an undeclared orphan child module must not satisfy the guard");
    let _ = std::fs::remove_dir_all(&tree);
    assert!(
        error.contains("orphan module file ladybug/aaa.rs"),
        "error must name the orphan module: {error}"
    );
}

#[test]
fn relocated_module_override_is_found() {
    let tree = write_temp_tree(
        "relocated-overrides",
        &[
            (
                "ladybug.rs",
                "pub struct LadybugStore;\npub mod vector_store;\n",
            ),
            (
                "ladybug/vector_store.rs",
                "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n",
            ),
        ],
    );
    let modules = read_module_tree(&tree.join("ladybug.rs")).expect("fixture module tree readable");
    assert!(
        modules
            .iter()
            .any(|(path, _)| path == "ladybug/vector_store.rs"),
        "reader must include child module files: {:?}",
        modules
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>()
    );
    let sources = as_sources(&modules);
    check_contract_overrides(&sources)
        .expect("trait overrides must be found when the impl lives in a child module");
    let _ = std::fs::remove_dir_all(&tree);
}

#[cfg(unix)]
#[test]
fn symlinked_module_paths_are_rejected() {
    use std::os::unix::fs::symlink;

    let tree = write_temp_tree(
        "symlink-root",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    let link_root = tree.join("linked-root.rs");
    symlink("ladybug.rs", &link_root).expect("symlink root fixture");
    let result = read_module_tree(&link_root);
    let _ = std::fs::remove_dir_all(&tree);
    let error = result.expect_err("symlinked module root must fail");
    assert!(
        error.contains("symlink"),
        "error must name the symlink root: {error}"
    );

    let tree = write_temp_tree(
        "symlink-dir",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    let real_dir = write_temp_tree(
        "symlink-dir-target",
        &[(
            "ladybug/vector_store.rs",
            "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n",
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
        "symlink-child",
        &[
            ("ladybug.rs", "pub struct LadybugStore;\n"),
            (
                "ladybug/real.rs",
                "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n",
            ),
        ],
    );
    symlink("real.rs", tree.join("ladybug/linked.rs")).expect("symlink child module fixture");
    let result = read_module_tree(&tree.join("ladybug.rs"));
    let _ = std::fs::remove_dir_all(&tree);
    let error = result.expect_err("symlinked child module must fail");
    assert!(
        error.contains("symlink"),
        "error must name the symlink child: {error}"
    );

    let parent_target = write_temp_tree(
        "symlink-parent-target",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    let parent_tree = write_temp_tree("symlink-parent", &[("placeholder.txt", "")]);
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
                "ns-raw-unanchored-{}-{}",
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
        "raw-valid-anchor",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    check_module_path_components(&valid_tree.join("ladybug.rs"))
        .expect("canonicalized temp anchor path must pass");
    let _ = std::fs::remove_dir_all(&valid_tree);

    let metadata_tree = write_temp_tree(
        "raw-missing-meta",
        &[("ladybug.rs", "pub struct LadybugStore;\n")],
    );
    let error = check_module_path_components(&metadata_tree.join("missing.rs"))
        .expect_err("missing path component metadata must fail closed");
    let _ = std::fs::remove_dir_all(&metadata_tree);
    assert!(
        error.to_ascii_lowercase().contains("unreadable"),
        "error must name metadata failure: {error}"
    );

    let symlink_anchor_tree = write_temp_tree("raw-symlink-anchor", &[("placeholder.txt", "")]);
    let symlink_anchor_target = write_temp_tree(
        "raw-symlink-anchor-target",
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

#[test]
fn moved_module_positive_fixture_still_resolves_override() {
    let tree = write_temp_tree(
        "moved-with-comments",
        &[
            (
                "ladybug.rs",
                "// impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} }\npub mod vector_store;\n",
            ),
            (
                "ladybug/vector_store.rs",
                "/// moved production impl\nimpl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n",
            ),
        ],
    );
    let modules = read_module_tree(&tree.join("ladybug.rs")).expect("fixture module tree readable");
    let sources = as_sources(&modules);
    check_contract_overrides(&sources)
        .expect("a real override in a moved child module must still satisfy the guard");
    let _ = std::fs::remove_dir_all(&tree);
}

#[test]
fn missing_module_root_is_rejected() {
    let missing = std::env::temp_dir().join(format!(
        "ns-ladybug-missing-root-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let error = read_module_tree(&missing).expect_err("missing module root must fail");
    assert!(
        error.contains("missing or unreadable"),
        "error should explain the missing root: {error}"
    );
}

#[test]
fn control_flow_negation_is_not_stripped_as_macro_invocation() {
    let preserved = [
        ("if", "fn f() { if !(expr) {} }", "if ! ( expr )"),
        ("while", "fn f() { while !(expr) {} }", "while ! ( expr )"),
        (
            "match",
            "fn f() { match !(expr) { _ => {} } }",
            "match ! ( expr )",
        ),
        ("return", "fn f() { return !(expr); }", "return ! ( expr )"),
        ("break", "fn f() { break !(expr); }", "break ! ( expr )"),
        (
            "for",
            "fn f() { for _ in !(expr) {} }",
            "for _ in ! ( expr )",
        ),
        ("in", "fn f() { for _ in !(expr) {} }", "in ! ( expr )"),
        (
            "else",
            "fn f() { if cond {} else !{ let _ = expr; } }",
            "else ! {",
        ),
    ];
    for (label, source, needle) in preserved {
        let (code, _) = strip_cfg_test_modules(&lex_rust(source).expect("fixture lexes"))
            .expect("fixture strips");
        let text = code
            .iter()
            .map(|tok| tok.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            text.contains(needle),
            "{label}: negation after {label} must survive stripping: {text}"
        );
    }

    let direct_impl = "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) { if !(cond()) {} }\n    async fn find_active_exact_content(&self) {}\n}\n";
    check_contract_overrides(&[("ladybug.rs", direct_impl)])
        .expect("direct impl must satisfy the override contract");

    let nested_impl = "impl Trait for ! { impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) { if !(cond()) {} } async fn find_active_exact_content(&self) {} } }\n";
    check_contract_overrides(&[("ladybug.rs", nested_impl)])
        .expect("impl behind `Trait for !` must survive production filtering");

    let raw_macro = "pub struct LadybugStore;\nr#if! { impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} } }\n";
    let error = check_contract_overrides(&[("ladybug.rs", raw_macro)])
        .expect_err("opaque r#if! macro must not supply the impl");
    assert!(
        error.contains("impl VectorStore for LadybugStore"),
        "error must say the impl is missing: {error}"
    );

    let self_call = "fn f() { self!(path); }\n";
    let (code, _) = strip_cfg_test_modules(&lex_rust(self_call).expect("fixture lexes"))
        .expect("fixture strips");
    let text = code
        .iter()
        .map(|tok| tok.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        text.contains("self ! ( path )"),
        "self! must not be treated as a macro invocation: {text}"
    );
}

#[test]
fn macro_path_edge_cases_are_not_stripped_as_macro_invocations() {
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
        let (code, _) = strip_cfg_test_modules(&tokens).expect("source strips");
        let text = code
            .iter()
            .map(|tok| tok.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            text.contains("Database : : new"),
            "{label}: unclassified macro path must stay visible: {text}"
        );
    }
    for prefix in ["self::decoy!", "super::decoy!"] {
        let source = format!("{prefix} {{ fn hidden() {{}} }}\n");
        let tokens = lex_rust(&source).expect("fixture lexes");
        let (code, _) = strip_cfg_test_modules(&tokens).expect("source strips");
        assert!(
            code.is_empty(),
            "{prefix}: validated-root macro must be stripped: {source}"
        );
    }
}

#[test]
fn malformed_macro_rules_definition_missing_name_fails_closed() {
    let malformed = "pub struct LadybugStore;\nmacro_rules! 123 { () => { impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} } }; }\n";
    let error = check_contract_overrides(&[("ladybug.rs", malformed)])
        .expect_err("malformed macro_rules definition must fail closed");
    assert!(
        error.contains("malformed macro_rules"),
        "error must name the malformed macro_rules definition: {error}"
    );
}

#[test]
fn raw_ident_cfg_cfg_attr_and_range_tails_are_normalized_and_tightened_in_raw_guard() {
    let structs = "pub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\npub struct ExactContentCandidate;\n";
    let impl_body = "impl VectorStore for LadybugStore { async fn nearest_by_raw_distance(&self) {} async fn find_active_exact_content(&self) {} }\n";
    for (label, attr) in [
        ("raw cfg attribute name", "#[r#cfg(test)]\n"),
        ("raw test predicate", "#[cfg(r#test)]\n"),
        ("raw all test predicate", "#[cfg(r#all(r#test))]\n"),
    ] {
        let source = format!("{structs}{attr}{impl_body}");
        let tokens = lex_rust(&source)
            .unwrap_or_else(|error| panic!("{label}: raw cfg fixture must lex: {error}"));
        let (code, _) = strip_cfg_test_modules(&tokens)
            .unwrap_or_else(|error| panic!("{label}: raw test-only cfg must strip: {error}"));
        let text = code
            .iter()
            .map(|tok| tok.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !text.contains("nearest_by_raw_distance")
                && !text.contains("find_active_exact_content")
                && !text.contains("VectorStore"),
            "{label}: raw test-only cfg leaked impl evidence: {text}"
        );
        let error = check_contract_overrides(&[("ladybug.rs", source.as_str())])
            .expect_err("raw test-only cfg must not satisfy the override contract");
        assert!(
            error.contains("impl VectorStore for LadybugStore"),
            "{label}: error must say production impl is missing: {error}"
        );
    }

    for (label, attr) in [
        ("raw not test predicate", "#[cfg(r#not(r#test))]\n"),
        (
            "raw cfg_attr attribute name",
            "#[r#cfg_attr(not(test), allow(dead_code))]\n",
        ),
    ] {
        let source = format!("{structs}{attr}{impl_body}");
        let tokens = lex_rust(&source)
            .unwrap_or_else(|error| panic!("{label}: non-test raw cfg fixture must lex: {error}"));
        let (code, _) = strip_cfg_test_modules(&tokens)
            .unwrap_or_else(|error| panic!("{label}: non-test raw cfg must strip: {error}"));
        let text = code
            .iter()
            .map(|tok| tok.text.as_str())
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
            text.contains("impl VectorStore")
                && text.contains("nearest_by_raw_distance")
                && text.contains("find_active_exact_content"),
            "{label}: production impl must remain evidence: {text}"
        );
        check_contract_overrides(&[("ladybug.rs", source.as_str())])
            .unwrap_or_else(|error| panic!("{label}: production impl must pass contract: {error}"));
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
        let source = format!("{structs}{attr}const KEEP: &str = \"\";\n");
        let tokens = lex_rust(&source).unwrap_or_else(|error| {
            panic!("{label}: dangerous cfg_attr fixture must lex: {error}")
        });
        match strip_cfg_test_modules(&tokens) {
            Err(error) => assert!(
                error.to_ascii_lowercase().contains("cfg"),
                "{label}: fail-closed error must name cfg/cfg_attr: {error}"
            ),
            Ok((code, _)) => {
                let text = code
                    .iter()
                    .map(|tok| tok.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                panic!("{label}: dangerous or malformed cfg_attr must fail closed, got: {text}");
            }
        }
    }

    for (label, statement) in [
        (
            "range tail",
            "fn f() { #[cfg(test)] if true {} ..KEEP_EXPR; }",
        ),
        (
            "inclusive range tail",
            "fn f() { #[cfg(test)] if true {} ..=KEEP_EXPR; }",
        ),
    ] {
        let tokens = lex_rust(statement)
            .unwrap_or_else(|error| panic!("{label}: range tail fixture must lex: {error}"));
        let (code, _) = strip_cfg_test_modules(&tokens)
            .unwrap_or_else(|error| panic!("{label}: range tail must strip cleanly: {error}"));
        let text = code
            .iter()
            .map(|tok| tok.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            text.contains("KEEP_EXPR"),
            "{label}: range statement must remain production evidence: {text}"
        );
    }
}

#[test]
fn cfg_test_item_const_expr_braces_do_not_swallow_production() {
    let impl_text = "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n";
    let exact = format!(
        "#[cfg(test)]\nstruct Marker<const B: bool = {{ 1 < 2 }}>;\n{impl_text}let _ = 1 > 0;\n"
    );
    let production = production_tokens_from_modules(&[("ladybug.rs", exact.as_str())])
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
        text.contains("impl VectorStore for LadybugStore"),
        "production impl must remain evidence: {text}"
    );
    assert!(
        text.contains("1 > 0"),
        "trailing comparison must remain production evidence: {text}"
    );
    check_contract_overrides(&[("ladybug.rs", exact.as_str())]).unwrap_or_else(|error| {
        panic!("production impl after const-expr cfg(test) struct must satisfy contract: {error}")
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
        let source =
            format!("#[cfg(test)]\n{item}\npub fn keep_production() {{ let _ = 1 > 0; }}\n");
        let production = production_tokens_from_modules(&[("ladybug.rs", source.as_str())])
            .unwrap_or_else(|error| {
                panic!("{label}: const-expr cfg(test) item must strip cleanly: {error}")
            });
        let text = production
            .iter()
            .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !text.contains(needle),
            "{label}: cfg(test) item must be stripped: {text}"
        );
        assert!(
            text.contains("keep_production"),
            "{label}: production item must remain: {text}"
        );
        assert!(
            text.contains("1 > 0"),
            "{label}: production comparison must remain: {text}"
        );
    }

    for (label, statement) in [
        (
            "turbofish const brace",
            "#[cfg(test)]\nif Foo::<{ 1 < 2 }>::ok() {}\npub fn keep_production() {}\n",
        ),
        (
            "nested turbofish const brace",
            "#[cfg(test)]\nif Foo::<{ { 1 < 2 } }>::ok() {}\npub fn keep_production() {}\n",
        ),
    ] {
        let production = production_tokens_from_modules(&[("ladybug.rs", statement)])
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
            text.contains("keep_production"),
            "{label}: production item must remain: {text}"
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
        let source = format!("#[cfg(test)]\n{item}\npub fn keep() {{}}\n");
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
    let impl_text = "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n";
    let hidden = "#![cfg(test)]\n#[cfg_attr(test, allow(unused))]\nfn hidden() { let _ = \"impl VectorStore for LadybugStore\"; }\n";
    let helper_production = format!("{impl_text}#[cfg(test)]\nmod tests;\n");
    let mod_production = format!("#[cfg(test)]\nmod tests;\n#[cfg(test)]\nmod alpha;\n{impl_text}");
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
        let production = production_tokens_from_modules(&modules)
            .unwrap_or_else(|error| panic!("{label}: cfg(test)-gated modules must parse: {error}"));
        let rels: Vec<&str> = production.iter().map(|(rel, _)| rel.as_str()).collect();
        for banned in [
            "ladybug/helper/tests.rs",
            "ladybug/helper/tests/alpha.rs",
            "ladybug/helper/alpha.rs",
        ] {
            assert!(
                !rels.contains(&banned),
                "{label}: {banned} must be excluded: {rels:?}"
            );
        }
        let text = production
            .iter()
            .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !text.contains("hidden"),
            "{label}: hidden test file contents must not leak: {text}"
        );
        check_contract_overrides(&modules).unwrap_or_else(|error| {
            panic!("{label}: production impl must satisfy contract: {error}")
        });
    }
}

#[test]
fn production_scan_unconditional_tests_modules_remain_production_evidence() {
    let impl_text = "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n";
    let hidden = "#![cfg(test)]\n#[cfg_attr(test, allow(unused))]\nfn hidden() { let _ = \"impl VectorStore for LadybugStore\"; }\n";

    let tests_rs = [
        ("ladybug.rs", "pub mod tests;\n"),
        ("ladybug/tests.rs", impl_text),
    ];
    check_contract_overrides(&tests_rs)
        .expect("unconditionally declared tests.rs must remain production evidence");
    let production = production_tokens_from_modules(&tests_rs).expect("unconditional tests.rs");
    assert!(
        production.iter().any(|(rel, _)| rel == "ladybug/tests.rs"),
        "unconditional tests.rs must not be excluded by path"
    );

    let nested_tests = [
        ("ladybug.rs", "pub mod tests;\n"),
        ("ladybug/tests/mod.rs", "pub mod nested;\n"),
        ("ladybug/tests/nested.rs", impl_text),
    ];
    check_contract_overrides(&nested_tests)
        .expect("unconditional tests/nested.rs must remain production evidence");
    let production = production_tokens_from_modules(&nested_tests).expect("unconditional nested");
    let rels: Vec<&str> = production.iter().map(|(rel, _)| rel.as_str()).collect();
    assert!(
        rels.contains(&"ladybug/tests/mod.rs") && rels.contains(&"ladybug/tests/nested.rs"),
        "unconditional nested test directory must not be excluded: {rels:?}"
    );

    let non_collision = [
        ("ladybug.rs", "#[cfg(test)]\nmod test;\npub mod tests;\n"),
        ("ladybug/test.rs", hidden),
        ("ladybug/tests.rs", impl_text),
    ];
    check_contract_overrides(&non_collision)
        .expect("cfg(test) mod test must not exclude unconditional tests.rs");
    let production = production_tokens_from_modules(&non_collision).expect("non-collision");
    let rels: Vec<&str> = production.iter().map(|(rel, _)| rel.as_str()).collect();
    assert!(
        rels.contains(&"ladybug/tests.rs") && !rels.contains(&"ladybug/test.rs"),
        "only cfg(test) mod test.rs may be excluded: {rels:?}"
    );

    let helper_tests = [
        ("ladybug.rs", "pub mod helper;\n"),
        ("ladybug/helper.rs", "pub mod tests;\n"),
        ("ladybug/helper/tests.rs", impl_text),
    ];
    check_contract_overrides(&helper_tests)
        .expect("unconditional helper/tests.rs must not be excluded by path");
    let production = production_tokens_from_modules(&helper_tests).expect("helper/tests.rs");
    assert!(
        production
            .iter()
            .any(|(rel, _)| rel == "ladybug/helper/tests.rs"),
        "unconditional helper/tests.rs must remain production evidence"
    );

    let helper_with_impl = format!("{impl_text}pub mod tests;\n");
    let unconditional_inner_attr = [
        ("ladybug.rs", "pub mod helper;\n"),
        ("ladybug/helper.rs", helper_with_impl.as_str()),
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
    let impl_text = "impl VectorStore for LadybugStore {\n    async fn nearest_by_raw_distance(&self) {}\n    async fn find_active_exact_content(&self) {}\n}\n";
    let exact_repro = [
        (
            "ladybug.rs",
            "#[cfg(test)]\n#[path = \"ladybug/custom.rs\"]\nmod tests;\n",
        ),
        ("ladybug/custom.rs", impl_text),
    ];
    let Err(error) = production_tokens_from_modules(&exact_repro) else {
        panic!("exact #[cfg(test)] #[path = ...] repro must fail closed");
    };
    assert!(error.contains("path"), "error must name path: {error}");
    let Err(error) = check_contract_overrides(&exact_repro) else {
        panic!("contract override guard must fail closed on #[path]");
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
            ("ladybug/custom.rs", impl_text),
        ];
        let Err(error) = production_tokens_from_modules(&modules) else {
            panic!("{label} must fail closed");
        };
        assert!(
            error.contains(expected),
            "{label}: expected error containing {expected:?}, got: {error}"
        );
    }

    let positive = format!("#[path::custom_attr]\n{impl_text}");
    check_contract_overrides(&[("ladybug.rs", positive.as_str())])
        .expect("namespaced #[path::custom_attr] must not be rejected as #[path]");
}

#[test]
fn cfg_test_inline_const_and_async_move_blocks_preserve_following_statements() {
    let tokens_text = |src: &str| {
        let modules = production_tokens_from_modules(&[("ladybug.rs", src)])
            .unwrap_or_else(|error| panic!("scan failed for {src:?}: {error}"));
        modules
            .iter()
            .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ")
    };

    for (label, snippet, expected_kept, expected_dropped) in [
        (
            "inline const block without semicolon",
            "fn f() {\n    #[cfg(test)] const { () } prod_call();\n}\n",
            "prod_call",
            "const",
        ),
        (
            "inline const block with semicolon",
            "fn f() {\n    #[cfg(test)] const { () }; prod_call();\n}\n",
            "prod_call",
            "const",
        ),
        (
            "inline const block before parenthesized statement",
            "fn f() {\n    #[cfg(test)] const { () } (prod_call());\n}\n",
            "prod_call",
            "const",
        ),
        (
            "inline const block method tail",
            "fn f() {\n    #[cfg(test)] const { 1 }.to_string(); pub fn keep() {}\n}\n",
            "keep",
            "to_string",
        ),
        (
            "const item with brace initializer",
            "#[cfg(test)] const X: usize = { 1 + 2 }; pub fn keep() {}\n",
            "keep",
            "usize",
        ),
        (
            "const underscore item",
            "#[cfg(test)] const _: () = { () }; pub fn keep() {}\n",
            "keep",
            "const",
        ),
        (
            "inline async move block without semicolon",
            "fn f() {\n    #[cfg(test)] async move { () } prod_call();\n}\n",
            "prod_call",
            "async",
        ),
    ] {
        let rendered = tokens_text(snippet);
        assert!(
            rendered.contains(expected_kept),
            "{label}: expected {expected_kept:?} preserved, got: {rendered}"
        );
        assert!(
            !rendered.contains(expected_dropped),
            "{label}: expected {expected_dropped:?} stripped, got: {rendered}"
        );
    }
}

#[test]
fn cfg_test_control_flow_condition_blocks_fail_closed() {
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
        let src = format!("fn f() {{\n    {snippet}\n}}\n");
        let Err(error) = production_tokens_from_modules(&[("ladybug.rs", src.as_str())]) else {
            panic!("{label}: production_tokens_from_modules must fail closed");
        };
        assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "{label}: error must name cfg(test): {error}"
        );
        let Err(error) = check_contract_overrides(&[("ladybug.rs", src.as_str())]) else {
            panic!("{label}: check_contract_overrides must fail closed");
        };
        assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "{label}: override error must name cfg(test): {error}"
        );
    }

    for (label, snippet, expected_kept) in [
        (
            "following production block preserved",
            "fn f() {\n    #[cfg(test)] if true { () } { prod_call(); }\n}\n",
            "prod_call",
        ),
        (
            "if let range pattern and turbofish const block",
            "fn f() {\n    #[cfg(test)] if let 1..=3 = x { () } else if foo::<{ 1 }>() { () } else { () } pub fn keep() {}\n}\n",
            "keep",
        ),
        (
            "if cast with static lifetime",
            "fn f() {\n    #[cfg(test)] if x as &'static str == \"\" { () } pub fn keep() {}\n}\n",
            "keep",
        ),
        (
            "if raw match identifier",
            "fn f() {\n    #[cfg(test)] if r#match { () } pub fn keep() {}\n}\n",
            "keep",
        ),
    ] {
        let modules = production_tokens_from_modules(&[("ladybug.rs", snippet)])
            .unwrap_or_else(|error| panic!("{label}: must parse cleanly: {error}"));
        let rendered = modules
            .iter()
            .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            rendered.contains(expected_kept),
            "{label}: expected {expected_kept:?} preserved, got: {rendered}"
        );
    }
}

#[test]
fn cfg_test_match_arm_boundaries_fail_closed() {
    for (label, snippet) in [
        (
            "exact block-bodied match arm repro",
            "match value { #[cfg(test)] None => {} _ => { prod_call(); } }",
        ),
        (
            "guarded match arm",
            "match value { #[cfg(test)] Some(x) if x > 0 => {} _ => { prod_call(); } }",
        ),
        (
            "leading or-pattern match arm",
            "match value { #[cfg(test)] | None | Some(_) => {} _ => { prod_call(); } }",
        ),
        (
            "inline const block pattern arm",
            "match value { #[cfg(test)] const { 1 } => {} _ => { prod_call(); } }",
        ),
        (
            "inline const block or-pattern arm",
            "match value { #[cfg(test)] const { 1 } | const { 2 } => {} _ => { prod_call(); } }",
        ),
        (
            "inline const block guarded arm",
            "match value { #[cfg(test)] const { 1 } if flag => {} _ => { prod_call(); } }",
        ),
        (
            "inline const block range arm",
            "match value { #[cfg(test)] const { 1 }..=const { 2 } => {} _ => { prod_call(); } }",
        ),
        (
            "brace macro pattern arm",
            "match value { #[cfg(test)] pat_mac! {} => {} _ => { prod_call(); } }",
        ),
        (
            "brace macro guarded turbofish arm",
            "match value { #[cfg(test)] pat_mac! {} if foo::<u8, u16>() => { prod_call(); } _ => {} }",
        ),
        (
            "inline const block guarded turbofish arm",
            "match value { #[cfg(test)] const { 1 } if foo::<u8, u16>() => { prod_call(); } _ => {} }",
        ),
        (
            "brace macro guarded qualified path arm",
            "match value { #[cfg(test)] pat_mac! {} if <A<B, C> as Trait>::check() => { prod_call(); } _ => {} }",
        ),
        (
            "comma-terminated match arm",
            "match value { #[cfg(test)] None => 1, _ => { prod_call(); } }",
        ),
    ] {
        let src = format!("fn f() {{\n    {snippet}\n}}\n");
        let Err(error) = production_tokens_from_modules(&[("ladybug.rs", src.as_str())]) else {
            panic!("{label}: production_tokens_from_modules must fail closed");
        };
        assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "{label}: error must name cfg(test): {error}"
        );
        let Err(error) = check_contract_overrides(&[("ladybug.rs", src.as_str())]) else {
            panic!("{label}: check_contract_overrides must fail closed");
        };
        assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "{label}: override error must name cfg(test): {error}"
        );
    }

    for (label, snippet) in [
        (
            "non-test match arm control",
            "fn f() { match value { #[cfg(not(test))] None => {} _ => { prod_call(); } } }",
        ),
        (
            "direct control",
            "fn f() { match value { None => {} _ => { prod_call(); } } }",
        ),
        (
            "nested block control",
            "fn f() { match value { None => { #[cfg(test)] if true {} prod_call(); } _ => {} } }",
        ),
        (
            "sequential if turbofish control",
            "fn f() { #[cfg(test)] if true {} if foo::<u8, u16>() { prod_call(); } }",
        ),
        (
            "sequential if comparison control",
            "fn f() { #[cfg(test)] if true {} if a < b { prod_call(); } }",
        ),
    ] {
        let modules = production_tokens_from_modules(&[("ladybug.rs", snippet)])
            .unwrap_or_else(|error| panic!("{label}: must parse cleanly: {error}"));
        let rendered = modules
            .iter()
            .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            rendered.contains("prod_call"),
            "{label}: expected prod_call preserved, got: {rendered}"
        );
    }
}

#[test]
fn cfg_test_struct_field_comparisons_preserve_following_fields() {
    let tokens_text = |src: &str| {
        let modules = production_tokens_from_modules(&[("ladybug.rs", src)])
            .unwrap_or_else(|error| panic!("scan failed for {src:?}: {error}"));
        modules
            .iter()
            .flat_map(|(_, tokens)| tokens.iter().map(|tok| tok.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ")
    };

    for (label, snippet) in [
        (
            "exact struct-field comparison repro",
            "fn f() { let _ = State { #[cfg(test)] test: 1 < 2, db: prod_call(), active: 2 > 1 }; }",
        ),
        (
            "identifier struct-field comparison",
            "fn f() { let _ = State { #[cfg(test)] test: a < b, db: prod_call(), active: c > d }; }",
        ),
        (
            "true literal control",
            "fn f() { let _ = State { #[cfg(test)] test: true, db: prod_call(), active: 2 > 1 }; }",
        ),
        (
            "turbofish inside struct literal",
            "fn f() { let _ = State { #[cfg(test)] test: foo::<HashMap<u8, u16>>(), db: prod_call() }; }",
        ),
        (
            "contextual union expression guard",
            "fn f() { if union { let _ = State { #[cfg(test)] test: 1 < 2, db: prod_call(), active: 2 > 1 }; } }",
        ),
        (
            "nested struct const array literal",
            "struct Outer { arr: [u8; { let _ = State { #[cfg(test)] test: 1 < 2, db: prod_call(), active: 2 > 1 }; 1 }], }",
        ),
        (
            "enum discriminant struct literal",
            "enum Outer { Disc = { let _ = State { #[cfg(test)] test: 1 < 2, db: prod_call(), active: 2 > 1 }; 1 } }",
        ),
    ] {
        let rendered = tokens_text(snippet);
        assert!(
            rendered.contains("db")
                && rendered.contains("prod_call")
                && !rendered.contains("1 < 2")
                && !rendered.contains("a < b")
                && !rendered.contains("HashMap"),
            "{label}: expected test field stripped and db preserved, got: {rendered}"
        );
    }

    for (label, snippet) in [
        (
            "qualified path in struct field",
            "fn f() { let _ = State { #[cfg(test)] test: <HashMap<u8, u16> as Trait>::VALUE, db: prod_call() }; }",
        ),
        (
            "multi-arg closure in struct field",
            "fn f() { let _ = State { #[cfg(test)] test: |x, y| x + y, db: prod_call() }; }",
        ),
        (
            "closure return type in struct field",
            "fn f() { let _ = State { #[cfg(test)] test: |x| -> HashMap<u8, u16> { x }, db: prod_call() }; }",
        ),
        (
            "bit-shift in struct field",
            "fn f() { let _ = State { #[cfg(test)] test: a << 1, db: prod_call(), active: b >> 1 }; }",
        ),
    ] {
        let Err(error) = production_tokens_from_modules(&[("ladybug.rs", snippet)]) else {
            panic!("{label}: production_tokens_from_modules must fail closed");
        };
        assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "{label}: error must name cfg(test): {error}"
        );
        let Err(error) = check_contract_overrides(&[("ladybug.rs", snippet)]) else {
            panic!("{label}: check_contract_overrides must fail closed");
        };
        assert!(
            error.to_ascii_lowercase().contains("cfg(test)"),
            "{label}: override error must name cfg(test): {error}"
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
        let rendered = tokens_text(snippet);
        assert!(
            rendered.contains(expected_preserved),
            "{label}: expected {expected_preserved:?} preserved, got: {rendered}"
        );
        for needle in forbidden {
            assert!(
                !rendered.contains(needle),
                "{label}: leaked test token {needle:?}: {rendered}"
            );
        }
    }

    let combined = "fn helper<#[cfg(test)] T: Trait<AlphaArg, BetaArg>, U>(#[cfg(test)] field: HashMap<String, usize>, production: U) { let _ = State { #[cfg(test)] test: 1 < 2, db: prod_call(), active: 2 > 1 }; }";
    let rendered = tokens_text(combined);
    assert!(
        rendered.contains("production")
            && rendered.contains("db")
            && rendered.contains("prod_call")
            && !rendered.contains("Trait")
            && !rendered.contains("AlphaArg")
            && !rendered.contains("BetaArg")
            && !rendered.contains("HashMap")
            && !rendered.contains("1 < 2"),
        "combined fixture unexpected projection: {rendered}"
    );
}

#[test]
fn cfg_test_mutually_exclusive_module_declarations_retain_production_children() {
    let broken_override = "impl VectorStore for LadybugStore { fn missing_override(&self) {} }\n";
    let valid_override = "impl VectorStore for LadybugStore { fn nearest_by_raw_distance(&self) {} fn find_active_exact_content(&self) {} }\n";
    let clean_child = "pub fn ok() {}\n";

    for (label, root_src, child_rel) in [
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
        let bad_sources = [("ladybug.rs", root_src), (child_rel, broken_override)];
        let retained = production_tokens_from_modules(&bad_sources)
            .unwrap_or_else(|error| panic!("{label}: production scan failed: {error}"));
        assert!(
            retained.iter().any(|(rel, _)| rel == child_rel),
            "{label}: surviving production declaration must retain {child_rel}"
        );
        let Err(error) = check_contract_overrides(&bad_sources) else {
            panic!("{label}: broken override in retained {child_rel} must be rejected");
        };
        assert!(
            error.contains("must override"),
            "{label}: expected missing override error from retained {child_rel}, got: {error}"
        );
        check_contract_overrides(&[("ladybug.rs", root_src), (child_rel, valid_override)])
            .unwrap_or_else(|error| {
                panic!("{label}: valid override in retained {child_rel} must pass: {error}")
            });

        let clean_sources = [("ladybug.rs", root_src), (child_rel, clean_child)];
        let retained_clean = production_tokens_from_modules(&clean_sources)
            .unwrap_or_else(|error| panic!("{label}: clean scan failed: {error}"));
        assert!(
            retained_clean.iter().any(|(rel, _)| rel == child_rel),
            "{label}: clean {child_rel} must stay retained"
        );
    }

    // Pure test-only declaration remains excluded.
    let test_only = [
        ("ladybug.rs", "pub fn keep() {}\n#[cfg(test)] mod shared;\n"),
        ("ladybug/shared.rs", broken_override),
    ];
    let retained_test_only =
        production_tokens_from_modules(&test_only).expect("test-only scan must succeed");
    assert!(
        retained_test_only
            .iter()
            .all(|(rel, _)| rel != "ladybug/shared.rs"),
        "test-only shared.rs must remain excluded"
    );
    let Err(error) = check_contract_overrides(&[
        ("ladybug.rs", "pub fn keep() {}\n#[cfg(test)] mod shared;\n"),
        ("ladybug/shared.rs", valid_override),
    ]) else {
        panic!("test-only shared.rs must remain excluded from override check");
    };
    assert!(
        error.contains("missing from module tree"),
        "test-only override must report missing impl, got: {error}"
    );

    // Ambiguous inline/external overlap must fail closed.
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
        let Err(error) = production_tokens_from_modules(&sources) else {
            panic!("{label}: ambiguous module ownership must fail closed");
        };
        assert!(
            error.contains("ambiguous"),
            "{label}: expected ambiguous error, got: {error}"
        );
    }

    // Disjoint inline children retain prod_leaf and exclude test_leaf.
    let disjoint = [
        (
            "ladybug.rs",
            "#[cfg(not(test))] mod shared { mod prod_leaf; }\n#[cfg(test)] mod shared { mod test_leaf; }\n",
        ),
        ("ladybug/shared/prod_leaf.rs", clean_child),
        ("ladybug/shared/test_leaf.rs", broken_override),
    ];
    let retained_disjoint =
        production_tokens_from_modules(&disjoint).expect("disjoint scan must succeed");
    assert!(
        retained_disjoint
            .iter()
            .any(|(rel, _)| rel == "ladybug/shared/prod_leaf.rs"),
        "prod_leaf.rs must be retained"
    );
    assert!(
        retained_disjoint
            .iter()
            .all(|(rel, _)| rel != "ladybug/shared/test_leaf.rs"),
        "test_leaf.rs must be excluded"
    );

    // Function-body mod statement must not spoof a module-level production declaration.
    let fn_spoof = [
        (
            "ladybug.rs",
            "fn f() { mod shared; }\n#[cfg(test)] mod shared;\n",
        ),
        ("ladybug/shared.rs", broken_override),
    ];
    let retained_spoof =
        production_tokens_from_modules(&fn_spoof).expect("fn-spoof scan must succeed");
    assert!(
        retained_spoof
            .iter()
            .all(|(rel, _)| rel != "ladybug/shared.rs"),
        "function-body mod must not retain #[cfg(test)] mod shared"
    );
}

#[test]
fn cfg_test_type_position_macro_braces_are_stripped_with_item_body() {
    let valid_override = "impl VectorStore for LadybugStore { fn nearest_by_raw_distance(&self) {} fn find_active_exact_content(&self) {} }";
    let positive_cases = [
        (
            "exact-repro",
            format!("#[cfg(test)] fn helper() -> output_type!{{}} {{ {valid_override} }}\n"),
        ),
        (
            "qualified-spaced",
            format!("#[cfg(test)] fn helper() -> ::foo::bar!  {{ usize }} {{ {valid_override} }}\n"),
        ),
        (
            "raw-ident-nested",
            format!("#[cfg(test)] fn helper() -> r#type! {{ nested {{}} }} {{ {valid_override} }}\n"),
        ),
        (
            "where-clause-fn",
            format!("#[cfg(test)] fn helper<T>() where T: bound_macro!{{}} {{ {valid_override} }}\n"),
        ),
        (
            "struct-where-macro",
            "#[cfg(test)] struct S where T: bound!{} { nearest_by_raw_distance: i32, find_active_exact_content: i32 }\n".to_string(),
        ),
        (
            "impl-trait-and-target-macro",
            format!("#[cfg(test)] impl trait_macro!{{}} for target_macro!{{}} {{ {valid_override} }}\n"),
        ),
        (
            "bodyless-semi",
            "#[cfg(test)] fn helper() -> output_type!{};\n".to_string(),
        ),
        (
            "rust2021-gen-macro",
            format!("#[cfg(test)] fn helper() -> gen!{{}} {{ {valid_override} }}\n"),
        ),
    ];
    for (label, gated_item) in positive_cases {
        let src = format!("{gated_item}pub fn prod_marker() {{}}\n");
        let sources = [("ladybug.rs", src.as_str())];
        let retained = production_tokens_from_modules(&sources)
            .unwrap_or_else(|error| panic!("{label}: scan failed: {error}"));
        let rendered = retained[0]
            .1
            .iter()
            .map(|tok| tok.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            rendered.contains("prod_marker"),
            "{label}: prod_marker must survive: {rendered}"
        );
        assert!(
            !rendered.contains("nearest_by_raw_distance")
                && !rendered.contains("find_active_exact_content"),
            "{label}: leaked test body token: {rendered}"
        );
        if label != "bodyless-semi" && label != "struct-where-macro" {
            let Err(error) = check_contract_overrides(&sources) else {
                panic!("{label}: spoofed override inside #[cfg(test)] body must fail");
            };
            assert!(
                error.contains("missing from module tree"),
                "{label}: expected missing override error, got: {error}"
            );
        }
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
        let retained = production_tokens_from_modules(&sources)
            .unwrap_or_else(|error| panic!("{label}: scan failed: {error}"));
        let rendered = retained[0]
            .1
            .iter()
            .map(|tok| tok.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            rendered.contains("prod_marker"),
            "{label}: following prod_marker was swallowed: {rendered}"
        );
        assert!(
            !rendered.contains("leaked_tok"),
            "{label}: leaked test body token: {rendered}"
        );
    }

    let truncated = [(
        "ladybug.rs",
        "pub fn keep() {}\n#[cfg(test)] fn helper() -> output_type!{}",
    )];
    let Err(error) = production_tokens_from_modules(&truncated) else {
        panic!("bodyless macro-return fn at EOF must fail closed");
    };
    assert!(
        error.contains("malformed"),
        "expected malformed error, got: {error}"
    );
}
