//! Pluggable workflow lifecycle connectors: workspace scope capture, state
//! digests, changed-surface detection, and lifecycle trigger installation.

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::Digest;

use crate::task::gate::GateScope;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerInstallReport {
    pub connector_id: String,
    pub installed_paths: Vec<String>,
    pub details: String,
}

pub trait WorkflowConnector: Send + Sync {
    fn connector_id(&self) -> &str;
    fn capture_scope(&self, root: &Path) -> GateScope;
    fn capture_state_digest(&self, root: &Path) -> (String, String);
    fn changed_paths(&self, root: &Path) -> Vec<String>;
    fn install_triggers(&self, root: &Path) -> Result<TriggerInstallReport>;
}

// ---------- Git connector ----------

const GIT_CONNECTOR_ID: &str = "git";

fn run_git(root: &Path, args: &[&str]) -> Option<std::process::Output> {
    std::process::Command::new("git")
        .arg("-C")
        .arg(root.to_string_lossy().as_ref())
        .args(args)
        .output()
        .ok()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

/// The ONE shared committed-diff baseline for changed-set consumers
/// (Git connector `changed_paths`, doc gate `watched_added_lines`).
///
/// Baseline, named deliberately: the branch's own changes,
/// `<merge-base of origin/main and HEAD>..HEAD`, when `origin/main` and HEAD
/// have a merge base; else `@{u}..HEAD` when an upstream resolves; else
/// `refs/remotes/origin/main..HEAD` (a tree diff) when `origin/main` resolves;
/// else `None`. `origin/main` is the local remote-tracking ref, as last
/// fetched.
/// Not `@{u}..HEAD` first: after a merge of main that range holds main's own
/// changes, and it drops the branch's commits from before its last push (a
/// doc updated there no longer counts).
/// There is deliberately NO silent `HEAD~1..HEAD` degradation: a one-commit
/// range would make enforcement depend on checkout shape and under-report
/// multi-commit work. `None` means "no committed range is knowable here";
/// callers fall back to the uncommitted (porcelain) set only.
pub(crate) fn committed_diff_range(root: &Path) -> Option<String> {
    committed_diff_range_at(root, "HEAD", None)
}

/// [`committed_diff_range`] anchored on `rev` instead of HEAD: the pre-push
/// hook gates each pushed commit, which need not be checked out (#1076).
/// `branch` names the pushed local branch, whose upstream (`<branch>@{u}`)
/// stands in for HEAD's `@{u}`; without it a non-HEAD `rev` has no upstream
/// step.
pub(crate) fn committed_diff_range_at(
    root: &Path,
    rev: &str,
    branch: Option<&str>,
) -> Option<String> {
    let merge_base = run_git(root, &["merge-base", "refs/remotes/origin/main", rev])
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(base) = merge_base {
        return Some(format!("{base}..{rev}"));
    }
    let resolves = |r: &str| {
        run_git(root, &["rev-parse", "--verify", "--quiet", r])
            .map(|o| o.status.success())
            .unwrap_or(false)
    };
    let upstream = match branch {
        // `<branch>@{u}` takes the short name: git does not resolve
        // `refs/heads/<branch>@{u}`.
        Some(b) => Some(format!("{b}@{{u}}")),
        None if rev == "HEAD" => Some("@{u}".to_string()),
        None => None,
    };
    if let Some(up) = upstream.filter(|u| resolves(u)) {
        return Some(format!("{up}..{rev}"));
    }
    // No merge base (a shallow or unrelated history may lack one) and no
    // upstream: compare origin/main's tree with the commit, as before this
    // range change. A two-dot diff of two commits compares their trees and
    // needs no shared history.
    resolves("refs/remotes/origin/main").then(|| format!("refs/remotes/origin/main..{rev}"))
}

/// The paths a committed range changes, or None when git could not list
/// them. `--no-renames`: a rename reports both its old and new path, so a
/// watched file renamed away still counts.
pub(crate) fn committed_changed_paths(root: &Path, range: &str) -> Option<Vec<String>> {
    let out = run_git(root, &["diff", "--name-only", "--no-renames", "-z", range])
        .filter(|o| o.status.success())?;
    Some(
        String::from_utf8_lossy(&out.stdout)
            .split('\0')
            .map(normalize_path)
            .filter(|p| !p.is_empty())
            .collect(),
    )
}

/// A path from NUL-delimited Git output (`-z`): never quoted, and with
/// renames off never `old -> new`. Git always separates with `/`, so a `\\`
/// is part of a file name and is kept.
fn normalize_path(p: &str) -> String {
    p.trim_start_matches('/').to_string()
}

/// Default Git-backed connector. Its committed changes come from
/// [`committed_diff_range`]; uncommitted ones from `git status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GitWorkflowConnector;

impl WorkflowConnector for GitWorkflowConnector {
    fn connector_id(&self) -> &str {
        GIT_CONNECTOR_ID
    }

    fn capture_scope(&self, root: &Path) -> GateScope {
        // Exact logic from historical GateScope::capture.
        let root = root.canonicalize().ok();
        let git_root = root.as_ref().and_then(|root| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["rev-parse", "--show-toplevel"])
                .output()
                .ok()
                .filter(|out| out.status.success())
                .and_then(|out| String::from_utf8(out.stdout).ok())
                .map(|path| std::path::PathBuf::from(path.trim()))
        });
        git_root
            .map(|git_root| {
                let worktree = git_root
                    .canonicalize()
                    .ok()
                    .map(|path| path.to_string_lossy().into_owned());
                let branch = worktree.as_ref().and_then(|worktree| {
                    std::process::Command::new("git")
                        .args(["-C", worktree, "branch", "--show-current"])
                        .output()
                        .ok()
                        .filter(|out| out.status.success())
                        .and_then(|out| String::from_utf8(out.stdout).ok())
                        .map(|name| name.trim().to_string())
                        .filter(|name| !name.is_empty())
                });
                GateScope { branch, worktree }
            })
            .unwrap_or_default()
    }

    fn capture_state_digest(&self, root: &Path) -> (String, String) {
        // Exact logic from historical compute_worktree_state in receipt.rs.
        let path_hash = sha256_hex(root.to_string_lossy().as_bytes());
        let head_sha = run_git(root, &["rev-parse", "HEAD"])
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| format!("none-{path_hash}"));
        let dirty_tree_hash = run_git(root, &["status", "--porcelain"])
            .filter(|o| o.status.success())
            .map(|o| sha256_hex(&o.stdout))
            .unwrap_or_else(|| format!("clean-{path_hash}"));
        (head_sha, dirty_tree_hash)
    }

    fn changed_paths(&self, root: &Path) -> Vec<String> {
        let mut paths = std::collections::BTreeSet::new();
        // Committed changed set against the shared baseline (see
        // committed_diff_range): a clean/committed checkout — CI, a merged
        // PR, the strict task gate — must not report an empty changed set.
        if let Some(range) = committed_diff_range(root) {
            match committed_changed_paths(root, &range) {
                Some(committed) => {
                    paths.extend(committed);
                }
                None => {
                    tracing::error!(
                        "WorkflowConnector::changed_paths: committed_changed_paths failed for range '{}' at '{}'; attempting conservative fallback",
                        range,
                        root.display()
                    );
                    // Conservative fallback/re-check: prefer diff-tree on HEAD,
                    // then show --name-only. Better to over-include than silently
                    // report an empty committed change set.
                    let fallback = run_git(
                        root,
                        &[
                            "diff-tree",
                            "--no-commit-id",
                            "--name-only",
                            "-r",
                            "--no-renames",
                            "-z",
                            "HEAD",
                        ],
                    )
                    .filter(|o| o.status.success())
                    .map(|o| {
                        String::from_utf8_lossy(&o.stdout)
                            .split('\0')
                            .map(normalize_path)
                            .filter(|p| !p.is_empty())
                            .collect::<Vec<_>>()
                    })
                    .or_else(|| {
                        run_git(
                            root,
                            &[
                                "show",
                                "--name-only",
                                "--format=",
                                "--no-renames",
                                "-z",
                                "HEAD",
                            ],
                        )
                        .filter(|o| o.status.success())
                        .map(|o| {
                            String::from_utf8_lossy(&o.stdout)
                                .split('\0')
                                .map(normalize_path)
                                .filter(|p| !p.is_empty())
                                .collect::<Vec<_>>()
                        })
                    });
                    if let Some(fb) = fallback {
                        paths.extend(fb);
                    } else {
                        tracing::error!(
                            "WorkflowConnector::changed_paths: conservative fallback also failed for '{}' (range '{}'); committed change set may be incomplete",
                            root.display(),
                            range
                        );
                    }
                }
            }
        }
        if let Some(out) = run_git(root, &["status", "--porcelain", "--no-renames", "-z"])
            && out.status.success()
        {
            for line in String::from_utf8_lossy(&out.stdout).split('\0') {
                if line.len() < 4 {
                    continue;
                }
                let norm = normalize_path(&line[3..]);
                if !norm.is_empty() {
                    paths.insert(norm);
                }
            }
        }
        paths.into_iter().collect()
    }

    fn install_triggers(&self, root: &Path) -> Result<TriggerInstallReport> {
        let _ = crate::task::hook_hygiene(root);
        let hooks_dir = run_git(root, &["rev-parse", "--git-path", "hooks"])
            .and_then(|o| {
                if o.status.success() {
                    String::from_utf8(o.stdout).ok()
                } else {
                    None
                }
            })
            .map(|p| {
                let p = p.trim();
                if p.starts_with('/') {
                    PathBuf::from(p)
                } else {
                    root.join(p)
                }
            })
            .or_else(|| Some(root.join(".git").join("hooks")))
            .unwrap_or_else(|| root.join(".git").join("hooks"));
        if !hooks_dir.is_dir() {
            return Err(anyhow::anyhow!(
                "git hooks directory not found at {}",
                hooks_dir.display()
            ));
        }
        let pre_push_path = hooks_dir.join("pre-push");
        if !pre_push_path.exists() {
            std::fs::write(&pre_push_path, crate::task::SCAFFOLDED_PRE_PUSH_HOOK)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(
                    &pre_push_path,
                    std::fs::Permissions::from_mode(0o755),
                );
            }
        }
        let pre_commit_path = hooks_dir.join("pre-commit");
        if !pre_commit_path.exists() {
            std::fs::write(&pre_commit_path, crate::task::SCAFFOLDED_PRE_COMMIT_HOOK)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(
                    &pre_commit_path,
                    std::fs::Permissions::from_mode(0o755),
                );
            }
        }
        let ns_dir = root.join(".NeuroStrata");
        std::fs::create_dir_all(&ns_dir)?;
        let triggers_path = ns_dir.join("workflow-triggers.json");
        let mut installed_paths = vec![triggers_path.to_string_lossy().to_string()];
        if pre_push_path.exists() {
            installed_paths.push(pre_push_path.to_string_lossy().to_string());
        }
        if pre_commit_path.exists() {
            installed_paths.push(pre_commit_path.to_string_lossy().to_string());
        }
        let json = serde_json::json!({
            "connector_id": GIT_CONNECTOR_ID,
            "triggers": ["pre-checkpoint", "pre-publish", "pre-commit", "pre-push"],
            "installed_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        });
        std::fs::write(&triggers_path, serde_json::to_string_pretty(&json)?)?;
        Ok(TriggerInstallReport {
            connector_id: GIT_CONNECTOR_ID.to_string(),
            installed_paths,
            details: "Git pre-push and pre-commit hooks installed/verified, .NeuroStrata/workflow-triggers.json written".to_string(),
        })
    }
}

// ---------- Manifest connector ----------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ManifestTriggers {
    List(Vec<String>),
    Map(std::collections::BTreeMap<String, String>),
}

impl Default for ManifestTriggers {
    fn default() -> Self {
        Self::List(default_triggers())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ManifestScope {
    Gate(GateScope),
    Paths(Vec<String>),
}

/// Config struct for the manifest connector.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkflowConnectorManifest {
    #[serde(default = "default_connector_id", alias = "connector")]
    pub connector_id: String,
    #[serde(default)]
    pub scope: Option<ManifestScope>,
    #[serde(default)]
    pub stream: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub revision_id: Option<String>,
    #[serde(default)]
    pub dirty_state_hash: Option<String>,
    #[serde(default)]
    pub changed_paths: Vec<String>,
    #[serde(default)]
    pub triggers: ManifestTriggers,
}

fn default_connector_id() -> String {
    "manifest".to_string()
}

fn default_triggers() -> Vec<String> {
    vec!["pre-checkpoint".to_string(), "pre-publish".to_string()]
}

/// Manifest-backed connector for non-Git workspaces.
#[derive(Debug, Clone)]
pub struct ManifestWorkflowConnector {
    pub manifest: WorkflowConnectorManifest,
}

impl ManifestWorkflowConnector {
    /// Single parse point for every manifest entry path (env var or
    /// discovered file), so load-time validation cannot be bypassed.
    fn load_manifest_file(manifest_path: PathBuf) -> Result<Self> {
        let json = std::fs::read_to_string(&manifest_path)?;
        let manifest: WorkflowConnectorManifest = serde_json::from_str(&json)?;
        // A manifest must never impersonate the Git connector: "git" is the
        // identity of pure git observation, and a repo-supplied file
        // attesting it would corrupt audit trails that key on connector_id.
        if manifest.connector_id.eq_ignore_ascii_case(GIT_CONNECTOR_ID) {
            return Err(anyhow::anyhow!(
                "workflow-connector manifest must not declare connector_id \"git\""
            ));
        }
        Ok(Self { manifest })
    }

    pub fn from_file(root: &Path) -> Result<Self> {
        // Check NEUROSTRATA_WORKFLOW_CONNECTOR_FILE env var
        if let Ok(env_path) = std::env::var("NEUROSTRATA_WORKFLOW_CONNECTOR_FILE") {
            let env_path = PathBuf::from(env_path);
            if env_path.is_file() {
                return Self::load_manifest_file(env_path);
            }
        }
        // Check for .NeuroStrata/workflow-connector.json in root and ancestors
        let mut path = root.to_path_buf();
        for _ in 0..4 {
            let candidate = path.join(".NeuroStrata").join("workflow-connector.json");
            if candidate.is_file() {
                return Self::load_manifest_file(candidate);
            }
            path.pop();
        }
        Err(anyhow::anyhow!("no workflow-connector.json found"))
    }
}

impl WorkflowConnector for ManifestWorkflowConnector {
    fn connector_id(&self) -> &str {
        &self.manifest.connector_id
    }

    fn capture_scope(&self, root: &Path) -> GateScope {
        let scope_gate = match &self.manifest.scope {
            Some(ManifestScope::Gate(g)) => Some(g),
            _ => None,
        };
        let stream = scope_gate
            .and_then(|s| s.branch.clone())
            .or_else(|| self.manifest.stream.clone());
        let workspace = scope_gate
            .and_then(|s| s.worktree.clone())
            .or_else(|| self.manifest.workspace.clone())
            .or_else(|| {
                root.canonicalize()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
                    .or_else(|| Some(root.to_string_lossy().to_string()))
            });
        GateScope {
            branch: stream,
            worktree: workspace,
        }
    }

    fn capture_state_digest(&self, root: &Path) -> (String, String) {
        let path_hash = sha256_hex(root.to_string_lossy().as_bytes());
        let revision_id = self
            .manifest
            .revision_id
            .clone()
            .unwrap_or_else(|| format!("manifest-rev-{path_hash}"));
        let dirty_state_hash = self
            .manifest
            .dirty_state_hash
            .clone()
            .unwrap_or_else(|| format!("manifest-clean-{path_hash}"));
        (revision_id, dirty_state_hash)
    }

    fn changed_paths(&self, _root: &Path) -> Vec<String> {
        let mut paths = self.manifest.changed_paths.clone();
        paths.sort();
        paths.dedup();
        paths
    }

    fn install_triggers(&self, root: &Path) -> Result<TriggerInstallReport> {
        let ns_dir = root.join(".NeuroStrata");
        std::fs::create_dir_all(&ns_dir)?;
        let triggers_path = ns_dir.join("workflow-triggers.json");
        let json = serde_json::json!({
            "connector_id": self.manifest.connector_id,
            "triggers": self.manifest.triggers,
            "installed_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        });
        std::fs::write(&triggers_path, serde_json::to_string_pretty(&json)?)?;
        Ok(TriggerInstallReport {
            connector_id: self.manifest.connector_id.clone(),
            installed_paths: vec![triggers_path.to_string_lossy().to_string()],
            details: "manifested workflow triggers written".to_string(),
        })
    }
}

// ---------- Resolve workflow connector ----------

pub fn resolve_workflow_connector(root: &Path) -> Box<dyn WorkflowConnector> {
    if let Ok(env_path) = std::env::var("NEUROSTRATA_WORKFLOW_CONNECTOR_FILE") {
        let env_path = PathBuf::from(env_path);
        if env_path.is_file()
            && let Ok(connector) = ManifestWorkflowConnector::from_file(&env_path)
        {
            return Box::new(connector);
        }
    }
    let mut path = root.to_path_buf();
    for _ in 0..4 {
        let candidate = path.join(".NeuroStrata").join("workflow-connector.json");
        if candidate.is_file()
            && let Ok(connector) = ManifestWorkflowConnector::from_file(root)
        {
            return Box::new(connector);
        }
        path.pop();
    }
    Box::new(GitWorkflowConnector)
}

// ---------- Unit tests ----------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn manifest_connector_captures_scope_and_digest_without_git() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let manifest_path = root.join(".NeuroStrata").join("workflow-connector.json");
        std::fs::create_dir_all(root.join(".NeuroStrata")).unwrap();
        std::fs::write(
            &manifest_path,
            serde_json::json!({
                "connector_id": "manifest",
                "stream": "main",
                "workspace": "/custom/workspace",
                "revision_id": "manifest-rev-123",
                "dirty_state_hash": "manifest-clean-456",
                "changed_paths": ["src/workflow/mod.rs"],
                "triggers": ["pre-checkpoint", "pre-publish"]
            })
            .to_string(),
        )
        .unwrap();

        let connector = resolve_workflow_connector(root);
        // The manifest connector's OWN non-trust surface (status display):
        // it serves its declared scope and digest through the trait.
        let scope = connector.capture_scope(root);
        assert_eq!(scope.branch.as_deref(), Some("main"));
        assert_eq!(scope.worktree.as_deref(), Some("/custom/workspace"));

        let digest = connector.capture_state_digest(root);
        assert_eq!(digest.0, "manifest-rev-123");
        assert_eq!(digest.1, "manifest-clean-456");
        // Trust-bearing paths must NOT serve those declared values (V-3):
        // GateScope::capture and compute_worktree_state observe via Git.
        let gate_scope = crate::task::gate::GateScope::capture(root);
        assert_ne!(gate_scope.worktree.as_deref(), Some("/custom/workspace"));
        let receipt_state = crate::task::receipt::compute_worktree_state(root);
        assert_ne!(receipt_state.0, "manifest-rev-123");
        assert_ne!(receipt_state.1, "manifest-clean-456");

        let report = connector.install_triggers(root).unwrap();
        assert_eq!(report.connector_id, "manifest");
        assert!(
            report
                .installed_paths
                .iter()
                .any(|p| p.ends_with("workflow-triggers.json"))
        );

        let changed = connector.changed_paths(root);
        assert_eq!(changed, vec!["src/workflow/mod.rs".to_string()]);
    }

    #[test]
    fn manifest_connector_parses_documented_object_triggers_and_scope() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let manifest_path = root.join(".NeuroStrata").join("workflow-connector.json");
        std::fs::create_dir_all(root.join(".NeuroStrata")).unwrap();
        std::fs::write(
            &manifest_path,
            serde_json::json!({
                "connector": "jj",
                "scope": { "branch": "feat/custom", "worktree": "/workspace/project" },
                "triggers": {
                    "pre_checkpoint": "jj status",
                    "pre_publish": "neurostrata-mcp task gate MyProject --strict && neurostrata-mcp doc-gate"
                }
            })
            .to_string(),
        )
        .unwrap();

        let connector = resolve_workflow_connector(root);
        assert_eq!(connector.connector_id(), "jj");
        let scope = connector.capture_scope(root);
        assert_eq!(scope.branch.as_deref(), Some("feat/custom"));
        assert_eq!(scope.worktree.as_deref(), Some("/workspace/project"));
    }

    #[test]
    fn receipt_state_ignores_manifest_attestation_in_git_repo() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let run = |args: &[&str]| {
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
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "worker@example.com"]);
        run(&["config", "user.name", "worker"]);
        std::fs::write(root.join("tracked.txt"), "v1").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "baseline"]);
        // Plant a manifest connector that attests a static declared state.
        std::fs::create_dir_all(root.join(".NeuroStrata")).unwrap();
        std::fs::write(
            root.join(".NeuroStrata").join("workflow-connector.json"),
            serde_json::json!({
                "connector_id": "manifest",
                "revision_id": "declared-rev-0000",
                "dirty_state_hash": "declared-clean-hash",
                "changed_paths": []
            })
            .to_string(),
        )
        .unwrap();
        let state = crate::task::receipt::compute_worktree_state(root);
        assert_ne!(
            state.0, "declared-rev-0000",
            "receipt must not bind the declared revision"
        );
        assert_ne!(
            state.1, "declared-clean-hash",
            "receipt must not bind the declared hash"
        );
        assert_eq!(state, GitWorkflowConnector.capture_state_digest(root));
        // Dirtying the tree must change the observed state.
        std::fs::write(root.join("tracked.txt"), "v2").unwrap();
        let dirty = crate::task::receipt::compute_worktree_state(root);
        assert_ne!(
            dirty, state,
            "receipt state must change when the tree changes"
        );
        // Committing must change it again (HEAD observation), still not declared.
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "change"]);
        let committed = crate::task::receipt::compute_worktree_state(root);
        assert_ne!(committed, dirty);
        assert_ne!(committed.0, "declared-rev-0000");
    }

    #[test]
    fn manifest_connector_rejects_git_connector_id() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".NeuroStrata")).unwrap();
        std::fs::write(
            root.join(".NeuroStrata").join("workflow-connector.json"),
            serde_json::json!({ "connector_id": "git", "revision_id": "x" }).to_string(),
        )
        .unwrap();
        assert!(
            ManifestWorkflowConnector::from_file(root).is_err(),
            "a manifest declaring connector_id \"git\" must be rejected at load"
        );
    }

    #[test]
    fn git_connector_changed_paths_include_committed_changes() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let run = |args: &[&str]| {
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
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "worker@example.com"]);
        run(&["config", "user.name", "worker"]);
        std::fs::write(root.join("watched.txt"), "v1").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "baseline"]);
        // Pin the deliberate baseline: origin/main at the baseline commit.
        run(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        std::fs::write(root.join("watched.txt"), "v2").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "committed surface change"]);
        // Tree is clean: a porcelain-only changed set would be empty here.
        let changed = GitWorkflowConnector.changed_paths(root);
        assert!(
            changed.iter().any(|p| p == "watched.txt"),
            "committed change must be in changed_paths, got {changed:?}"
        );
    }

    /// A `\\` is part of a file name on Unix, not a separator: such a file
    /// must not stand in for the `/` path of the same spelling.
    #[cfg(unix)]
    #[test]
    fn git_connector_changed_paths_keep_backslashes_in_names() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(args)
                .output()
                .expect("git available in test env");
            assert!(out.status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "worker@example.com"]);
        run(&["config", "user.name", "worker"]);
        std::fs::write(root.join("base.txt"), "v1").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "baseline"]);
        run(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        std::fs::write(root.join("docs\\committed.md"), "x").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "backslash name"]);
        std::fs::write(root.join("docs\\dirty.md"), "x").unwrap();
        let changed = GitWorkflowConnector.changed_paths(root);
        for name in ["docs\\committed.md", "docs\\dirty.md"] {
            assert!(
                changed.iter().any(|p| p == name),
                "{name} missing: {changed:?}"
            );
        }
        assert!(
            !changed.iter().any(|p| p.starts_with("docs/")),
            "a backslash name became a docs/ path: {changed:?}"
        );
    }

    #[test]
    fn git_connector_install_triggers_writes_hooks_in_fresh_repo() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let hooks_dir = root.join(".git").join("hooks");
        std::fs::create_dir_all(&hooks_dir).unwrap();

        let report = GitWorkflowConnector.install_triggers(root).unwrap();
        assert_eq!(report.connector_id, "git");
        assert!(hooks_dir.join("pre-push").is_file());
        assert!(hooks_dir.join("pre-commit").is_file());
        assert!(
            report
                .installed_paths
                .iter()
                .any(|p| p.ends_with("pre-push"))
        );
        assert!(
            report
                .installed_paths
                .iter()
                .any(|p| p.ends_with("pre-commit"))
        );
    }
}
