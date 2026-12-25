use super::*;
use crate::store::ladybug::tests::source_guards::support::part3::{
    is_excluded_module_path, module_child_base, module_logical_depth,
    production_ladybug_negative_sources, production_ladybug_sources,
    strip_cfg_test_modules_from_code_with_macro_mode_and_prod,
};
use crate::store::ladybug::tests::source_guards::support::{
    read_ladybug_module_tree, rust_literal_end, strip_rust_comments,
};

pub(in crate::store::ladybug::tests) fn production_ladybug_sources_with_macro_mode(
    modules: &[(String, String)],
    strip_opaque_macros: bool,
) -> Result<Vec<(String, String)>, String> {
    if modules.is_empty() {
        return Err("no Ladybug module sources found".to_string());
    }
    let mut order: Vec<usize> = (0..modules.len()).collect();
    order.sort_by(|&a, &b| {
        module_logical_depth(&modules[a].0)
            .cmp(&module_logical_depth(&modules[b].0))
            .then_with(|| modules[a].0.cmp(&modules[b].0))
    });
    let mut retained: Vec<(usize, String, String)> = Vec::new();
    let mut excluded: Vec<String> = Vec::new();
    let mut allowed: Vec<String> = Vec::new();
    if let Some(&root_idx) = order.first() {
        allowed.push(modules[root_idx].0.clone());
    }
    for idx in order {
        let (rel, src) = &modules[idx];
        if is_excluded_module_path(rel, &excluded) {
            continue;
        }
        if !allowed.iter().any(|allowed_rel| allowed_rel == rel) {
            return Err(format!(
                "orphan module file {rel}: not declared by any reachable module"
            ));
        }
        let commented = strip_rust_comments(src).map_err(|error| format!("{rel}: {error}"))?;
        let (code, external, prod_external) =
            strip_cfg_test_modules_from_code_with_macro_mode_and_prod(
                &commented,
                strip_opaque_macros,
            )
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
        if !code.trim().is_empty() {
            retained.push((idx, rel.clone(), code));
        }
    }
    if retained.is_empty() {
        return Err("no production Ladybug module sources found".to_string());
    }
    retained.sort_by_key(|(idx, _, _)| *idx);
    Ok(retained
        .into_iter()
        .map(|(_, rel, code)| (rel, code))
        .collect())
}

pub(in crate::store::ladybug::tests) fn production_ladybug_source_from_tree(
    root_file: &std::path::Path,
) -> Result<String, String> {
    let modules = read_ladybug_module_tree(root_file)?;
    let production = production_ladybug_sources(&modules)?;
    Ok(production
        .into_iter()
        .map(|(_, code)| code)
        .collect::<Vec<_>>()
        .join("\n"))
}

pub(in crate::store::ladybug::tests) fn production_ladybug_negative_source_from_tree(
    root_file: &std::path::Path,
) -> Result<String, String> {
    let modules = read_ladybug_module_tree(root_file)?;
    let production = production_ladybug_negative_sources(&modules)?;
    Ok(production
        .into_iter()
        .map(|(_, code)| code)
        .collect::<Vec<_>>()
        .join("\n"))
}

pub(in crate::store::ladybug::tests) fn mask_rust_literals_and_comments(
    src: &str,
) -> Result<String, String> {
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                out.push(b' ');
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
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
            for &byte in &bytes[start..i] {
                out.push(if byte == b'\n' { b'\n' } else { b' ' });
            }
            continue;
        }
        if let Some(end) = rust_literal_end(bytes, i)? {
            for &byte in &bytes[i..end] {
                out.push(if byte == b'\n' { b'\n' } else { b' ' });
            }
            i = end;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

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

pub(in crate::store::ladybug::tests) fn check_for_testing_uses_small_max_db_size(
    production: &str,
) -> Result<(), String> {
    let code = mask_rust_literals_and_comments(production)?;
    let signature_prefix = "pub fn for_testing";
    let mut search_from = 0usize;
    let start = loop {
        let relative = code[search_from..]
            .find(signature_prefix)
            .ok_or_else(|| "for_testing exists in the production module tree".to_string())?;
        let candidate = search_from + relative;
        let after = candidate + signature_prefix.len();
        let boundary_ok = match code.as_bytes().get(after) {
            Some(&byte) => !(byte.is_ascii_alphanumeric() || byte == b'_'),
            None => true,
        };
        if boundary_ok {
            break candidate;
        }
        search_from = after;
    };
    let open = code[start..]
        .find('{')
        .map(|offset| start + offset)
        .ok_or_else(|| "for_testing body not found in the production module tree".to_string())?;
    let close = matching_brace_end_in_code(&code, open)
        .ok_or_else(|| "unclosed for_testing body in the production module tree".to_string())?;
    let body = &code[open..close];
    if !body.contains(".max_db_size(max_db_size)") {
        return Err("for_testing must shrink max_db_size below the C++ default \
                 (8 TiB on Linux x64); parallel test opens trip the mmap limit \
                 -- task neurostrata-c8te regression guard"
            .to_string());
    }
    if !body.contains(".buffer_pool_size(buffer_pool_size)") {
        return Err("for_testing must cap buffer_pool_size for parallel tests".to_string());
    }
    if !body.contains("Self::with_system_config") {
        return Err("end of for_testing call found in the production module tree".to_string());
    }
    Ok(())
}

pub(in crate::store::ladybug::tests) fn write_temp_ladybug_tree(
    label: &str,
    files: &[(&str, &str)],
) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "ns-ladybug-inline-guard-{}-{}-{}",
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

pub(in crate::store::ladybug::tests) const WAL_RECOVERY_NEEDLES: &[&str] = &[
    "enableChecksums",
    "strict_wal_verification",
    "unverified_replay_config_for",
    "classify_pair",
    "disposition",
    "verifying_config()",
    "CHECKPOINT;",
    "preserve_wal_pair",
    "preserve_wal_side",
    "force_checkpoint_on_close=false",
    "consumed_sides(",
    ".consumed(",
    "lenient_failure_action(",
    "clean_foreign_action(",
    "release_handle(",
    "allocate_wal_artifact_path(&target, \"corrupted\")",
    "std::fs::rename",
];

/// Comment-stripped, production-only source census for the recovery-arm
/// funnel (the table rows and runtime opener probes are checked separately).
pub(in crate::store::ladybug::tests) fn check_wal_recovery_source_contract(
    production: &str,
) -> Result<(), String> {
    check_wal_recovery_source_contract_with_negative(production, production)
}

pub(in crate::store::ladybug::tests) fn check_wal_recovery_source_contract_with_negative(
    positive: &str,
    negative: &str,
) -> Result<(), String> {
    let tokens = guard_tokens(positive)?;
    let negative_tokens = guard_tokens(negative)?;
    // 1. Every production open goes through the table's shared opener,
    // and the shared opener contains exactly that one open.
    let opener_at = guard_find_sequence(&tokens, "fn open_in_mode(")
        .ok_or_else(|| "the shared opener is defined".to_string())?;
    let opener_body_open = match (opener_at..tokens.len()).find(|&idx| {
        tokens[idx].kind == GuardTokKind::Punct
            && (tokens[idx].text == "{" || tokens[idx].text == ";")
    }) {
        Some(idx) if tokens[idx].text == "{" => idx,
        Some(_) => {
            return Err("the shared opener must have a body (declaration only)".to_string());
        }
        None => return Err("the shared opener body is missing".to_string()),
    };
    let opener_body_close = guard_matching_brace_end(&tokens, opener_body_open)
        .ok_or_else(|| "the shared opener body is unclosed".to_string())?;
    let opener_body = &tokens[opener_body_open + 1..opener_body_close - 1];
    let inside_open_count = guard_count_sequence(opener_body, "Database::new");
    let positive_open_count = guard_count_sequence(&tokens, "Database::new");
    let negative_open_count = guard_count_sequence(&negative_tokens, "Database::new");
    let negative_inside_open_count = if let Some(negative_opener_at) =
        guard_find_sequence(&negative_tokens, "fn open_in_mode(")
    {
        let negative_body_open = (negative_opener_at..negative_tokens.len()).find(|&idx| {
            negative_tokens[idx].kind == GuardTokKind::Punct
                && (negative_tokens[idx].text == "{" || negative_tokens[idx].text == ";")
        });
        match negative_body_open {
            Some(idx) if negative_tokens[idx].text == "{" => {
                match guard_matching_brace_end(&negative_tokens, idx) {
                    Some(close) => {
                        guard_count_sequence(&negative_tokens[idx + 1..close - 1], "Database::new")
                    }
                    None => inside_open_count,
                }
            }
            _ => inside_open_count,
        }
    } else {
        inside_open_count
    };
    let total_open_count = positive_open_count.max(negative_open_count);
    let reported_inside_count = if inside_open_count == 0 {
        0
    } else {
        inside_open_count.max(negative_inside_open_count)
    };
    let outside_open_count = total_open_count.saturating_sub(reported_inside_count);
    if inside_open_count != 1 || negative_inside_open_count > 1 || outside_open_count != 0 {
        return Err(format!(
                "every production open must go through the arm table's shared opener, found {total_open_count} occurrence(s) ({reported_inside_count} inside open_in_mode, {outside_open_count} outside)"
            ));
    }

    // 2. Every arm is dispatched in the funnel, not merely listed.
    for arm in RECOVERY_ARMS.iter() {
        let path = format!("RecoveryArmId::{:?}", arm.id);
        if guard_count_sequence(&tokens, &path) < 2 {
            return Err(format!(
                "the arm {} must be dispatched in the funnel, not only listed in the table",
                arm.name
            ));
        }
    }

    // 5. The funnel's behaviour, read from tokenized code and not from a
    // comment or an unrelated string literal.
    for needle in WAL_RECOVERY_NEEDLES {
        if !guard_tokens_contain(&tokens, needle) {
            return Err(format!(
                "the funnel must contain {needle} in code, not in a comment or string literal"
            ));
        }
    }
    if guard_count_sequence(&tokens, "SideSet::BOTH") > 0
        || guard_count_sequence(&negative_tokens, "SideSet::BOTH") > 0
    {
        return Err("no arm may mark both sides consumed (#207)".to_string());
    }
    Ok(())
}

pub(in crate::store::ladybug::tests) fn check_wal_recovery_modules_contract(
    modules: &[(String, String)],
) -> Result<(), String> {
    let positive = production_ladybug_sources(modules)?
        .into_iter()
        .map(|(_, code)| code)
        .collect::<Vec<_>>()
        .join("\n");
    let negative = production_ladybug_negative_sources(modules)?
        .into_iter()
        .map(|(_, code)| code)
        .collect::<Vec<_>>()
        .join("\n");
    check_wal_recovery_source_contract_with_negative(&positive, &negative)
}

pub(in crate::store::ladybug::tests) fn wal_recovery_source_fixture() -> String {
    let mut src = String::from(
            "fn open_in_mode(mode: ArmMode, request: &ArmRequest) -> Result<Database> {\n    Ok(Database::new(request.local_path, config)?)\n}\n",
        );
    for arm in RECOVERY_ARMS.iter() {
        let path = format!("RecoveryArmId::{:?}", arm.id);
        src.push_str(&format!(
            "const _: () = |arm| {{ let _ = {path}; let _ = {path}; }};\n"
        ));
    }
    for needle in WAL_RECOVERY_NEEDLES {
        match *needle {
            "enableChecksums" => src.push_str("let _ = err_msg.contains(\"enableChecksums\");\n"),
            "CHECKPOINT;" => {
                src.push_str("let _ = conn.query(\"CHECKPOINT;\");\n");
            }
            "force_checkpoint_on_close=false" => {
                src.push_str("let _ = conn.query(\"CALL force_checkpoint_on_close=false\");\n")
            }
            _ => src.push_str(&format!("let _ = {needle};\n")),
        }
    }
    src
}
