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
    // `-z` names are never quoted, so a non-ASCII name matches as it is.
    let tracked: Option<std::collections::BTreeSet<String>> = if root.join(".git").exists() {
        git_stdout(root, &["ls-files", "-z", "--", "docs"]).map(|out| {
            String::from_utf8_lossy(&out)
                .split('\0')
                .filter(|name| !name.is_empty())
                .map(String::from)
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
            // Join components with `/`, as git names them; a backslash inside
            // a Unix file name stays part of the name.
            let rel = rel
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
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

/// Git's stdout for `args` run in `root`; `None` when git cannot start or
/// exits non-zero.
fn git_stdout(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

/// The old path of `rel_path` when the range renames it. Reads `-z` records
/// (`R<score>`, old, new), whose names git never quotes.
fn rename_source(root: &Path, range: &str, rel_path: &str) -> Option<String> {
    let out = git_stdout(
        root,
        &[
            "diff",
            "--no-color",
            "-M",
            "-z",
            "--name-status",
            "--diff-filter=R",
            range,
        ],
    )?;
    let text = String::from_utf8_lossy(&out);
    let fields: Vec<&str> = text.split('\0').collect();
    fields
        .chunks(3)
        .find(|record| record.len() == 3 && record[2] == rel_path)
        .map(|record| record[1].to_string())
}

/// The commit a pushed ref points at, and its local branch: the pre-push
/// hook gates each pushed ref, not the checkout (#1076). With one, the doc
/// gate reads only the committed range ending at `rev`, so an uncommitted
/// edit no longer satisfies it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateRev {
    pub rev: String,
    pub branch: Option<String>,
}

impl GateRev {
    /// The committed range ending at `rev`, both ends as commit ids. Resolved
    /// once per evaluation: a ref such as origin/main can move while the gate
    /// runs, and every read must see the same range.
    fn range(&self, root: &Path) -> Option<String> {
        let range = crate::workflow::connector::committed_diff_range_at(
            root,
            &self.rev,
            self.branch.as_deref(),
        )?;
        let (base, tip) = range.split_once("..")?;
        let commit = |r: &str| {
            let spec = format!("{r}^{{commit}}");
            git_stdout(root, &["rev-parse", "--verify", "--quiet", &spec])
                .map(|out| String::from_utf8_lossy(&out).trim().to_string())
                .filter(|s| !s.is_empty())
        };
        Some(format!("{}..{}", commit(base)?, commit(tip)?))
    }
}

/// The added lines of a watched file within `range` (from [`GateRev::range`])
/// only; the whole file at `rev` when git cannot show that diff.
fn committed_added_lines(
    root: &Path,
    rel_path: &str,
    at: &GateRev,
    range: Option<&str>,
) -> Result<String, String> {
    if let Some(range) = range {
        let source = rename_source(root, range, rel_path);
        // --text: a file git takes for binary still shows its added lines;
        // no external diff tool or textconv filter may rewrite them.
        let mut args = vec![
            "--literal-pathspecs",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--text",
            "-U0",
            "-M",
            range,
            "--",
        ];
        args.extend(source.as_deref());
        args.push(rel_path);
        if let Some(out) = git_stdout(root, &args) {
            return Ok(String::from_utf8_lossy(&out)
                .lines()
                .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
                .map(|l| &l[1..])
                .collect::<Vec<_>>()
                .join("\n"));
        }
    }
    let spec = format!("{}:{}", at.rev, rel_path);
    if let Some(out) = git_stdout(root, &["show", &spec]) {
        return Ok(String::from_utf8_lossy(&out).into_owned());
    }

    match git_stdout(
        root,
        &["ls-tree", "--name-only", at.rev.as_str(), "--", rel_path],
    ) {
        Some(out) if String::from_utf8_lossy(&out).trim().is_empty() => Ok(String::new()),
        _ => Err(format!(
            "failed to read '{}' at {} for doc-gate added-lines inspection",
            rel_path, at.rev
        )),
    }
}

fn watched_added_lines(root: &Path, rel_path: &str) -> String {
    if root.join(".git").exists() {
        let tracked = git_stdout(
            root,
            &[
                "--literal-pathspecs",
                "ls-files",
                "--error-unmatch",
                "--",
                rel_path,
            ],
        )
        .is_some();
        let mut added = Vec::new();
        // Shared committed baseline: see connector::committed_diff_range for
        // the order — deliberately no silent HEAD~1..HEAD degradation.
        let range = crate::workflow::connector::committed_diff_range(root);
        // The committed range (when known), then HEAD against the working
        // tree. Each comparison finds its own rename source: a name renamed
        // away in the commits may be reused by an unrelated working file.
        let comparisons: Vec<&str> = range.as_deref().into_iter().chain(["HEAD"]).collect();
        let mut inspected = false;
        for spec in comparisons {
            let source = rename_source(root, spec, rel_path);
            let mut args = vec![
                "--literal-pathspecs",
                "diff",
                "--no-color",
                "-U0",
                "-M",
                spec,
                "--",
            ];
            // Both endpoints are required for Git to recognize pure renames.
            args.extend(source.as_deref());
            args.push(rel_path);
            if let Some(out) = git_stdout(root, &args) {
                inspected = true;
                for line in String::from_utf8_lossy(&out).lines() {
                    if line.starts_with('+') && !line.starts_with("+++") {
                        added.push(line[1..].to_string());
                    }
                }
            }
        }
        // Successful Git inspection is authoritative, including deletion-only
        // diffs. Only new/untracked files, or a tracked file whose every
        // comparison failed, fall back to the whole file.
        if tracked && inspected {
            return added.join("\n");
        }
    }
    std::fs::read_to_string(root.join(rel_path)).unwrap_or_default()
}

pub fn evaluate_doc_gate(
    root: &Path,
    changed_paths_override: Option<Vec<String>>,
) -> DocGateReport {
    evaluate_doc_gate_at(root, changed_paths_override, None)
}

/// [`evaluate_doc_gate`] for a pushed commit: with `at`, the changed set and
/// the added lines come only from the committed range ending at `at.rev`
/// (no `git status`, no working-tree diff), and every file check (manifest,
/// docs layout, tier files, target docs) runs on a copy of that commit's
/// `docs/` folder, so the checkout's own docs never count.
pub fn evaluate_doc_gate_at(
    root: &Path,
    changed_paths_override: Option<Vec<String>>,
    at: Option<&GateRev>,
) -> DocGateReport {
    let Some(at) = at else {
        return evaluate_docs(root, root, changed_paths_override, None);
    };
    let refuse = |detail: String| {
        use crate::workflow::connector::WorkflowConnector as _;
        DocGateReport {
            passed: false,
            connector_id: crate::workflow::connector::GitWorkflowConnector
                .connector_id()
                .to_string(),
            checked_tiers: 0,
            checked_rules: 0,
            changed_paths: Vec::new(),
            violations: vec![DocViolation {
                rule_id: "pushed_ref".to_string(),
                kind: "docs_unreadable".to_string(),
                path: at.rev.clone(),
                detail,
            }],
        }
    };
    let not_applicable = || {
        use crate::workflow::connector::WorkflowConnector as _;
        DocGateReport {
            passed: true,
            connector_id: crate::workflow::connector::GitWorkflowConnector
                .connector_id()
                .to_string(),
            checked_tiers: 0,
            checked_rules: 0,
            changed_paths: Vec::new(),
            violations: Vec::new(),
        }
    };
    // The doc gate applies only to a commit that carries a manifest.
    let (copy, symlinks) = match committed_docs_copy(root, &at.rev) {
        Ok(Some(copy)) => copy,
        Ok(None) => return not_applicable(),
        Err(detail) => return refuse(detail),
    };
    if symlinks.is_empty() && !copy.path().join("docs").join("manifest.json").is_file() {
        return not_applicable();
    }
    if let Some(link) = symlinks.first() {
        return refuse(format!(
            "'{link}' at {} is a symlink; the doc check does not follow symlinks in a pushed commit: commit the file itself",
            at.rev
        ));
    }
    let mut report = evaluate_docs(root, copy.path(), changed_paths_override, Some(at));
    // Report paths as the repository's, not the temporary copy's.
    let copy_prefix = copy.path().to_string_lossy().to_string();
    let root_prefix = root.to_string_lossy().to_string();
    for v in &mut report.violations {
        if let Some(rest) = v.path.strip_prefix(&copy_prefix) {
            v.path = format!("{root_prefix}{rest}");
        }
    }
    report
}

/// A temporary folder holding `rev`'s committed `docs/` tree. A file is
/// copied as is and a submodule becomes an empty folder, so the layout checks
/// still see it. A symlink is not followed (following one inside a commit has
/// many cases: folders, links out of the repository, git errors; main's docs
/// tree has none): its path is returned so the caller can refuse it when the
/// doc gate applies. Err names what git could not do.
fn committed_docs_copy(
    root: &Path,
    rev: &str,
) -> Result<Option<(tempfile::TempDir, Vec<String>)>, String> {
    let listing = git_stdout(
        root,
        &["ls-tree", "-r", "-z", "--full-tree", rev, "--", "docs"],
    )
    .ok_or_else(|| format!("git could not list docs/ at {rev}"))?;
    // The doc gate applies only to a commit with a manifest (a symlinked one,
    // or `docs` itself a symlink, counts and is refused by the caller): skip
    // the copy for any other commit.
    let has_manifest = listing.split(|b| *b == 0).any(|r| {
        let r = String::from_utf8_lossy(r);
        match r.split_once('\t') {
            Some((_, "docs/manifest.json")) => true,
            Some((meta, "docs")) => meta.starts_with("120000 "),
            _ => false,
        }
    });
    if !has_manifest {
        return Ok(None);
    }
    let dir = tempfile::tempdir().map_err(|e| format!("no temporary folder for docs/: {e}"))?;
    let mut blobs: Vec<(String, std::path::PathBuf)> = Vec::new();
    let mut symlinks: Vec<String> = Vec::new();
    for record in listing.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let record = String::from_utf8_lossy(record);
        let Some((meta, path)) = record.split_once('\t') else {
            return Err(format!("unreadable docs/ listing at {rev}"));
        };
        let rel = Path::new(path);
        if rel
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(format!("unsafe path '{path}' in docs/ at {rev}"));
        }
        let dest = dir.path().join(rel);
        let mut meta = meta.split(' ');
        let (mode, kind, sha) = (meta.next(), meta.next(), meta.next());
        match (mode, kind, sha) {
            (Some("120000"), _, _) => symlinks.push(path.to_string()),
            (_, Some("blob"), Some(sha)) => blobs.push((sha.to_string(), dest)),
            (_, Some("commit"), _) => {
                std::fs::create_dir_all(&dest).map_err(|e| format!("copying '{path}': {e}"))?
            }
            _ => return Err(format!("unreadable docs/ entry '{path}' at {rev}")),
        }
    }
    write_blobs(root, &blobs).ok_or_else(|| format!("could not copy docs/ at {rev}"))?;
    Ok(Some((dir, symlinks)))
}

/// Writes each blob to its path, reading them all through one `git cat-file
/// --batch` and writing each as it arrives; None when git fails or a blob is
/// missing.
fn write_blobs(root: &Path, blobs: &[(String, std::path::PathBuf)]) -> Option<()> {
    use std::io::{BufRead, Read, Write};
    if blobs.is_empty() {
        return Some(());
    }
    // The ids go in through a temporary file, so git can answer while it
    // reads them without a pipe filling up on either side.
    let mut ids = tempfile::tempfile().ok()?;
    for (sha, _) in blobs {
        writeln!(ids, "{sha}").ok()?;
    }
    std::io::Seek::rewind(&mut ids).ok()?;
    let mut child = std::process::Command::new("git")
        .args(["cat-file", "--batch"])
        .current_dir(root)
        .stdin(std::process::Stdio::from(ids))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let mut out = std::io::BufReader::new(child.stdout.take()?);
    let mut ok = true;
    for (_, dest) in blobs {
        let mut header = String::new();
        if out.read_line(&mut header).is_err() {
            ok = false;
            break;
        }
        let mut fields = header.split_whitespace();
        let (_sha, kind, size) = (fields.next(), fields.next(), fields.next());
        let size = match (kind, size.and_then(|s| s.parse::<u64>().ok())) {
            (Some("blob"), Some(size)) => size,
            _ => {
                ok = false;
                break;
            }
        };
        let written = dest
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::File::create(dest))
            .and_then(|mut file| std::io::copy(&mut (&mut out).take(size), &mut file));
        let mut newline = [0u8; 1];
        if !matches!(written, Ok(n) if n == size) || out.read_exact(&mut newline).is_err() {
            ok = false;
            break;
        }
    }
    if !ok {
        let _ = child.kill();
    }
    let exited = child.wait().ok().map(|s| s.success()).unwrap_or(false);
    (ok && exited).then_some(())
}

/// The doc gate proper. `root` is the git repository (changed set, added
/// lines); `files_root` holds the `docs/` folder the file checks read: the
/// checkout itself, or a copy of a pushed commit's docs.
fn evaluate_docs(
    root: &Path,
    files_root: &Path,
    changed_paths_override: Option<Vec<String>>,
    at: Option<&GateRev>,
) -> DocGateReport {
    // The doc gate is a trust-bearing consumer (PR #206 V-3): its changed
    // set must be observed by the Git connector, never declared by a
    // repo-supplied manifest connector.
    use crate::workflow::connector::WorkflowConnector as _;
    let connector = crate::workflow::connector::GitWorkflowConnector;
    let mut violations: Vec<DocViolation> = Vec::new();
    // Resolved once, so the changed set and the added lines read one range.
    let at_range = at.and_then(|at| at.range(root));
    let changed_paths = match (changed_paths_override, at) {
        (Some(paths), _) => paths,
        (None, None) => connector.changed_paths(root),
        (None, Some(at)) => match at_range.as_deref() {
            Some(range) => {
                match crate::workflow::connector::committed_changed_paths(root, range) {
                    Some(paths) => paths,
                    None => {
                        // git could not list the commit's changes: refuse rather
                        // than pass on an empty changed set.
                        violations.push(DocViolation {
                            rule_id: "pushed_ref".to_string(),
                            kind: "changed_set_unreadable".to_string(),
                            path: at.rev.clone(),
                            detail: format!("git could not list the changes in {range}"),
                        });
                        Vec::new()
                    }
                }
            }
            None => {
                // No committed range is knowable for this commit: refuse
                // rather than pass on an empty changed set.
                violations.push(DocViolation {
                    rule_id: "pushed_ref".to_string(),
                    kind: "no_committed_range".to_string(),
                    path: at.rev.clone(),
                    detail: format!(
                        "no committed range for {}: fetch origin/main or set an upstream",
                        at.rev
                    ),
                });
                Vec::new()
            }
        },
    };

    // 3. Load docs/manifest.json; missing or invalid JSON fails the gate.
    let manifest = match load_manifest(files_root) {
        Ok(m) => m,
        Err(e) => {
            // Keep a refusal already found for the pushed range.
            violations.push(DocViolation {
                rule_id: "manifest".to_string(),
                kind: "missing_or_invalid_manifest".to_string(),
                path: "docs/manifest.json".to_string(),
                detail: format!("docs/manifest.json missing or invalid: {e}"),
            });
            return DocGateReport {
                passed: false,
                connector_id: connector.connector_id().to_string(),
                checked_tiers: 0,
                checked_rules: 0,
                changed_paths,
                violations,
            };
        }
    };

    // 4. Tier layout hygiene: only tier + support subdirectories and
    //    allowed_root_files may live directly under docs/.
    let docs_root = files_root.join("docs");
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
        } else if path.is_file() && !manifest.allowed_root_files.iter().any(|f| f == &name) {
            hygiene_failed = true;
            violations.push(DocViolation {
                rule_id: "tier-layout".to_string(),
                kind: "unclassified_root_file".to_string(),
                path: path.to_string_lossy().to_string(),
                detail: format!("unclassified docs file '{}' at docs/ root", name),
            });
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
    for path in collect_doc_markdown_files(files_root) {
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
            .strip_prefix(files_root)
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
    let checked_tiers: usize = 3;
    for (tier_name, tier_spec) in [
        ("vision", &manifest.tiers.vision),
        ("features_api", &manifest.tiers.features_api),
        ("extend", &manifest.tiers.extend),
    ] {
        let tier_dir = files_root.join(&tier_spec.dir);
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
                files_root.join(required_file)
            } else {
                tier_dir.join(required_file)
            };
            let len = file_path.metadata().map(|m| m.len()).unwrap_or(0);
            if !file_path.is_file() || len == 0 {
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
    let checked_rules = manifest.surface_rules.len();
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
            files_root.join(&rule.target_doc)
        } else {
            files_root.join("docs").join(&rule.target_doc)
        };
        let target_len = target_doc_path.metadata().map(|m| m.len()).unwrap_or(0);
        if !target_doc_path.is_file() || target_len == 0 {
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
                let added = match at {
                    Some(at) => match committed_added_lines(root, cp, at, at_range.as_deref()) {
                        Ok(s) => s,
                        Err(detail) => {
                            violations.push(DocViolation {
                                rule_id: rule.id.clone(),
                                kind: "docs_unreadable".to_string(),
                                path: cp.clone(),
                                detail,
                            });
                            continue;
                        }
                    },
                    None => watched_added_lines(root, cp),
                };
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
        std::fs::create_dir_all(docs_dir.join("vision")).unwrap();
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
        // git keeps no empty folder: a pushed commit's docs copy needs a file
        // in each tier folder.
        for tier in ["features-api", "extend"] {
            std::fs::write(docs_dir.join(tier).join("README.md"), "# Tier\n").unwrap();
        }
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

    fn head_sha(root: &Path) -> String {
        git_out(root, &["rev-parse", "HEAD"]).trim().to_string()
    }

    #[test]
    fn a_pushed_commit_is_judged_against_its_own_docs() {
        // Every file check runs on the pushed commit's docs, never the
        // checkout's (#1076). The checkout stays on the base branch throughout.
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        let base_branch = git_out(root, &["rev-parse", "--abbrev-ref", "HEAD"])
            .trim()
            .to_string();
        let doc = root.join("docs").join("vision").join("target_doc.md");
        let base_doc = std::fs::read_to_string(&doc).unwrap();
        let commit_on = |branch: &str, server: &str, doc_text: Option<&str>| -> String {
            run_git(root, &["checkout", "-q", "-B", branch, &base_branch]);
            std::fs::write(root.join("src").join("server.rs"), server).unwrap();
            match doc_text {
                Some(text) => std::fs::write(&doc, text).unwrap(),
                None => run_git(root, &["rm", "-q", "docs/vision/target_doc.md"]),
            }
            run_git(root, &["add", "-A"]);
            run_git(root, &["commit", "-q", "-m", branch]);
            let sha = head_sha(root);
            run_git(root, &["checkout", "-q", &base_branch]);
            sha
        };
        let at = |rev: &str| GateRev {
            rev: rev.to_string(),
            branch: None,
        };
        let kinds = |rev: &str| -> Vec<String> {
            evaluate_doc_gate_at(root, None, Some(&at(rev)))
                .violations
                .into_iter()
                .map(|v| v.kind)
                .collect()
        };

        // Documented only in the pushed commit: passes from the base checkout.
        let documented = commit_on(
            "documented",
            "pub trait BrandNewEntryPoint {}\n",
            Some("## Introduction\nThe target_doc surface: BrandNewEntryPoint."),
        );
        assert_eq!(kinds(&documented), Vec::<String>::new());

        // Documented only in the checkout: the pushed commit is refused.
        let undocumented = commit_on(
            "undocumented",
            "pub trait BrandNewEntryPoint {}\n",
            Some("## Introduction\nThe target_doc surface, v2."),
        );
        std::fs::write(
            &doc,
            "## Introduction\nThe target_doc surface: BrandNewEntryPoint.",
        )
        .unwrap();
        assert!(
            kinds(&undocumented).contains(&"undocumented_public_identifier".to_string()),
            "{:?}",
            kinds(&undocumented)
        );
        std::fs::write(&doc, &base_doc).unwrap();

        // A doc the pushed commit deletes or empties is missing, though the
        // checkout still has it.
        let deleted = commit_on("deleted", "fn v3() {}\n", None);
        assert!(kinds(&deleted).contains(&"missing_target_doc".to_string()));
        let emptied = commit_on("emptied", "fn v3() {}\n", Some(""));
        assert!(kinds(&emptied).contains(&"missing_target_doc".to_string()));

        // The pushed commit's manifest is judged against its own docs: it
        // requires a file that only the commit has.
        run_git(root, &["checkout", "-q", "-B", "manifest", &base_branch]);
        let manifest_path = root.join("docs").join("manifest.json");
        let manifest = std::fs::read_to_string(&manifest_path).unwrap().replace(
            r#""dir": "docs/extend", "description": "Extend tier", "required_files": []"#,
            r#""dir": "docs/extend", "description": "Extend tier", "required_files": ["guide.md"]"#,
        );
        std::fs::write(&manifest_path, manifest).unwrap();
        std::fs::write(
            root.join("docs").join("extend").join("guide.md"),
            "# Guide\n",
        )
        .unwrap();
        run_git(root, &["add", "-A"]);
        run_git(root, &["commit", "-q", "-m", "required file"]);
        let required = head_sha(root);
        run_git(root, &["checkout", "-q", &base_branch]);
        assert!(!root.join("docs").join("extend").join("guide.md").exists());
        assert_eq!(kinds(&required), Vec::<String>::new());

        // The reverse: the commit's manifest requires a file only the
        // checkout has, so the commit is refused.
        run_git(root, &["checkout", "-q", "-B", "lacking", &base_branch]);
        let manifest = std::fs::read_to_string(&manifest_path).unwrap().replace(
            r#""dir": "docs/extend", "description": "Extend tier", "required_files": []"#,
            r#""dir": "docs/extend", "description": "Extend tier", "required_files": ["only-here.md"]"#,
        );
        std::fs::write(&manifest_path, manifest).unwrap();
        run_git(root, &["commit", "-q", "-am", "requires a file it lacks"]);
        let lacking = head_sha(root);
        run_git(root, &["checkout", "-q", &base_branch]);
        let only_here = root.join("docs").join("extend").join("only-here.md");
        std::fs::write(&only_here, "# Only in the checkout\n").unwrap();
        assert!(
            kinds(&lacking).contains(&"missing_required_tier_file".to_string()),
            "{:?}",
            kinds(&lacking)
        );
        std::fs::remove_file(&only_here).unwrap();

        // Whether the gate applies comes from the pushed commit's manifest: a
        // commit without one is not checked, whatever the checkout holds, and
        // a commit with one is checked though the checkout has none.
        run_git(root, &["checkout", "-q", "-B", "no-manifest", &base_branch]);
        run_git(root, &["rm", "-q", "docs/manifest.json"]);
        std::fs::write(
            root.join("src").join("server.rs"),
            "pub trait Unchecked {}\n",
        )
        .unwrap();
        run_git(root, &["commit", "-q", "-am", "no manifest"]);
        let no_manifest = head_sha(root);
        run_git(root, &["checkout", "-q", &base_branch]);
        assert!(manifest_path.is_file());
        assert_eq!(kinds(&no_manifest), Vec::<String>::new());
        std::fs::remove_file(&manifest_path).unwrap();
        assert!(kinds(&undocumented).contains(&"undocumented_public_identifier".to_string()));
    }

    #[test]
    fn a_pushed_commit_with_a_docs_symlink_is_refused_and_a_submodule_kept() {
        // With a manifest, a symlink under docs/ (or docs itself a symlink)
        // refuses the push; without one the gate does not apply. A submodule
        // is an empty
        // folder the layout checks still see, and it is not a file, so it
        // cannot stand in for a required doc.
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        let commit = head_sha(root);
        let base_branch = git_out(root, &["rev-parse", "--abbrev-ref", "HEAD"])
            .trim()
            .to_string();
        let kinds = |rev: &str| -> Vec<String> {
            let at = GateRev {
                rev: rev.to_string(),
                branch: None,
            };
            evaluate_doc_gate_at(root, None, Some(&at))
                .violations
                .into_iter()
                .map(|v| v.kind)
                .collect()
        };

        run_git(root, &["checkout", "-q", "-b", "link"]);
        let sha = git_stdin_out(
            root,
            &["hash-object", "-w", "--stdin"],
            "vision/target_doc.md",
        );
        run_git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("120000,{sha},docs/link"),
            ],
        );
        run_git(root, &["commit", "-q", "-m", "link"]);
        let link = head_sha(root);
        assert_eq!(kinds(&link), vec!["docs_unreadable".to_string()]);

        // Without a manifest the doc gate does not apply, symlink or not,
        // and its docs are not even read.
        run_git(root, &["rm", "-q", "docs/manifest.json"]);
        run_git(root, &["commit", "-q", "-m", "no manifest"]);
        let unmanaged = head_sha(root);
        assert_eq!(kinds(&unmanaged), Vec::<String>::new());
        // docs itself a symlink: refused, not skipped as manifest-free.
        run_git(root, &["checkout", "-q", &base_branch]);
        run_git(root, &["checkout", "-q", "-b", "docs-link"]);
        run_git(root, &["rm", "-q", "-r", "--cached", "docs"]);
        let sha = git_stdin_out(root, &["hash-object", "-w", "--stdin"], "elsewhere");
        run_git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("120000,{sha},docs"),
            ],
        );
        run_git(root, &["commit", "-q", "-m", "docs is a link"]);
        let docs_link = head_sha(root);
        run_git(root, &["checkout", "-q", "-f", &base_branch]);
        assert_eq!(kinds(&docs_link), vec!["docs_unreadable".to_string()]);

        // The target doc's path holds a submodule: the doc is missing.
        run_git(root, &["checkout", "-q", &base_branch]);
        run_git(root, &["checkout", "-q", "-b", "module"]);
        run_git(root, &["rm", "-q", "--cached", "docs/vision/target_doc.md"]);
        run_git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{commit},docs/vision/target_doc.md"),
            ],
        );
        // And a required tier file's path holds one too.
        let manifest_path = root.join("docs").join("manifest.json");
        let manifest = std::fs::read_to_string(&manifest_path).unwrap().replace(
            r#""dir": "docs/extend", "description": "Extend tier", "required_files": []"#,
            r#""dir": "docs/extend", "description": "Extend tier", "required_files": ["guide.md"]"#,
        );
        std::fs::write(&manifest_path, manifest).unwrap();
        run_git(root, &["add", "docs/manifest.json"]);
        run_git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{commit},docs/extend/guide.md"),
            ],
        );
        run_git(root, &["commit", "-q", "-m", "module at the doc's path"]);
        let module = head_sha(root);
        run_git(root, &["checkout", "-q", "-f", &base_branch]);
        let (copy, _) = committed_docs_copy(root, &module).unwrap().unwrap();
        assert!(
            copy.path()
                .join("docs")
                .join("vision")
                .join("target_doc.md")
                .is_dir()
        );
        let found = kinds(&module);
        assert!(
            found.contains(&"missing_target_doc".to_string()),
            "{found:?}"
        );
        assert!(
            found.contains(&"missing_required_tier_file".to_string()),
            "{found:?}"
        );

        // The manifest-free commit's docs are never read: it still passes
        // with one of its doc blobs gone.
        let blob = git_out(
            root,
            &[
                "rev-parse",
                &format!("{unmanaged}:docs/vision/target_doc.md"),
            ],
        );
        let object = root
            .join(".git")
            .join("objects")
            .join(&blob[..2])
            .join(&blob[2..]);
        std::fs::rename(&object, object.with_extension("gone")).unwrap();
        assert_eq!(kinds(&unmanaged), Vec::<String>::new());
    }

    #[test]
    fn a_pushed_commit_whose_docs_git_cannot_read_is_refused() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        std::fs::write(
            root.join("docs").join("vision").join("target_doc.md"),
            "## Introduction\nThe target_doc surface, unreadable.",
        )
        .unwrap();
        run_git(root, &["commit", "-q", "-am", "doc"]);
        let rev = head_sha(root);
        let blob = git_out(
            root,
            &["rev-parse", &format!("{rev}:docs/vision/target_doc.md")],
        );
        let object = root
            .join(".git")
            .join("objects")
            .join(&blob[..2])
            .join(&blob[2..]);
        // Moved aside, not deleted: git writes objects read-only.
        std::fs::rename(&object, object.with_extension("gone")).unwrap();
        let at = GateRev { rev, branch: None };
        let report = evaluate_doc_gate_at(root, None, Some(&at));
        assert!(!report.passed);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.kind == "docs_unreadable"),
            "{:?}",
            report.violations
        );
    }

    #[test]
    fn a_pushed_commit_reads_added_lines_of_a_file_git_takes_for_binary() {
        // .gitattributes marks the watched file binary: without --text the
        // diff shows no added lines and the new trait would go unchecked.
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        std::fs::write(root.join(".gitattributes"), "src/server.rs binary\n").unwrap();
        run_git(root, &["add", ".gitattributes"]);
        run_git(root, &["commit", "-q", "-m", "binary attribute"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        std::fs::write(
            root.join("src").join("server.rs"),
            "pub trait HiddenInBinary {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("docs").join("vision").join("target_doc.md"),
            "## Introduction\nThe target_doc surface, v2.",
        )
        .unwrap();
        run_git(root, &["commit", "-q", "-am", "trait"]);
        let at = GateRev {
            rev: head_sha(root),
            branch: None,
        };
        let report = evaluate_doc_gate_at(root, None, Some(&at));
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.kind == "undocumented_public_identifier"),
            "{:?}",
            report.violations
        );
    }

    #[test]
    fn a_pushed_commit_reads_added_lines_past_an_external_diff_or_textconv() {
        // A textconv filter and an external diff tool that both print
        // nothing: without --no-textconv and --no-ext-diff the new trait
        // would go unchecked.
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        run_git(root, &["config", "diff.blank.textconv", "sh -c :"]);
        run_git(root, &["config", "diff.external", "true"]);
        std::fs::write(root.join(".gitattributes"), "src/server.rs diff=blank\n").unwrap();
        run_git(root, &["add", ".gitattributes"]);
        run_git(root, &["commit", "-q", "-m", "textconv"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        std::fs::write(
            root.join("src").join("server.rs"),
            "pub trait HiddenByFilter {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("docs").join("vision").join("target_doc.md"),
            "## Introduction\nThe target_doc surface, v2.",
        )
        .unwrap();
        run_git(root, &["commit", "-q", "-am", "trait"]);
        let at = GateRev {
            rev: head_sha(root),
            branch: None,
        };
        let report = evaluate_doc_gate_at(root, None, Some(&at));
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.kind == "undocumented_public_identifier"),
            "{:?}",
            report.violations
        );
    }

    #[test]
    fn a_pushed_branch_that_is_not_checked_out_is_judged() {
        // `git push origin feat` from another branch: the gate judges feat's
        // commit, not the checkout (#1076).
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        let base_branch = git_out(root, &["rev-parse", "--abbrev-ref", "HEAD"])
            .trim()
            .to_string();
        run_git(root, &["checkout", "-q", "-b", "feat"]);
        std::fs::write(root.join("src").join("server.rs"), "fn v2() {}\n").unwrap();
        run_git(root, &["commit", "-q", "-am", "surface without doc"]);
        let feat = head_sha(root);
        run_git(root, &["checkout", "-q", &base_branch]);
        let at = GateRev {
            rev: feat.clone(),
            branch: Some("feat".to_string()),
        };

        assert!(
            evaluate_doc_gate(root, None).passed,
            "the checkout has no change of its own"
        );
        let report = evaluate_doc_gate_at(root, None, Some(&at));
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.kind == "surface_changed_without_doc_update"),
            "the pushed branch's change is judged: {:?}",
            report.violations
        );

        run_git(root, &["checkout", "-q", "feat"]);
        std::fs::write(
            root.join("docs").join("vision").join("target_doc.md"),
            "## Introduction\nThe target_doc surface, v2.",
        )
        .unwrap();
        run_git(root, &["commit", "-q", "-am", "doc"]);
        let at = GateRev {
            rev: head_sha(root),
            branch: Some("feat".to_string()),
        };
        run_git(root, &["checkout", "-q", &base_branch]);
        let report = evaluate_doc_gate_at(root, None, Some(&at));
        assert!(
            report.passed,
            "the branch's committed doc update counts: {:?}",
            report.violations
        );
    }

    #[test]
    fn an_uncommitted_doc_edit_counts_mid_session_but_not_for_a_pushed_commit() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        std::fs::write(root.join("src").join("server.rs"), "fn v2() {}\n").unwrap();
        run_git(root, &["commit", "-q", "-am", "surface without doc"]);
        std::fs::write(
            root.join("docs").join("vision").join("target_doc.md"),
            "## Introduction\nThe target_doc surface, v2.",
        )
        .unwrap();

        assert!(
            evaluate_doc_gate(root, None).passed,
            "mid-session, the uncommitted doc edit still counts"
        );
        let at = GateRev {
            rev: head_sha(root),
            branch: None,
        };
        let report = evaluate_doc_gate_at(root, None, Some(&at));
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.kind == "surface_changed_without_doc_update"),
            "a pushed commit carries no doc update: {:?}",
            report.violations
        );
    }

    #[test]
    fn a_pushed_branch_with_no_merge_base_uses_its_own_upstream() {
        // No origin/main; feat tracks origin/feat and is not checked out.
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        let base_branch = git_out(root, &["rev-parse", "--abbrev-ref", "HEAD"])
            .trim()
            .to_string();
        pushed_surface_and_doc_change(root);
        std::fs::write(root.join("src").join("server.rs"), "fn v3() {}\n").unwrap();
        run_git(root, &["commit", "-q", "-am", "surface only"]);
        let feat = head_sha(root);
        run_git(root, &["update-ref", "-d", "refs/remotes/origin/main"]);
        run_git(root, &["checkout", "-q", &base_branch]);
        assert_eq!(
            crate::workflow::connector::committed_diff_range_at(root, &feat, Some("feat")),
            Some(format!("feat@{{u}}..{feat}")),
            "the pushed branch's upstream bounds the range"
        );
        let at = GateRev {
            rev: feat.clone(),
            branch: Some("feat".to_string()),
        };
        let upstream = git_out(root, &["rev-parse", "origin/feat"]);
        assert_eq!(
            at.range(root),
            Some(format!("{upstream}..{feat}")),
            "the gate fixes both ends to commit ids, so a moving ref cannot change it mid-run"
        );
        let report = evaluate_doc_gate_at(root, None, Some(&at));
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.kind == "surface_changed_without_doc_update"),
            "only the commit after the last push is judged: {:?}",
            report.violations
        );
    }

    #[test]
    fn a_pushed_commit_whose_changes_git_cannot_list_is_refused() {
        // The range resolves (commits are intact) but part of the pushed
        // commit's tree is missing, so `git diff --name-only` fails.
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        pushed_surface_and_doc_change(root);
        let feat = head_sha(root);
        // Only src/'s tree: the docs stay readable, so the listing is what fails.
        let tree = git_out(root, &["rev-parse", &format!("{feat}:src")]);
        let object = root
            .join(".git")
            .join("objects")
            .join(&tree[..2])
            .join(&tree[2..]);
        // Moved aside, not deleted: git writes objects read-only.
        std::fs::rename(&object, object.with_extension("gone")).unwrap();
        let at = GateRev {
            rev: feat,
            branch: Some("feat".to_string()),
        };
        assert!(at.range(root).is_some(), "the range itself still resolves");
        let report = evaluate_doc_gate_at(root, None, Some(&at));
        assert!(!report.passed);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.kind == "changed_set_unreadable"),
            "{:?}",
            report.violations
        );
    }

    #[test]
    fn a_pushed_commit_with_no_knowable_range_is_refused() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        run_git(root, &["update-ref", "-d", "refs/remotes/origin/main"]);
        let at = GateRev {
            rev: head_sha(root),
            branch: None,
        };
        let report = evaluate_doc_gate_at(root, None, Some(&at));
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.kind == "no_committed_range"),
            "{:?}",
            report.violations
        );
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
        // Only the branch's own changes against the fetched origin/main are
        // judged, so main's change is not charged to it.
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

    #[test]
    fn renaming_a_watched_file_away_still_needs_a_doc_update() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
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
        co_change_fixture(root);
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

    fn git_stdin_out(root: &Path, args: &[&str], input: &str) -> String {
        use std::io::Write;
        let mut child = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn git_out(root: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn commit_surface_change(root: &Path) {
        std::fs::write(root.join("src").join("server.rs"), "fn v2() {}\n").unwrap();
        run_git(root, &["commit", "-q", "-am", "surface change"]);
        run_git(root, &["commit", "-q", "--allow-empty", "-m", "later"]);
    }

    #[test]
    fn an_unrelated_origin_main_is_compared_by_tree() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        // origin/main holds the same tree with no shared history, as in a
        // shallow or unrelated clone: there is no merge base.
        let tree = git_out(root, &["rev-parse", "HEAD^{tree}"]);
        let orphan = git_out(root, &["commit-tree", &tree, "-m", "unrelated"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", &orphan]);
        commit_surface_change(root);

        assert_eq!(
            crate::workflow::connector::committed_diff_range(root).as_deref(),
            Some("refs/remotes/origin/main..HEAD")
        );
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
    fn without_origin_main_the_upstream_is_the_range() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        run_git(root, &["update-ref", "-d", "refs/remotes/origin/main"]);
        run_git(root, &["branch", "base"]);
        run_git(root, &["branch", "--set-upstream-to=base"]);
        commit_surface_change(root);

        assert_eq!(
            crate::workflow::connector::committed_diff_range(root).as_deref(),
            Some("@{u}..HEAD")
        );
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
    fn without_origin_main_or_upstream_there_is_no_committed_range() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        run_git(root, &["update-ref", "-d", "refs/remotes/origin/main"]);

        assert_eq!(crate::workflow::connector::committed_diff_range(root), None);
    }

    #[test]
    fn a_local_branch_named_origin_main_does_not_hide_the_branch_change() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);
        let changed = "fn v2() {}\n";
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
    fn machine_path_rule_flags_a_tracked_doc_with_a_non_ascii_name() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        let docs_dir = root.join("docs");
        std::fs::create_dir_all(docs_dir.join("vision")).unwrap();
        std::fs::create_dir_all(docs_dir.join("features-api")).unwrap();
        std::fs::create_dir_all(docs_dir.join("extend")).unwrap();
        std::fs::create_dir_all(docs_dir.join("superpowers")).unwrap();
        write_manifest_support_dirs(&docs_dir, r#"["docs/superpowers"]"#);
        std::fs::write(
            docs_dir.join("superpowers").join("caf\u{e9}.md"),
            "run from /home/kenton/worktree/<id>",
        )
        .unwrap();
        init_git_repo(root);
        run_git(root, &["config", "core.quotePath", "true"]);
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "baseline"]);

        let report = evaluate_doc_gate(root, None);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.kind == "maintainer_machine_path"),
            "tracked non-ASCII doc with machine path must be flagged: {:?}",
            report.violations
        );
    }

    #[test]
    fn failing_committed_added_lines_read_emits_docs_unreadable_violation() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path();
        co_change_fixture(root);

        let at = GateRev {
            rev: "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string(),
            branch: None,
        };
        let report = evaluate_docs(
            root,
            root,
            Some(vec!["src/server.rs".to_string()]),
            Some(&at),
        );

        assert!(
            report.violations.iter().any(|v| {
                v.kind == "docs_unreadable"
                    && v.path == "src/server.rs"
                    && v.detail.contains("failed to read 'src/server.rs' at")
            }),
            "expected docs_unreadable violation, got {:?}",
            report.violations
        );
        assert!(
            !report
                .violations
                .iter()
                .any(|v| v.kind == "undocumented_public_identifier"),
            "must not emit undocumented_public_identifier when source is unreadable: {:?}",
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
