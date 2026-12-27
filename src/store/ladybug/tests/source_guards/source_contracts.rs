use super::guard_tokens::{
    guard_count_sequence, guard_find_sequence, guard_matching_brace_end, guard_tokens,
    guard_tokens_contain, matching_brace_end_in_code, GuardTokKind,
};
use super::production_sources::{production_ladybug_negative_sources, production_ladybug_sources};
use super::source_masking::mask_rust_literals_and_comments;
use super::*;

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
