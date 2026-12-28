//! Documentation Manifest & Surface-Diff Gate.
//!
//! Consumes the pluggable workflow connector for the changed-surface set and
//! evaluates the 3-tier Documentation Manifest (`docs/manifest.json`).

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocTierSpec {
    pub dir: String,
    pub description: String,
    #[serde(default)]
    pub required_files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocTiers {
    pub vision: DocTierSpec,
    pub features_api: DocTierSpec,
    pub extend: DocTierSpec,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SurfaceDocRule {
    pub id: String,
    pub tier: String,
    #[serde(default)]
    pub watch_paths: Vec<String>,
    pub target_doc: String,
    #[serde(default)]
    pub required_headings: Vec<String>,
    #[serde(default)]
    pub required_tokens: Vec<String>,
    #[serde(default)]
    pub require_co_change_on_touch: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocManifest {
    pub schema_version: u32,
    #[serde(default)]
    pub allowed_root_files: Vec<String>,
    pub tiers: DocTiers,
    #[serde(default)]
    pub support_dirs: Vec<String>,
    #[serde(default)]
    pub prohibited_filename_substrings: Vec<String>,
    #[serde(default)]
    pub surface_rules: Vec<SurfaceDocRule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocViolation {
    pub rule_id: String,
    pub kind: String,
    pub path: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocGateReport {
    pub passed: bool,
    pub connector_id: String,
    pub checked_tiers: usize,
    pub checked_rules: usize,
    pub changed_paths: Vec<String>,
    pub violations: Vec<DocViolation>,
}

pub fn load_manifest(root: &Path) -> Result<DocManifest> {
    let manifest_path = root.join("docs").join("manifest.json");
    let json = std::fs::read_to_string(&manifest_path)?;
    Ok(serde_json::from_str(&json)?)
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_files_recursive(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

/// Markdown files under `docs/` (including `support_dirs`) subject to the
/// machine-path content rule.
///
/// Inside a git worktree (`root.join(".git").exists()`), only git-tracked
/// markdown files under `docs/` are scanned so an untracked local scratch file
/// never blocks the gate. Outside a git worktree (temp-dir unit tests), every
/// markdown file under `docs/` is scanned.
fn collect_doc_markdown_files(root: &Path) -> Vec<std::path::PathBuf> {
    let tracked: Option<std::collections::BTreeSet<String>> = if root.join(".git").exists() {
        std::process::Command::new("git")
            .args(["ls-files", "--", "docs"])
            .current_dir(root)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .map(|line| line.trim().replace('\\', "/"))
                    .filter(|line| !line.is_empty())
                    .collect()
            })
    } else {
        None
    };

    let mut files = Vec::new();
    collect_files_recursive(&root.join("docs"), &mut files);
    files
        .into_iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
        .filter(|p| {
            let Some(tracked) = &tracked else {
                return true;
            };
            let Ok(rel) = p.strip_prefix(root) else {
                return false;
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            tracked.contains(&rel)
        })
        .collect()
}

/// Extracts public surface identifiers (CLI `#[command(name = "...")]` subcommands,
/// MCP `"name": "neurostrata_..."` tool identifiers, and `pub trait <Name>` declarations)
/// from added diff lines or source text.
pub fn extract_public_surface_identifiers(text: &str) -> Vec<String> {
    let mut idents = std::collections::BTreeSet::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(idx) = trimmed.find("#[command(name = \"") {
            let rest = &trimmed[idx + "#[command(name = \"".len()..];
            if let Some(end) = rest.find('"') {
                let name = &rest[..end];
                if !name.is_empty() && name != "neurostrata-mcp" {
                    idents.insert(name.to_string());
                }
            }
        }
        if let Some(idx) = trimmed.find("\"name\": \"neurostrata_") {
            let rest = &trimmed[idx + "\"name\": \"".len()..];
            if let Some(end) = rest.find('"') {
                let name = &rest[..end];
                if !name.is_empty() {
                    idents.insert(name.to_string());
                }
            }
        }
        if let Some(idx) = trimmed.find("pub trait ") {
            let rest = &trimmed[idx + "pub trait ".len()..];
            let ident: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !ident.is_empty() && ident != "AsAny" {
                idents.insert(ident);
            }
        }
    }
    idents.into_iter().collect()
}

/// The old path of `rel_path` when the range renames it. Reads `-z` records
/// (`R<score>`, old, new), whose names git never quotes.
fn rename_source(root: &Path, range: &str, rel_path: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args([
            "diff",
            "--no-color",
            "-M",
            "-z",
            "--name-status",
            "--diff-filter=R",
            range,
        ])
        .current_dir(root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let fields: Vec<&str> = text.split('\0').collect();
    fields
        .chunks(3)
        .find(|record| record.len() == 3 && record[2] == rel_path)
        .map(|record| record[1].to_string())
}

fn watched_added_lines(root: &Path, rel_path: &str) -> String {
    if root.join(".git").exists() {
        let tracked = std::process::Command::new("git")
            .args([
                "--literal-pathspecs",
                "ls-files",
                "--error-unmatch",
                "--",
                rel_path,
            ])
            .current_dir(root)
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
        let mut added = Vec::new();
        // Shared committed baseline (connector::committed_diff_range):
        // merge-base(origin/main, HEAD)..HEAD, else @{u}..HEAD, else no
        // committed range — deliberately no silent HEAD~1..HEAD degradation.
        let range = crate::workflow::connector::committed_diff_range(root);
        // The committed range (when known), then HEAD against the working
        // tree. Each comparison finds its own rename source: a name renamed
        // away in the commits may be reused by an unrelated working file.
        let comparisons: Vec<&str> = range.as_deref().into_iter().chain(["HEAD"]).collect();
        let mut failed = false;
        for spec in comparisons {
            let mut args: Vec<String> = [
                "--literal-pathspecs",
                "diff",
                "--no-color",
                "-U0",
                "-M",
                spec,
                "--",
            ]
            .map(String::from)
            .to_vec();
            if let Some(source) = rename_source(root, spec, rel_path) {
                // Both endpoints are required for Git to recognize pure renames.
                args.push(source);
            }
            args.push(rel_path.to_string());
            match std::process::Command::new("git")
                .args(&args)
                .current_dir(root)
                .output()
            {
                Ok(out) if out.status.success() => {
                    for line in String::from_utf8_lossy(&out.stdout).lines() {
                        if line.starts_with('+') && !line.starts_with("+++") {
                            added.push(line[1..].to_string());
                        }
                    }
                }
                _ => failed = true,
            }
        }
        // Successful Git inspection is authoritative, including deletion-only
        // diffs. If any comparison failed, the whole file counts, together
        // with what the comparisons that worked found (a line the commits
        // added may be gone from the working file). New/untracked files fall
        // back to the whole file.
        if tracked && !failed {
            return added.join("\n");
        }
        if failed {
            added.push(std::fs::read_to_string(root.join(rel_path)).unwrap_or_default());
            return added.join("\n");
        }
    }
    std::fs::read_to_string(root.join(rel_path)).unwrap_or_default()
}

/// An integration test file: under the repository's top-level `tests/`
/// directory, which is never built into the binary. A `tests.rs` or
/// `tests/` under `src/` is not enough: it is test code only if its `mod`
/// declaration is `#[cfg(test)]`.
fn is_test_path(rel_path: &str) -> bool {
    let mut parts = rel_path.split(['/', '\\']);
    parts.next() == Some("tests") && parts.next().is_some()
}

/// `text` with comments and string/char literals blanked to spaces (newlines
/// kept, so line numbers hold). `None` when a literal or comment never ends.
fn mask_rust_literals(text: &str) -> Option<Vec<char>> {
    let c: Vec<char> = text.chars().collect();
    let mut out = c.clone();
    let blank = |out: &mut Vec<char>, from: usize, to: usize| {
        for ch in &mut out[from..to] {
            if *ch != '\n' {
                *ch = ' ';
            }
        }
    };
    let ident = |i: usize| i > 0 && (c[i - 1].is_alphanumeric() || c[i - 1] == '_');
    let mut i = 0;
    while i < c.len() {
        let start = i;
        if c[i] == '/' && c.get(i + 1) == Some(&'/') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if c[i] == '/' && c.get(i + 1) == Some(&'*') {
            let mut depth = 0usize;
            loop {
                match (c.get(i), c.get(i + 1)) {
                    (Some('/'), Some('*')) => (depth, i) = (depth + 1, i + 2),
                    (Some('*'), Some('/')) => (depth, i) = (depth - 1, i + 2),
                    (Some(_), _) => i += 1,
                    (None, _) => return None,
                }
                if depth == 0 {
                    break;
                }
            }
        } else if c[i] == 'r'
            && (!ident(i) || (matches!(c[i - 1], 'b' | 'c') && !ident(i - 1)))
            && matches!(c.get(i + 1), Some('"') | Some('#'))
        {
            let mut j = i + 1;
            while c.get(j) == Some(&'#') {
                j += 1;
            }
            if c.get(j) != Some(&'"') {
                i += 1;
                continue;
            }
            let hashes = j - i - 1;
            i = j + 1;
            loop {
                if i >= c.len() {
                    return None;
                }
                if c[i] == '"' && (1..=hashes).all(|k| c.get(i + k) == Some(&'#')) {
                    i += 1 + hashes;
                    break;
                }
                i += 1;
            }
        } else if c[i] == '"' {
            i += 1;
            loop {
                match c.get(i) {
                    Some('\\') => i += 2,
                    Some('"') => break,
                    Some(_) => i += 1,
                    None => return None,
                }
            }
            i += 1;
        } else if c[i] == '\'' {
            if c.get(i + 1) == Some(&'\\') {
                // Past the quote, backslash and escaped char (which may be `'`).
                i += 3;
                while i < c.len() && c[i] != '\'' {
                    i += 1;
                }
                if i >= c.len() {
                    return None;
                }
                i += 1;
            } else if c.get(i + 2) == Some(&'\'') {
                i += 3;
            } else {
                // A lifetime or label, not a literal.
                i += 1;
                continue;
            }
        } else {
            i += 1;
            continue;
        }
        blank(&mut out, start, i.min(c.len()));
    }
    Some(out)
}

/// 1-based inclusive line ranges strictly inside the body of a
/// `#[cfg(test)] mod <name> { ... }` test module: the lines after the one
/// holding its `{` and before the one holding the matching `}`. Only test
/// modules count, not other `#[cfg(test)]` items, so the header never holds
/// generics or expressions to misread. The attribute, the `mod` line and the
/// closing line are never inside a range. A module counts only when its `{`
/// ends its line and its `}` stands alone on its line, so every line outside
/// the ranges keeps its meaning. It counts only at the top level of the file
/// with no attribute before `#[cfg(test)]`: inside a macro definition or
/// call, or under an attribute macro, the attribute may not apply. `None`
/// when any bracket in the file is unmatched.
fn cfg_test_line_ranges(text: &str) -> Option<Vec<(usize, usize)>> {
    const ATTR: &str = "#[cfg(test)]";
    let masked = mask_rust_literals(text)?;
    let len = masked.len();
    let line_of = |idx: usize| 1 + masked[..idx].iter().filter(|&&ch| ch == '\n').count();
    let skip_ws = |mut j: usize| {
        while j < len && masked[j].is_whitespace() {
            j += 1;
        }
        j
    };
    let word_at = |j: usize| -> String {
        masked[j.min(len)..]
            .iter()
            .take_while(|ch| ch.is_alphanumeric() || **ch == '_')
            .collect()
    };
    // Index just past the bracket that closes the one at `j`.
    let past_group = |mut j: usize, open: char, close: char| -> Option<usize> {
        let mut depth = 0usize;
        loop {
            match masked.get(j) {
                Some(&ch) if ch == open => depth += 1,
                Some(&ch) if ch == close => depth -= 1,
                Some(_) => {}
                None => return None,
            }
            j += 1;
            if depth == 0 {
                return Some(j);
            }
        }
    };
    // Bracket depth at each position; every bracket must close with its own
    // kind, or the file is not classified.
    let mut depth_at = vec![0usize; len];
    let mut stack: Vec<char> = Vec::new();
    for (k, &ch) in masked.iter().enumerate() {
        depth_at[k] = stack.len();
        match ch {
            '(' => stack.push(')'),
            '[' => stack.push(']'),
            '{' => stack.push('}'),
            ')' | ']' | '}' => {
                let expected = stack.pop();
                if expected != Some(ch) {
                    return None;
                }
            }
            _ => {}
        }
    }
    if !stack.is_empty() {
        return None;
    }
    // Only whitespace between `from` and the end of its line (or `to` and
    // the start of its line, walking back).
    let blank_to_eol = |from: usize| {
        masked[from..]
            .iter()
            .take_while(|&&ch| ch != '\n')
            .all(|ch| ch.is_whitespace())
    };
    let blank_from_bol = |to: usize| {
        masked[..to]
            .iter()
            .rev()
            .take_while(|&&ch| ch != '\n')
            .all(|ch| ch.is_whitespace())
    };
    let attr: Vec<char> = ATTR.chars().collect();
    let mut ranges = Vec::new();
    let mut i = 0;
    while i + attr.len() <= len {
        if masked[i..i + attr.len()] != attr[..] {
            i += 1;
            continue;
        }
        let after_attribute = masked[..i].iter().rev().find(|ch| !ch.is_whitespace()) == Some(&']');
        if depth_at[i] > 0 || after_attribute {
            i += 1;
            continue;
        }
        let mut j = skip_ws(i + attr.len());
        while masked.get(j) == Some(&'#') && masked.get(j + 1) == Some(&'[') {
            j = skip_ws(past_group(j + 1, '[', ']')?);
        }
        if word_at(j) == "pub" {
            j = skip_ws(j + 3);
            if masked.get(j) == Some(&'(') {
                j = skip_ws(past_group(j, '(', ')')?);
            }
        }
        // `mod`, whitespace, a name, then the body's `{`.
        let after_mod = j + 3;
        let is_mod =
            word_at(j) == "mod" && masked.get(after_mod).is_some_and(|ch| ch.is_whitespace());
        let name = if is_mod {
            word_at(skip_ws(after_mod))
        } else {
            String::new()
        };
        let open = skip_ws(skip_ws(after_mod) + name.chars().count());
        if name.is_empty() || masked.get(open) != Some(&'{') {
            i += attr.len();
            continue;
        }
        let end = past_group(open, '{', '}')?;
        let (open_line, close_line) = (line_of(open), line_of(end - 1));
        let own_lines = blank_to_eol(open + 1) && blank_from_bol(end - 1) && blank_to_eol(end);
        if own_lines && close_line > open_line + 1 {
            ranges.push((open_line + 1, close_line - 1));
        }
        i = end;
    }
    Some(ranges)
}

/// `text` without the lines inside its test-module bodies: the code that is
/// built outside tests. `None` when the text cannot be classified.
fn production_lines(text: &str) -> Option<Vec<&str>> {
    let ranges = cfg_test_line_ranges(text)?;
    Some(
        text.lines()
            .enumerate()
            .filter(|(i, _)| !ranges.iter().any(|&(a, b)| a <= i + 1 && *i < b))
            .map(|(_, line)| line)
            .collect(),
    )
}

/// Whether every change to `rel_path` on the branch is test-only, so it
/// does not count as a touch of the public surface (task neurostrata-yayj):
/// a test file, or a `.rs` file whose code outside its `#[cfg(test)] mod`
/// bodies is line-for-line the same before and after. Comparing what is left
/// (not where the changed lines sit) also catches an edit that moves code
/// into or out of a test module. The committed change (base against HEAD)
/// and any uncommitted edit on top (HEAD against the working tree) are
/// judged apart, so neither can hide the other; with no committed range only
/// the uncommitted edit is judged. Anything that cannot be classified for
/// sure, including an added or deleted file, counts as a real change.
fn change_is_test_only(root: &Path, rel_path: &str) -> bool {
    if !is_test_path(rel_path) && !rel_path.ends_with(".rs") {
        return false;
    }
    let range = crate::workflow::connector::committed_diff_range(root);
    let base = match range.as_deref() {
        Some(range) => match range.split("..").next().filter(|b| !b.is_empty()) {
            Some(base) => Some(base),
            None => return false,
        },
        None => None,
    };
    // A revision's copy of the file; `None` is the working tree.
    let text_at = |rev: Option<&str>| match rev {
        Some(rev) => std::process::Command::new("git")
            .args(["show", "--no-color", &format!("{rev}:{rel_path}")])
            .current_dir(root)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok()),
        None => std::fs::read_to_string(root.join(rel_path)).ok(),
    };
    let committed = base.map(|base| (Some(base), Some("HEAD")));
    let mut changed = false;
    for (old_rev, new_rev) in committed.into_iter().chain([(Some("HEAD"), None)]) {
        let (Some(old), Some(new)) = (text_at(old_rev), text_at(new_rev)) else {
            return false;
        };
        if old.lines().eq(new.lines()) {
            continue;
        }
        changed = true;
        // A modified integration test file is test code as a whole.
        if is_test_path(rel_path) {
            continue;
        }
        match (production_lines(&old), production_lines(&new)) {
            (Some(a), Some(b)) if a == b => {}
            _ => return false,
        }
    }
    changed
}

pub fn evaluate_doc_gate(
    root: &Path,
    changed_paths_override: Option<Vec<String>>,
) -> DocGateReport {
    // The doc gate is a trust-bearing consumer (PR #206 V-3): its changed
    // set must be observed by the Git connector, never declared by a
    // repo-supplied manifest connector.
    use crate::workflow::connector::WorkflowConnector as _;
    let connector = crate::workflow::connector::GitWorkflowConnector;
    let changed_paths = changed_paths_override.unwrap_or_else(|| connector.changed_paths(root));

    let mut violations: Vec<DocViolation> = Vec::new();
    let checked_tiers: usize;
    let checked_rules: usize;

    // 3. Load docs/manifest.json; missing or invalid JSON fails the gate.
    let manifest = match load_manifest(root) {
        Ok(m) => m,
        Err(e) => {
            return DocGateReport {
                passed: false,
                connector_id: connector.connector_id().to_string(),
                checked_tiers: 0,
                checked_rules: 0,
                changed_paths,
                violations: vec![DocViolation {
                    rule_id: "manifest".to_string(),
                    kind: "missing_or_invalid_manifest".to_string(),
                    path: "docs/manifest.json".to_string(),
                    detail: format!("docs/manifest.json missing or invalid: {e}"),
                }],
            };
        }
    };

    // 4. Tier layout hygiene: only tier + support subdirectories and
    //    allowed_root_files may live directly under docs/.
    let docs_root = root.join("docs");
    let mut hygiene_failed = false;
    for entry in std::fs::read_dir(&docs_root).into_iter().flatten() {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            let allowed = manifest.tiers.vision.dir.ends_with(&name)
                || manifest.tiers.features_api.dir.ends_with(&name)
                || manifest.tiers.extend.dir.ends_with(&name)
                || manifest.support_dirs.iter().any(|d| d.ends_with(&name));
            if !allowed {
                hygiene_failed = true;
                violations.push(DocViolation {
                    rule_id: "tier-layout".to_string(),
                    kind: "unclassified_docs_directory".to_string(),
                    path: path.to_string_lossy().to_string(),
                    detail: format!("unclassified docs directory '{}' at docs/ root", name),
                });
            }
        } else if path.is_file() {
            if !manifest.allowed_root_files.iter().any(|f| f == &name) {
                hygiene_failed = true;
                violations.push(DocViolation {
                    rule_id: "tier-layout".to_string(),
                    kind: "unclassified_root_file".to_string(),
                    path: path.to_string_lossy().to_string(),
                    detail: format!("unclassified docs file '{}' at docs/ root", name),
                });
            }
        }
    }

    // 5. Prohibited filename substrings (competitor naming) recursively across docs/.
    let mut all_doc_files = Vec::new();
    collect_files_recursive(&docs_root, &mut all_doc_files);
    for path in all_doc_files {
        let Some(fname) = path.file_name() else {
            continue;
        };
        let name = fname.to_string_lossy().to_lowercase();
        if let Some(sub) = manifest
            .prohibited_filename_substrings
            .iter()
            .find(|s| name.contains(&s.to_lowercase()))
        {
            hygiene_failed = true;
            violations.push(DocViolation {
                rule_id: "competitor-naming".to_string(),
                kind: "prohibited_filename".to_string(),
                path: path.to_string_lossy().to_string(),
                detail: format!("prohibited filename substring '{}'", sub),
            });
        }
    }

    // 5b. No maintainer machine paths in any tracked doc under docs/ (including
    // support_dirs such as docs/superpowers/ and docs/releases/).
    const MACHINE_PATH_NEEDLES: [&str; 2] = ["/home/kenton", "/tmp/opencode"];
    for path in collect_doc_markdown_files(root) {
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let found: Vec<&str> = MACHINE_PATH_NEEDLES
            .iter()
            .copied()
            .filter(|needle| content.contains(needle))
            .collect();
        if found.is_empty() {
            continue;
        }
        hygiene_failed = true;
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .to_string();
        violations.push(DocViolation {
            rule_id: "machine-path".to_string(),
            kind: "maintainer_machine_path".to_string(),
            path: rel.clone(),
            detail: format!(
                "maintainer machine path(s) {:?} found in tracked doc '{}'",
                found, rel
            ),
        });
    }

    if hygiene_failed {
        return DocGateReport {
            passed: false,
            connector_id: connector.connector_id().to_string(),
            checked_tiers: 0,
            checked_rules: 0,
            changed_paths,
            violations,
        };
    }

    // 6. Check all 3 tiers.
    checked_tiers = 3;
    for (tier_name, tier_spec) in [
        ("vision", &manifest.tiers.vision),
        ("features_api", &manifest.tiers.features_api),
        ("extend", &manifest.tiers.extend),
    ] {
        let tier_dir = root.join(&tier_spec.dir);
        if !tier_dir.exists() {
            violations.push(DocViolation {
                rule_id: tier_name.to_string(),
                kind: "missing_required_tier_file".to_string(),
                path: tier_dir.to_string_lossy().to_string(),
                detail: format!("tier directory '{}' missing", tier_spec.dir),
            });
            continue;
        }
        for required_file in &tier_spec.required_files {
            let file_path = if required_file.starts_with("docs/") {
                root.join(required_file)
            } else {
                tier_dir.join(required_file)
            };
            let len = file_path.metadata().map(|m| m.len()).unwrap_or(0);
            if !file_path.exists() || len == 0 {
                violations.push(DocViolation {
                    rule_id: tier_name.to_string(),
                    kind: "missing_required_tier_file".to_string(),
                    path: file_path.to_string_lossy().to_string(),
                    detail: format!("required file '{}' missing or empty", required_file),
                });
            }
        }
    }

    // 7. Evaluate surface rules.
    checked_rules = manifest.surface_rules.len();
    for rule in &manifest.surface_rules {
        if !["vision", "features_api", "extend"].contains(&rule.tier.as_str()) {
            violations.push(DocViolation {
                rule_id: rule.id.clone(),
                kind: "tier_boundary_mismatch".to_string(),
                path: String::new(),
                detail: format!("invalid tier '{}' in surface rule {}", rule.tier, rule.id),
            });
            continue;
        }
        let expected_prefix = match rule.tier.as_str() {
            "vision" => manifest.tiers.vision.dir.as_str(),
            "features_api" => manifest.tiers.features_api.dir.as_str(),
            _ => manifest.tiers.extend.dir.as_str(),
        };
        if !rule.target_doc.starts_with(expected_prefix) {
            violations.push(DocViolation {
                rule_id: rule.id.clone(),
                kind: "tier_boundary_mismatch".to_string(),
                path: rule.target_doc.clone(),
                detail: format!(
                    "surface rule {} target_doc '{}' outside tier {}",
                    rule.id, rule.target_doc, rule.tier
                ),
            });
            continue;
        }
        let target_doc_path = if rule.target_doc.starts_with("docs/") {
            root.join(&rule.target_doc)
        } else {
            root.join("docs").join(&rule.target_doc)
        };
        let target_len = target_doc_path.metadata().map(|m| m.len()).unwrap_or(0);
        if !target_doc_path.exists() || target_len == 0 {
            violations.push(DocViolation {
                rule_id: rule.id.clone(),
                kind: "missing_target_doc".to_string(),
                path: target_doc_path.to_string_lossy().to_string(),
                detail: format!("target_doc '{}' missing or empty", rule.target_doc),
            });
            continue;
        }
        let content = std::fs::read_to_string(&target_doc_path).unwrap_or_default();
        for heading in &rule.required_headings {
            if !content.contains(heading) {
                violations.push(DocViolation {
                    rule_id: rule.id.clone(),
                    kind: "missing_required_heading".to_string(),
                    path: target_doc_path.to_string_lossy().to_string(),
                    detail: format!(
                        "required heading '{}' missing in {}",
                        heading, rule.target_doc
                    ),
                });
            }
        }
        for token in &rule.required_tokens {
            if !content.contains(token) {
                violations.push(DocViolation {
                    rule_id: rule.id.clone(),
                    kind: "missing_required_token".to_string(),
                    path: target_doc_path.to_string_lossy().to_string(),
                    detail: format!("required token '{}' missing in {}", token, rule.target_doc),
                });
            }
        }
        for cp in &changed_paths {
            let matches_watch = rule
                .watch_paths
                .iter()
                .any(|wp| cp == wp || cp.starts_with(wp));
            if matches_watch {
                let added = watched_added_lines(root, cp);
                for ident in extract_public_surface_identifiers(&added) {
                    if !content.contains(&ident) {
                        violations.push(DocViolation {
                            rule_id: rule.id.clone(),
                            kind: "undocumented_public_identifier".to_string(),
                            path: rule.target_doc.clone(),
                            detail: format!(
                                "added public identifier '{}' in '{}' is not documented in {}",
                                ident, cp, rule.target_doc
                            ),
                        });
                    }
                }
            }
        }
    }

    // 8. Surface-diff check: watched public-surface change without doc update.
    for rule in &manifest.surface_rules {
        if !rule.require_co_change_on_touch {
            continue;
        }
        let watched = changed_paths.iter().any(|cp| {
            rule.watch_paths
                .iter()
                .any(|wp| cp == wp || cp.starts_with(wp))
                && !change_is_test_only(root, cp)
        });
        let doc_changed = changed_paths.iter().any(|cp| cp == &rule.target_doc);
        if watched && !doc_changed {
            violations.push(DocViolation {
                rule_id: rule.id.clone(),
                kind: "surface_changed_without_doc_update".to_string(),
                path: rule.target_doc.clone(),
                detail: format!(
                    "watched public surface changed without target_doc update: {}",
                    rule.target_doc
                ),
            });
        }
    }

    let passed = violations.is_empty();
    DocGateReport {
        passed,
        connector_id: connector.connector_id().to_string(),
        checked_tiers,
        checked_rules,
        changed_paths,
        violations,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_manifest(docs_dir: &std::path::Path, surface_rules_json: &str) {
        let manifest = format!(
            r#"{{
            "schema_version": 1,
            "allowed_root_files": ["README.md", "manifest.json"],
            "tiers": {{
                "vision": {{
                    "dir": "docs/vision",
                    "description": "Vision tier",
                    "required_files": []
                }},
                "features_api": {{
                    "dir": "docs/features-api",
                    "description": "Features API tier",
                    "required_files": []
                }},
                "extend": {{
                    "dir": "docs/extend",
                    "description": "Extend tier",
                    "required_files": []
                }}
            }},
            "support_dirs": ["docs/releases", "docs/assets"],
            "prohibited_filename_substrings": [],
            "surface_rules": {}
        }}"#,
            surface_rules_json
        );
        std::fs::write(docs_dir.join("manifest.json"), manifest).unwrap();
    }

    fn write_manifest_support_dirs(docs_dir: &std::path::Path, support_dirs_json: &str) {
        let manifest = format!(
            r#"{{
            "schema_version": 1,
            "allowed_root_files": ["README.md", "manifest.json"],
            "tiers": {{
                "vision": {{
                    "dir": "docs/vision",
                    "description": "Vision tier",
                    "required_files": []
                }},
                "features_api": {{
                    "dir": "docs/features-api",
                    "description": "Features API tier",
                    "required_files": []
                }},
                "extend": {{
                    "dir": "docs/extend",
                    "description": "Extend tier",
                    "required_files": []
                }}
            }},
            "support_dirs": {},
            "prohibited_filename_substrings": [],
            "surface_rules": []
        }}"#,
            support_dirs_json
        );
        std::fs::write(docs_dir.join("manifest.json"), manifest).unwrap();
    }

    fn run_git(root: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .expect("git available in test env");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_git_repo(root: &Path) {
        run_git(root, &["init", "-q"]);
        run_git(root, &["config", "user.email", "worker@example.com"]);
        run_git(root, &["config", "user.name", "worker"]);
    }

    #[test]
    fn rejects_unclassified_root_markdown_file() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let docs_dir = tmp_dir.path().join("docs");
        std::fs::create_dir_all(&docs_dir).unwrap();
        std::fs::write(docs_dir.join("unclassified.md"), "# Bad File").unwrap();
        write_manifest(&docs_dir, "[]");
        std::fs::create_dir_all(docs_dir.join("vision")).unwrap();

        let report = evaluate_doc_gate(tmp_dir.path(), None);
        assert!(!report.passed);
        assert_eq!(report.violations.len(), 1);
        assert_eq!(report.violations[0].kind, "unclassified_root_file");
        assert_eq!(report.violations[0].rule_id, "tier-layout");
    }

    #[test]
    fn rejects_prohibited_competitor_filename() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let docs_dir = tmp_dir.path().join("docs");
        std::fs::create_dir_all(&docs_dir.join("vision")).unwrap();
        let bad_token_a = concat!("cog", "nee");
        let bad_token_b = concat!("oxi", "rs");
        let bad_name = format!("design-{}", bad_token_a);
        std::fs::write(
            docs_dir.join("vision").join(format!("{}.md", bad_name)),
            "# Bad",
        )
        .unwrap();
        let manifest = serde_json::json!({
            "schema_version": 1,
            "allowed_root_files": ["README.md", "manifest.json"],
            "tiers": {
                "vision": { "dir": "docs/vision", "description": "Vision tier", "required_files": [] },
                "features_api": { "dir": "docs/features-api", "description": "Features API tier", "required_files": [] },
                "extend": { "dir": "docs/extend", "description": "Extend tier", "required_files": [] }
            },
            "support_dirs": ["docs/releases", "docs/assets"],
            "prohibited_filename_substrings": [bad_token_a, bad_token_b],
            "surface_rules": []
        })
        .to_string();
        std::fs::write(docs_dir.join("manifest.json"), manifest).unwrap();

        let report = evaluate_doc_gate(tmp_dir.path(), None);
        assert!(!report.passed);
        assert_eq!(report.violations.len(), 1);
        assert_eq!(report.violations[0].kind, "prohibited_filename");
        assert_eq!(report.violations[0].rule_id, "competitor-naming");
    }

    #[test]
    fn rejects_missing_required_heading_or_token_in_mapped_doc() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let docs_dir = tmp_dir.path().join("docs");
        std::fs::create_dir_all(docs_dir.join("vision")).unwrap();
        std::fs::create_dir_all(docs_dir.join("features-api")).unwrap();
        std::fs::create_dir_all(docs_dir.join("extend")).unwrap();
        std::fs::write(
            docs_dir.join("vision").join("target_doc.md"),
            "## Introduction\nMissing token here.",
        )
        .unwrap();
        let manifest = r###"{
            "schema_version": 1,
            "allowed_root_files": ["README.md", "manifest.json"],
            "tiers": {
                "vision": { "dir": "docs/vision", "description": "Vision tier", "required_files": [] },
                "features_api": { "dir": "docs/features-api", "description": "Features API tier", "required_files": [] },
                "extend": { "dir": "docs/extend", "description": "Extend tier", "required_files": [] }
            },
            "support_dirs": ["docs/releases", "docs/assets"],
            "prohibited_filename_substrings": [],
            "surface_rules": [
                {
                    "id": "test-rule-1",
                    "tier": "vision",
                    "watch_paths": [],
                    "target_doc": "docs/vision/target_doc.md",
                    "required_headings": ["## Introduction"],
                    "required_tokens": ["required-missing-token"],
                    "require_co_change_on_touch": false
                }
            ]
        }"###;
        std::fs::write(docs_dir.join("manifest.json"), manifest).unwrap();

        let report = evaluate_doc_gate(tmp_dir.path(), None);
        assert!(!report.passed);
        assert_eq!(report.violations.len(), 1);
        assert!(
            report.violations[0].kind == "missing_required_heading"
                || report.violations[0].kind == "missing_required_token"
        );
        assert_eq!(report.violations[0].rule_id, "test-rule-1");
    }

    #[test]
    fn internal_change_passes_without_doc_churn() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let docs_dir = tmp_dir.path().join("docs");
        std::fs::create_dir_all(docs_dir.join("vision")).unwrap();
        std::fs::create_dir_all(docs_dir.join("features-api")).unwrap();
        std::fs::create_dir_all(docs_dir.join("extend")).unwrap();
        std::fs::write(
            docs_dir.join("vision").join("target_doc.md"),
            "## Introduction\nThe core target_doc and feature one.",
        )
        .unwrap();
        let manifest = r###"{
            "schema_version": 1,
            "allowed_root_files": ["README.md", "manifest.json"],
            "tiers": {
                "vision": { "dir": "docs/vision", "description": "Vision tier", "required_files": [] },
                "features_api": { "dir": "docs/features-api", "description": "Features API tier", "required_files": [] },
                "extend": { "dir": "docs/extend", "description": "Extend tier", "required_files": [] }
            },
            "support_dirs": ["docs/releases", "docs/assets"],
            "prohibited_filename_substrings": [],
            "surface_rules": [
                {
                    "id": "test-rule-1",
                    "tier": "vision",
                    "watch_paths": ["src/internal/module.rs"],
                    "target_doc": "docs/vision/target_doc.md",
                    "required_headings": ["## Introduction"],
                    "required_tokens": ["target_doc", "feature one"],
                    "require_co_change_on_touch": false
                }
            ]
        }"###;
        std::fs::write(docs_dir.join("manifest.json"), manifest).unwrap();

        let report = evaluate_doc_gate(
            tmp_dir.path(),
            Some(vec!["src/internal/module.rs".to_string()]),
        );
        assert!(report.passed);
        assert_eq!(report.violations.len(), 0);
    }

    #[test]
    fn surface_change_missing_co_change_or_token_blocks() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let docs_dir = tmp_dir.path().join("docs");
        std::fs::create_dir_all(docs_dir.join("vision")).unwrap();
        std::fs::create_dir_all(docs_dir.join("features-api")).unwrap();
        std::fs::create_dir_all(docs_dir.join("extend")).unwrap();
        std::fs::write(
            docs_dir.join("vision").join("target_doc.md"),
            "## Introduction\nThe target_doc surface.",
        )
        .unwrap();
        let manifest = r###"{
            "schema_version": 1,
            "allowed_root_files": ["README.md", "manifest.json"],
            "tiers": {
                "vision": { "dir": "docs/vision", "description": "Vision tier", "required_files": [] },
                "features_api": { "dir": "docs/features-api", "description": "Features API tier", "required_files": [] },
                "extend": { "dir": "docs/extend", "description": "Extend tier", "required_files": [] }
            },
            "support_dirs": ["docs/releases", "docs/assets"],
            "prohibited_filename_substrings": [],
            "surface_rules": [
                {
                    "id": "test-rule-1",
                    "tier": "vision",
                    "watch_paths": ["src/server.rs"],
                    "target_doc": "docs/vision/target_doc.md",
                    "required_headings": ["## Introduction"],
                    "required_tokens": ["target_doc"],
                    "require_co_change_on_touch": true
                }
            ]
        }"###;
        std::fs::write(docs_dir.join("manifest.json"), manifest).unwrap();

        let report = evaluate_doc_gate(tmp_dir.path(), Some(vec!["src/server.rs".to_string()]));
        assert!(!report.passed);
        assert_eq!(report.violations.len(), 1);
        assert_eq!(
            report.violations[0].kind,
            "surface_changed_without_doc_update"
        );
    }

    #[test]
    fn rejects_undocumented_added_public_identifier_in_watched_source() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let docs_dir = tmp_dir.path().join("docs");
        let src_dir = tmp_dir.path().join("src");
        std::fs::create_dir_all(docs_dir.join("vision")).unwrap();
        std::fs::create_dir_all(docs_dir.join("features-api")).unwrap();
        std::fs::create_dir_all(docs_dir.join("extend")).unwrap();
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(
            docs_dir.join("features-api").join("cli-reference.md"),
            "## Workflow, Documentation Gate & Ontology Commands\ndoc-gate workflow",
        )
        .unwrap();
        std::fs::write(
            src_dir.join("main.rs"),
            "#[command(name = \"undocumented-new-cmd\")]\nstruct Foo;",
        )
        .unwrap();
        let manifest = r###"{
            "schema_version": 1,
            "allowed_root_files": ["README.md", "manifest.json"],
            "tiers": {
                "vision": { "dir": "docs/vision", "description": "Vision tier", "required_files": [] },
                "features_api": { "dir": "docs/features-api", "description": "Features API tier", "required_files": [] },
                "extend": { "dir": "docs/extend", "description": "Extend tier", "required_files": [] }
            },
            "support_dirs": ["docs/releases", "docs/assets"],
            "prohibited_filename_substrings": [],
            "surface_rules": [
                {
                    "id": "cli-reference-surface",
                    "tier": "features_api",
                    "watch_paths": ["src/main.rs"],
                    "target_doc": "docs/features-api/cli-reference.md",
                    "required_headings": ["## Workflow, Documentation Gate & Ontology Commands"],
                    "required_tokens": ["doc-gate", "workflow"],
                    "require_co_change_on_touch": false
                }
            ]
        }"###;
        std::fs::write(docs_dir.join("manifest.json"), manifest).unwrap();

        let report = evaluate_doc_gate(tmp_dir.path(), Some(vec!["src/main.rs".to_string()]));
        assert!(!report.passed);
        assert!(report.violations.iter().any(|v| {
            v.kind == "undocumented_public_identifier" && v.detail.contains("undocumented-new-cmd")
        }));
    }

    /// A repo whose rule `test-rule-1` requires `docs/vision/target_doc.md`
    /// to change whenever `src/server.rs` does, committed once with
    /// `refs/remotes/origin/main` at that baseline.
    fn co_change_fixture(root: &Path) {
        let docs_dir = root.join("docs");
        std::fs::create_dir_all(docs_dir.join("vision")).unwrap();
        std::fs::create_dir_all(docs_dir.join("features-api")).unwrap();
        std::fs::create_dir_all(docs_dir.join("extend")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            docs_dir.join("vision").join("target_doc.md"),
            "## Introduction\nThe target_doc surface.",
        )
        .unwrap();
        std::fs::write(root.join("src").join("server.rs"), "fn v1() {}\n").unwrap();
        let manifest = r###"{
            "schema_version": 1,
            "allowed_root_files": ["README.md", "manifest.json"],
            "tiers": {
                "vision": { "dir": "docs/vision", "description": "Vision tier", "required_files": [] },
                "features_api": { "dir": "docs/features-api", "description": "Features API tier", "required_files": [] },
                "extend": { "dir": "docs/extend", "description": "Extend tier", "required_files": [] }
            },
            "support_dirs": ["docs/releases", "docs/assets"],
            "prohibited_filename_substrings": [],
            "surface_rules": [
                {
                    "id": "test-rule-1",
                    "tier": "vision",
                    "watch_paths": ["src/server.rs"],
                    "target_doc": "docs/vision/target_doc.md",
                    "required_headings": ["## Introduction"],
                    "required_tokens": ["target_doc"],
                    "require_co_change_on_touch": true
                }
            ]
        }"###;
        std::fs::write(docs_dir.join("manifest.json"), manifest).unwrap();
        run_git(root, &["init", "-q"]);
        run_git(root, &["config", "user.email", "worker@example.com"]);
        run_git(root, &["config", "user.name", "worker"]);
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "baseline"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    }

    #[test]
    fn committed_surface_change_without_doc_update_blocks_on_production_path() {
        // No changed_paths_override: the gate must see a real committed
        // changed set (baseline pinned at refs/remotes/origin/main).
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        std::fs::write(root.join("src").join("server.rs"), "fn v2() {}\n").unwrap();
        run_git(root, &["add", "."]);
        run_git(
            root,
            &["commit", "-q", "-m", "surface change without doc update"],
        );

        let report = evaluate_doc_gate(root, None);
        assert!(
            report.changed_paths.iter().any(|p| p == "src/server.rs"),
            "production changed set must include the committed change, got {:?}",
            report.changed_paths
        );
        assert!(!report.passed);
        assert!(
            report.violations.iter().any(|v| {
                v.kind == "surface_changed_without_doc_update" && v.rule_id == "test-rule-1"
            }),
            "expected co-change violation, got {:?}",
            report.violations
        );
    }

    /// Commit the fixture's surface and doc change, then pin it as the
    /// branch's last push (`refs/remotes/origin/feat`, set as `@{u}`).
    fn pushed_surface_and_doc_change(root: &Path) {
        run_git(root, &["checkout", "-q", "-b", "feat"]);
        std::fs::write(root.join("src").join("server.rs"), "fn v2() {}\n").unwrap();
        std::fs::write(
            root.join("docs").join("vision").join("target_doc.md"),
            "## Introduction\nThe target_doc surface, v2.",
        )
        .unwrap();
        run_git(root, &["commit", "-q", "-am", "surface and doc"]);
        run_git(root, &["update-ref", "refs/remotes/origin/feat", "HEAD"]);
        run_git(root, &["remote", "add", "origin", &root.to_string_lossy()]);
        run_git(root, &["branch", "-q", "--set-upstream-to=origin/feat"]);
    }

    #[test]
    fn a_doc_updated_before_the_last_push_still_counts() {
        // The range is the branch's own changes from its merge-base with
        // origin/main, not @{u}..HEAD: a later commit that touches only the
        // surface (a moved test) must not lose the doc update pushed earlier.
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        pushed_surface_and_doc_change(root);
        std::fs::write(root.join("src").join("server.rs"), "fn v3() {}\n").unwrap();
        run_git(root, &["commit", "-q", "-am", "surface only"]);

        let report = evaluate_doc_gate(root, None);
        assert!(
            report.passed,
            "a doc updated earlier on the branch must satisfy the co-change rule: {:?}",
            report.violations
        );
    }

    #[test]
    fn a_surface_change_merged_in_from_main_is_not_the_branch_change() {
        // main changes the surface without the doc; the branch merges main.
        // Only the branch's own changes are judged, so main's change is not
        // charged to it.
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        pushed_surface_and_doc_change(root);
        run_git(
            root,
            &["checkout", "-q", "-b", "upstream-main", "origin/main"],
        );
        std::fs::write(root.join("src").join("other.rs"), "fn other() {}\n").unwrap();
        std::fs::write(
            root.join("src").join("server.rs"),
            "fn v1() {}\nfn main_only() {}\n",
        )
        .unwrap();
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "main changes the surface"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        run_git(root, &["checkout", "-q", "feat"]);
        // Take the branch's version of server.rs in the merge so the
        // branch's net change stays its own surface-and-doc change.
        run_git(
            root,
            &["merge", "-q", "--no-edit", "-X", "ours", "origin/main"],
        );

        let report = evaluate_doc_gate(root, None);
        assert!(
            !report.changed_paths.iter().any(|p| p == "src/other.rs"),
            "main's own change must not be in the branch's changed set: {:?}",
            report.changed_paths
        );
        assert!(
            report.passed,
            "unexpected violations: {:?}",
            report.violations
        );
    }

    const SERVER_WITH_TESTS: &str = "fn v1() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        let s = \"}\";\n        assert_eq!(s.len(), 1);\n    }\n}\n";

    /// The fixture with a `#[cfg(test)]` module in `src/server.rs`, pinned
    /// as the new `origin/main` baseline.
    fn co_change_fixture_with_test_module(root: &Path) {
        co_change_fixture(root);
        std::fs::write(root.join("src").join("server.rs"), SERVER_WITH_TESTS).unwrap();
        run_git(root, &["commit", "-q", "-am", "add tests"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    }

    #[test]
    fn a_change_only_inside_a_test_module_needs_no_doc_update() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture_with_test_module(root);
        let changed =
            SERVER_WITH_TESTS.replace("assert_eq!(s.len(), 1);", "assert!(!s.is_empty());");
        std::fs::write(root.join("src").join("server.rs"), changed).unwrap();
        run_git(root, &["commit", "-q", "-am", "test-only change"]);

        let report = evaluate_doc_gate(root, None);
        assert!(report.changed_paths.iter().any(|p| p == "src/server.rs"));
        assert!(
            report.passed,
            "a test-only change must not need a doc update: {:?}",
            report.violations
        );
    }

    #[test]
    fn a_change_outside_the_test_module_still_needs_a_doc_update() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture_with_test_module(root);
        let changed = SERVER_WITH_TESTS
            .replace("fn v1() {}", "fn v2() {}")
            .replace("assert_eq!(s.len(), 1);", "assert!(!s.is_empty());");
        std::fs::write(root.join("src").join("server.rs"), changed).unwrap();
        run_git(root, &["commit", "-q", "-am", "surface and test change"]);

        let report = evaluate_doc_gate(root, None);
        assert!(
            report.violations.iter().any(|v| {
                v.kind == "surface_changed_without_doc_update" && v.rule_id == "test-rule-1"
            }),
            "expected co-change violation, got {:?}",
            report.violations
        );
    }

    #[test]
    fn test_file_paths_are_recognized() {
        assert!(is_test_path("tests/doc_gate.rs"));
        assert!(is_test_path("tests/fts/lexical_test.rs"));
        assert!(!is_test_path("src/foo/tests/mod.rs"));
        assert!(!is_test_path("src/foo_test.rs"));
        assert!(!is_test_path("src/foo/tests.rs"));
        assert!(!is_test_path("src/server.rs"));
        assert!(!is_test_path("tests"));
    }

    #[test]
    fn test_item_lines_skip_braces_in_strings_and_comments() {
        let text = "fn a() {}\n#[cfg(test)]\nmod t {\n    // }\n    const S: &str = \"}\";\n    const C: char = '}';\n}\nfn b() {}\n";
        assert_eq!(cfg_test_line_ranges(text), Some(vec![(4, 6)]));
        assert_eq!(cfg_test_line_ranges("#[cfg(test)]\nmod t {\n"), None);
    }

    #[test]
    fn test_item_lines_cover_only_item_bodies() {
        // On a field, variant, arm or statement the attribute marks no lines,
        // so the production code after it is never taken for test code.
        let field = "struct S {\n    #[cfg(test)]\n    f: bool,\n    pub g: bool,\n}\nimpl S {\n    pub fn a() {}\n    pub fn b() {}\n}\n";
        assert_eq!(cfg_test_line_ranges(field), Some(vec![]));
        let variant = "enum E {\n    #[cfg(test)]\n    T,\n    P,\n}\nimpl E {\n    fn a() {}\n    fn b() {}\n}\n";
        assert_eq!(cfg_test_line_ranges(variant), Some(vec![]));
        let arm = "fn f(x: u8) {\n    match x {\n        #[cfg(test)]\n        1 => {}\n        _ => {\n            run();\n        }\n    }\n}\n";
        assert_eq!(cfg_test_line_ranges(arm), Some(vec![]));
        // Only test modules count: a `#[cfg(test)]` fn, impl or struct marks
        // nothing, and neither does a body-less `mod m;`. `pub(...)` and
        // stacked attributes before `mod` are fine.
        let item = "#[cfg(test)]\n#[inline]\npub(crate) async fn f(x: [u8; 1 << 2]) {\n    body();\n}\n#[cfg(test)]\nimpl<T> W<T> {\n    fn t() {}\n}\n#[cfg(test)]\nmod m;\n#[cfg(test)]\n#[rustfmt::skip]\npub(crate) mod t {\n    fn t() {}\n}\n";
        assert_eq!(cfg_test_line_ranges(item), Some(vec![(15, 15)]));
        // A keyword used as a name, or `fn` as a field type, is not an item.
        let named = "struct S {\n    #[cfg(test)]\n    pub union: bool,\n}\nenum E {\n    #[cfg(test)]\n    union,\n    Live {\n        f: u8,\n    },\n}\nstruct H(#[cfg(test)] fn(), u8);\nimpl S {\n    pub fn a() {\n        prod();\n    }\n}\n";
        assert_eq!(cfg_test_line_ranges(named), Some(vec![]));
        let generic = "#[cfg(test)]\nstruct S<const N: usize = {\n    4\n}> {\n    f: u8,\n}\n";
        assert_eq!(cfg_test_line_ranges(generic), Some(vec![]));
        // A raw C string is blanked like any other literal.
        let c_str = "const X: &CStr = cr#\" \" #[cfg(test)] mod fake {\npayload\n} \" \"#;\n";
        assert_eq!(cfg_test_line_ranges(c_str), Some(vec![]));
        // A non-ASCII module name is measured in characters, not bytes.
        let unicode = "#[cfg(test)]\nmod 测试模块名{}\nfn f() {\n    work();\n}\n";
        assert_eq!(cfg_test_line_ranges(unicode), Some(vec![]));
        // A module whose `{` or `}` shares its line with other code does not
        // count, so a line outside the ranges cannot change meaning.
        let shared = "#[cfg(test)]\nmod tests {\n    fn t() {}\n} pub fn live() {}\n";
        assert_eq!(cfg_test_line_ranges(shared), Some(vec![]));
        // Inside a macro call or definition, or under another attribute
        // (which may be a macro), the attribute may not apply.
        let in_macro = "strip! {\n#[cfg(test)]\nmod t {\n    pub fn live() {}\n}\n}\n";
        assert_eq!(cfg_test_line_ranges(in_macro), Some(vec![]));
        let in_rules = "macro_rules! m {\n    (#[cfg(test)]\nmod t {\n    old\n}\n) => { 1 };\n}\n";
        assert_eq!(cfg_test_line_ranges(in_rules), Some(vec![]));
        let attributed = "#[strip_cfg]\n#[cfg(test)]\nmod t {\n    pub fn live() {}\n}\n";
        assert_eq!(cfg_test_line_ranges(attributed), Some(vec![]));
        // A real source file parses and its test module is found.
        let ranges = cfg_test_line_ranges(include_str!("doc_gate.rs")).expect("doc_gate.rs parses");
        assert_eq!(ranges.len(), 1, "one top-level test module: {ranges:?}");
        // A mismatched bracket anywhere leaves the file unclassified.
        let broken = "#[cfg(test)]\nmod t {\n    run(];\n}\n";
        assert_eq!(cfg_test_line_ranges(broken), None);
    }

    #[test]
    fn removing_comment_delimiters_inside_a_test_module_still_needs_a_doc_update() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        let commented =
            "fn v1() {}\n#[cfg(test)]\nmod tests {\n/*\n}\npub fn live() {}\nmod next {\n*/\n}\n";
        std::fs::write(root.join("src").join("server.rs"), commented).unwrap();
        run_git(root, &["commit", "-q", "-am", "commented code in tests"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        // Both deleted lines sat inside the test module, but `live` is now
        // built outside tests.
        let exposed = commented.replace("/*\n", "").replace("*/\n", "");
        std::fs::write(root.join("src").join("server.rs"), exposed).unwrap();
        run_git(root, &["commit", "-q", "-am", "expose live"]);

        let report = evaluate_doc_gate(root, None);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.kind == "surface_changed_without_doc_update"),
            "expected co-change violation, got {:?}",
            report.violations
        );
    }

    #[test]
    fn renaming_a_watched_file_away_still_needs_a_doc_update() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture_with_test_module(root);
        run_git(root, &["mv", "src/server.rs", "src/service.rs"]);
        run_git(root, &["commit", "-q", "-m", "rename the watched file"]);

        let report = evaluate_doc_gate(root, None);
        assert!(report.changed_paths.iter().any(|p| p == "src/server.rs"));
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.kind == "surface_changed_without_doc_update"),
            "expected co-change violation, got {:?}",
            report.violations
        );
    }

    #[test]
    fn an_uncommitted_rename_of_a_watched_file_still_needs_a_doc_update() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture_with_test_module(root);
        run_git(root, &["mv", "src/server.rs", "src/service.rs"]);

        let report = evaluate_doc_gate(root, None);
        assert!(report.changed_paths.iter().any(|p| p == "src/server.rs"));
        assert!(report.changed_paths.iter().any(|p| p == "src/service.rs"));
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.kind == "surface_changed_without_doc_update"),
            "expected co-change violation, got {:?}",
            report.violations
        );
    }

    #[test]
    fn a_local_branch_named_origin_main_does_not_hide_the_branch_change() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture_with_test_module(root);
        let changed = SERVER_WITH_TESTS.replace("fn v1() {}", "fn v2() {}");
        std::fs::write(root.join("src").join("server.rs"), changed).unwrap();
        run_git(root, &["commit", "-q", "-am", "surface change"]);
        // `origin/main` alone would name this local branch, at HEAD.
        run_git(root, &["branch", "origin/main", "HEAD"]);

        let report = evaluate_doc_gate(root, None);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.kind == "surface_changed_without_doc_update"),
            "expected co-change violation, got {:?}",
            report.violations
        );
    }

    #[test]
    fn a_test_only_edit_without_a_committed_range_needs_no_doc_update() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture_with_test_module(root);
        run_git(root, &["update-ref", "-d", "refs/remotes/origin/main"]);
        let changed =
            SERVER_WITH_TESTS.replace("assert_eq!(s.len(), 1);", "assert!(!s.is_empty());");
        std::fs::write(root.join("src").join("server.rs"), changed).unwrap();

        let report = evaluate_doc_gate(root, None);
        assert!(report.changed_paths.iter().any(|p| p == "src/server.rs"));
        assert!(
            report.passed,
            "an uncommitted test-only edit must not need a doc update: {:?}",
            report.violations
        );
    }

    #[test]
    fn an_item_inserted_under_a_test_attribute_still_needs_a_doc_update() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture_with_test_module(root);
        // The attribute moves onto the new item, so the module it governed
        // is built in production.
        let changed =
            SERVER_WITH_TESTS.replace("#[cfg(test)]\n", "#[cfg(test)]\nfn fixture() {}\n");
        std::fs::write(root.join("src").join("server.rs"), changed).unwrap();
        run_git(root, &["commit", "-q", "-am", "retarget the attribute"]);

        let report = evaluate_doc_gate(root, None);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.kind == "surface_changed_without_doc_update"),
            "expected co-change violation, got {:?}",
            report.violations
        );
    }

    #[test]
    fn an_uncommitted_edit_does_not_hide_a_committed_surface_change() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture_with_test_module(root);
        let test_change =
            SERVER_WITH_TESTS.replace("assert_eq!(s.len(), 1);", "assert!(!s.is_empty());");
        let committed = test_change.replace("fn v1() {}", "fn v2() {}");
        std::fs::write(root.join("src").join("server.rs"), committed).unwrap();
        run_git(root, &["commit", "-q", "-am", "surface and test change"]);
        // Uncommitted: the surface change is put back, the test change kept.
        std::fs::write(root.join("src").join("server.rs"), test_change).unwrap();

        let report = evaluate_doc_gate(root, None);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.kind == "surface_changed_without_doc_update"),
            "expected co-change violation, got {:?}",
            report.violations
        );
    }

    #[test]
    fn deletion_only_watched_change_does_not_scan_remaining_source() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        let docs_dir = root.join("docs");
        std::fs::create_dir_all(docs_dir.join("vision")).unwrap();
        std::fs::create_dir_all(docs_dir.join("features-api")).unwrap();
        std::fs::create_dir_all(docs_dir.join("extend")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            docs_dir.join("features-api").join("target.md"),
            "# Target\nNo public identifiers documented here.",
        )
        .unwrap();
        std::fs::write(
            root.join("src").join("main.rs"),
            "pub trait LegacyTrait {}\nfn remove_me() {}\n",
        )
        .unwrap();
        write_manifest(
            &docs_dir,
            r#"[{
                "id": "cli-surface",
                "tier": "features_api",
                "watch_paths": ["src/main.rs"],
                "target_doc": "docs/features-api/target.md",
                "required_headings": [],
                "required_tokens": [],
                "require_co_change_on_touch": false
            }]"#,
        );
        init_git_repo(root);
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "baseline"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        std::fs::write(
            root.join("src").join("main.rs"),
            "pub trait LegacyTrait {}\n",
        )
        .unwrap();
        run_git(root, &["add", "src/main.rs"]);
        run_git(root, &["commit", "-q", "-m", "deletion only"]);

        let report = evaluate_doc_gate(root, None);
        assert!(
            report.passed,
            "deletion-only diff produced violations: {:?}",
            report.violations
        );
    }

    #[test]
    fn pure_rename_does_not_treat_existing_source_as_added() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src").join("old.rs"),
            "pub trait LegacyTrait {}\n",
        )
        .unwrap();
        init_git_repo(root);
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "baseline"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        run_git(root, &["mv", "src/old.rs", "src/new.rs"]);
        run_git(root, &["commit", "-q", "-m", "pure rename"]);

        let added = watched_added_lines(root, "src/new.rs");
        assert!(
            added.is_empty(),
            "pure rename treated existing source as added: {added:?}"
        );
    }

    #[test]
    fn pure_rename_from_a_non_ascii_name_does_not_treat_source_as_added() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src").join("oldé.rs"),
            "pub trait LegacyTrait {}\n",
        )
        .unwrap();
        init_git_repo(root);
        run_git(root, &["config", "core.quotePath", "true"]);
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "baseline"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        run_git(root, &["mv", "src/oldé.rs", "src/new.rs"]);
        run_git(root, &["commit", "-q", "-m", "pure rename"]);

        let added = watched_added_lines(root, "src/new.rs");
        assert!(
            added.is_empty(),
            "pure rename from a quoted name treated the source as added: {added:?}"
        );
    }

    #[test]
    fn forced_git_colors_do_not_hide_added_lines() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src").join("api.rs"), "fn keep() {}\n").unwrap();
        init_git_repo(root);
        run_git(root, &["config", "color.ui", "always"]);
        run_git(root, &["config", "color.diff", "always"]);
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "baseline"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        std::fs::write(
            root.join("src").join("api.rs"),
            "fn keep() {}\npub fn new_api() {}\n",
        )
        .unwrap();
        run_git(root, &["commit", "-q", "-am", "new api"]);

        let added = watched_added_lines(root, "src/api.rs");
        assert!(
            added.contains("pub fn new_api()"),
            "added lines lost to color: {added:?}"
        );
    }

    #[test]
    fn a_reused_old_name_is_not_scanned_as_part_of_a_committed_rename() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src").join("old.rs"),
            "pub trait LegacyTrait {}\n",
        )
        .unwrap();
        init_git_repo(root);
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "baseline"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        run_git(root, &["mv", "src/old.rs", "src/server.rs"]);
        run_git(root, &["commit", "-q", "-m", "pure rename"]);
        std::fs::write(root.join("src").join("old.rs"), "pub trait Unrelated {}\n").unwrap();
        run_git(root, &["add", "src/old.rs"]);

        let added = watched_added_lines(root, "src/server.rs");
        assert!(
            !added.contains("Unrelated"),
            "an unrelated file was scanned: {added:?}"
        );
        assert!(
            !added.contains("LegacyTrait"),
            "the pure rename was scanned: {added:?}"
        );
    }

    #[test]
    fn an_added_or_deleted_test_file_is_not_test_only() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(root.join("tests").join("kept.rs"), "fn a() {}\n").unwrap();
        std::fs::write(root.join("tests").join("gone.rs"), "fn b() {}\n").unwrap();
        init_git_repo(root);
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "baseline"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        std::fs::write(root.join("tests").join("kept.rs"), "fn a2() {}\n").unwrap();
        std::fs::write(root.join("tests").join("new.rs"), "fn c() {}\n").unwrap();
        std::fs::remove_file(root.join("tests").join("gone.rs")).unwrap();
        run_git(root, &["add", "-A"]);
        run_git(root, &["commit", "-q", "-m", "edit, add and delete tests"]);

        assert!(change_is_test_only(root, "tests/kept.rs"));
        assert!(!change_is_test_only(root, "tests/new.rs"));
        assert!(!change_is_test_only(root, "tests/gone.rs"));
    }

    #[test]
    fn untracked_watched_file_still_scans_new_public_identifiers() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        let docs_dir = root.join("docs");
        std::fs::create_dir_all(docs_dir.join("vision")).unwrap();
        std::fs::create_dir_all(docs_dir.join("features-api")).unwrap();
        std::fs::create_dir_all(docs_dir.join("extend")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            docs_dir.join("features-api").join("target.md"),
            "# Target\nNo public identifiers documented here.",
        )
        .unwrap();
        write_manifest(
            &docs_dir,
            r#"[{
                "id": "cli-surface",
                "tier": "features_api",
                "watch_paths": ["src/main.rs"],
                "target_doc": "docs/features-api/target.md",
                "required_headings": [],
                "required_tokens": [],
                "require_co_change_on_touch": false
            }]"#,
        );
        std::fs::write(root.join("src").join("keep.rs"), "fn keep() {}\n").unwrap();
        init_git_repo(root);
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "baseline"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        std::fs::write(
            root.join("src").join("main.rs"),
            "pub trait UndocumentedNewTrait {}\n",
        )
        .unwrap();

        let report = evaluate_doc_gate(root, None);
        assert!(
            report.violations.iter().any(|v| {
                v.kind == "undocumented_public_identifier"
                    && v.detail.contains("UndocumentedNewTrait")
            }),
            "untracked file was not scanned: {:?}",
            report
        );
    }

    #[test]
    fn rejects_maintainer_machine_path_in_support_dir_doc() {
        // No .git in a temp dir: every markdown file under docs/ (including
        // support_dirs) must be scanned for maintainer machine paths.
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        let docs_dir = root.join("docs");
        std::fs::create_dir_all(docs_dir.join("vision")).unwrap();
        std::fs::create_dir_all(docs_dir.join("features-api")).unwrap();
        std::fs::create_dir_all(docs_dir.join("extend")).unwrap();
        std::fs::create_dir_all(docs_dir.join("superpowers").join("plans")).unwrap();
        write_manifest_support_dirs(&docs_dir, r#"["docs/superpowers"]"#);
        std::fs::write(
            docs_dir.join("superpowers").join("plans").join("leak.md"),
            "See /tmp/opencode/semantic-eval.json for the strict receipt.",
        )
        .unwrap();

        let report = evaluate_doc_gate(root, None);
        assert!(!report.passed);
        assert!(
            report
                .violations
                .iter()
                .any(|v| { v.kind == "maintainer_machine_path" && v.path.contains("leak.md") }),
            "expected maintainer_machine_path violation, got {:?}",
            report.violations
        );
    }

    #[test]
    fn machine_path_rule_ignores_untracked_but_flags_tracked_doc() {
        // Inside a git worktree only tracked docs are scanned, so an
        // untracked scratch file under docs/superpowers/ never blocks the gate.
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        let docs_dir = root.join("docs");
        std::fs::create_dir_all(docs_dir.join("vision")).unwrap();
        std::fs::create_dir_all(docs_dir.join("features-api")).unwrap();
        std::fs::create_dir_all(docs_dir.join("extend")).unwrap();
        std::fs::create_dir_all(docs_dir.join("superpowers").join("plans")).unwrap();
        write_manifest_support_dirs(&docs_dir, r#"["docs/superpowers"]"#);
        init_git_repo(root);
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "baseline"]);

        let scratch = docs_dir
            .join("superpowers")
            .join("plans")
            .join("scratch.md");
        std::fs::write(&scratch, "run from /home/kenton/worktree/<id>").unwrap();
        let report = evaluate_doc_gate(root, None);
        assert!(
            report.passed,
            "untracked scratch doc must be ignored: {:?}",
            report.violations
        );

        run_git(root, &["add", "docs/superpowers/plans/scratch.md"]);
        let report = evaluate_doc_gate(root, None);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.kind == "maintainer_machine_path"),
            "tracked doc with machine path must be flagged: {:?}",
            report.violations
        );
    }

    #[test]
    fn doc_gate_passes_on_live_repository() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let report = evaluate_doc_gate(root, None);
        assert!(
            report.passed,
            "live repository failed doc-gate: {:?}",
            report.violations
        );
        assert_eq!(report.checked_tiers, 3);
        assert!(report.checked_rules >= 8);
    }
}
