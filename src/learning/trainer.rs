//! Local training loop for Laya-based deduplication candidates.
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::judgment::laya_onnx::{LocalTrainingRuntime, ModelVersion};
use crate::laya::{
    LAYA_PAIR_FEATURE_NAMES, LAYA_PAIR_FEATURE_SCHEMA_V1, build_calibrated_linear_onnx,
};

/// Every `laya_pair_v1` feature is a similarity or ratio in [0, 1]. Out-of-range
/// or non-finite vectors are not "real" schema observations.
pub fn pair_features_are_valid(features: &[f32; 6]) -> bool {
    features
        .iter()
        .all(|value| value.is_finite() && (0.0..=1.0).contains(value))
}

/// One labeled training row: either a real 6-feature pair vector or the legacy
/// scalar score (mapped deterministically by `legacy_score_to_features`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairTrainingExample {
    #[serde(default)]
    pub features: Option<[f32; 6]>,
    /// Legacy scalar score (vector similarity or old pair score).
    #[serde(default)]
    pub score: Option<f32>,
    pub label: bool,
}

impl PairTrainingExample {
    /// True only for a valid full-schema feature vector, never a legacy scalar
    /// or an out-of-range array.
    pub fn has_real_features(&self) -> bool {
        self.features
            .is_some_and(|features| pair_features_are_valid(&features))
    }
}

/// Fitted linear scorer over the 6-feature pair vector.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinearModel {
    pub weights: [f32; 6],
    pub bias: f32,
}

/// Deterministic mapping of a legacy scalar score into the 6-feature space.
/// The old score was a similarity proxy (vector distance complement or
/// Jaccard-ish token overlap) over one observed signal, so it lands on the
/// similarity feature it measured and every unobserved feature is zero. The
/// earlier correlated fan-out (`[s, s, s*0.8, ...]`) invented agreement the
/// data never showed.
pub fn legacy_score_to_features(score: f32) -> [f32; 6] {
    let s = if score.is_finite() {
        score.clamp(0.0, 1.0)
    } else {
        0.0
    };
    [s, 0.0, 0.0, 0.0, 0.0, 0.0]
}

/// Probability handed to the temperature fitter for one logit. The sigmoid is
/// clamped away from 0/1: at saturation the fitter would receive exact
/// endpoints and cannot recover a finite temperature from them.
fn temperature_fit_probability(logit: f32) -> f32 {
    let p = 1.0 / (1.0 + (-logit).exp());
    p.clamp(1e-6, 1.0 - 1e-6)
}

/// The 6 features a training example contributes; legacy rows are mapped.
pub fn example_to_features(ex: &PairTrainingExample) -> [f32; 6] {
    ex.features
        .unwrap_or_else(|| legacy_score_to_features(ex.score.unwrap_or(0.0)))
}

/// Parse one JSONL row into a training example. Accepts the canonical
/// `features`/`score`/`label` keys and the legacy `logit`/`is_duplicate`/
/// `decision`/`outcome`/DecisionObservation shapes so old datasets keep
/// training instead of silently shrinking to zero pairs.
pub fn parse_pair_training_example(value: &serde_json::Value) -> Option<PairTrainingExample> {
    let label = value
        .get("label")
        .and_then(|v| v.as_bool())
        .or_else(|| value.get("is_duplicate").and_then(|v| v.as_bool()))
        .or_else(|| {
            value
                .get("decision")
                .and_then(|v| v.as_str())
                .or_else(|| value.get("outcome").and_then(|v| v.as_str()))
                .and_then(duplicate_label_from_wording)
        })?;
    let parse_features = |key: &str| -> (bool, Option<[f32; 6]>) {
        let Some(v) = value.get(key) else {
            return (false, None);
        };
        let Some(arr) = v.as_array() else {
            return (true, None);
        };
        if arr.len() != 6 {
            return (true, None);
        }
        let mut out = [0.0f32; 6];
        for (i, x) in arr.iter().enumerate() {
            let Some(f) = x.as_f64() else {
                return (true, None);
            };
            out[i] = f as f32;
        }
        if !pair_features_are_valid(&out) {
            return (true, None);
        }
        (true, Some(out))
    };
    let (features_present, features) = {
        let (p1, v1) = parse_features("features");
        if p1 {
            (true, v1)
        } else {
            let (p2, v2) = parse_features("pair_features");
            (p2, v2)
        }
    };
    let score = value
        .get("score")
        .and_then(|v| v.as_f64())
        .or_else(|| value.get("logit").and_then(|v| v.as_f64()))
        .or_else(|| value.get("similarity_score").and_then(|v| v.as_f64()))
        .or_else(|| similarity_from_observation_row(value))
        .map(|v| v as f32)
        .filter(|v| v.is_finite());
    if features_present && features.is_none() {
        // Invalid declared feature array: fail closed. Do not silently degrade
        // to a legacy score row, which would mislabel the feature contract.
        tracing::warn!("rejecting training row with invalid declared feature array");
        return None;
    }
    if features.is_none() && score.is_none() {
        return None;
    }
    Some(PairTrainingExample {
        features,
        score,
        label,
    })
}

/// Read every parseable labeled example from a JSONL file, in file order.
pub fn read_training_examples(path: &Path) -> Vec<PairTrainingExample> {
    let contents = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => {
            if path.exists() {
                tracing::warn!("unreadable training JSONL at {}: {e}", path.display());
            }
            return Vec::new();
        }
    };
    let mut examples = Vec::new();
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<serde_json::Value>(line) {
            Ok(v) => {
                if let Some(ex) = parse_pair_training_example(&v) {
                    examples.push(ex);
                }
            }
            Err(e) => tracing::warn!("malformed JSON line in {}: {e}", path.display()),
        }
    }
    examples
}

/// Deterministic L2-regularized logistic regression by full-batch gradient
/// descent. No RNG: identical examples always produce identical weights.
/// Non-finite weights are reset to zero so a degenerate row cannot poison the
/// whole model.
pub fn fit_logistic_regression(
    examples: &[([f32; 6], bool)],
    epochs: usize,
    lr: f32,
    l2: f32,
) -> LinearModel {
    let mut w = [0.0f32; 6];
    let mut b = 0.0f32;
    let n = examples.len().max(1) as f32;
    for _ in 0..epochs {
        let mut gw = [0.0f32; 6];
        let mut gb = 0.0f32;
        for (x, label) in examples {
            let y = if *label { 1.0f32 } else { 0.0f32 };
            let mut z = b;
            for i in 0..6 {
                z += w[i] * x[i];
            }
            let p = 1.0 / (1.0 + (-z).exp());
            let err = p - y;
            for i in 0..6 {
                gw[i] += err * x[i];
            }
            gb += err;
        }
        for i in 0..6 {
            let grad = (gw[i] / n) + l2 * w[i];
            w[i] -= lr * grad;
            if !w[i].is_finite() {
                w[i] = 0.0;
            }
        }
        b -= lr * (gb / n);
        if !b.is_finite() {
            b = 0.0;
        }
    }
    LinearModel {
        weights: w,
        bias: b,
    }
}

/// Training job state machine.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TrainingJobState {
    WaitingForData,
    Training,
    ProxyShadow,
    GoldShadow,
    Promoted,
    Failed(String),
}

/// Valid state transitions (enforced; prevents fake success).
impl TrainingJobState {
    pub fn can_transit_to(&self, next: &Self) -> bool {
        use TrainingJobState::*;
        match (self, next) {
            (WaitingForData, Training) => true,
            (Training, ProxyShadow) | (Training, Failed(_)) => true,
            (ProxyShadow, GoldShadow) | (ProxyShadow, Failed(_)) => true,
            (GoldShadow, Promoted) | (GoldShadow, Failed(_)) => true,
            (Promoted, _) => false,              // promoted is terminal
            (Failed(_), WaitingForData) => true, // retry from failed
            _ => false,
        }
    }
}

/// A single suite report within an evaluation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuiteReport {
    pub name: String,
    pub metrics: serde_json::Value,
}

/// Sentinel used by `EvaluationReport::default` to mean "no candidate yet".
/// It is never a real candidate identity: evaluation refuses it.
/// A candidate that was never explicitly set — used for the default
/// evaluation report. Empty string means "no real candidate"; a caller who
/// legitimately names their version `bridge-placeholder` is not rejected.
pub const NO_CANDIDATE: &str = "";

/// Evaluation report for a candidate model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluationReport {
    pub candidate: ModelVersion,
    pub suites: Vec<SuiteReport>,
}

impl Default for EvaluationReport {
    fn default() -> Self {
        Self {
            candidate: NO_CANDIDATE.to_string(),
            suites: Vec::new(),
        }
    }
}

impl EvaluationReport {
    /// An evaluation may only be attributed to a real, explicitly named
    /// candidate — never the default sentinel or a blank identity.
    pub fn has_real_candidate(&self) -> bool {
        let candidate = self.candidate.trim();
        !candidate.is_empty()
    }

    /// Compute gold metric (mean of suite metrics) — real, not fabricated.
    /// Returns None only if no suites have numeric metrics.
    pub fn gold_metrics(&self) -> Option<f64> {
        let scores: Vec<f64> = self
            .suites
            .iter()
            .filter_map(|s| s.metrics.get("score").and_then(|v| v.as_f64()))
            .collect();
        if scores.is_empty() {
            return None;
        }
        let avg = scores.iter().sum::<f64>() / scores.len() as f64;
        Some(avg)
    }
}

/// Atomic replacement target for the promoted model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveManifest {
    pub active_version: Option<ModelVersion>,
    pub previous_good_version: Option<ModelVersion>,
    pub candidate_version: Option<ModelVersion>,
    pub shadow_version: Option<ModelVersion>,
    pub provider_mode: String,
}

impl Default for ActiveManifest {
    fn default() -> Self {
        Self {
            active_version: None,
            previous_good_version: None,
            candidate_version: None,
            shadow_version: None,
            provider_mode: "none".to_string(),
        }
    }
}

/// Normalize a training version once at the CLI boundary. The provider trims
/// the manifest identity on load, so promotion must persist the same trimmed
/// value or the exact-match gating check leaves the model shadow-only.
pub fn normalize_version(raw: &str) -> ModelVersion {
    raw.trim().to_string()
}

/// Trim a persisted version, treating a blank value as absent. Older training
/// runs persisted untrimmed active versions; normalization at load time keeps
/// the standalone-write gate working after upgrade.
pub fn normalize_optional_version(raw: Option<ModelVersion>) -> Option<ModelVersion> {
    raw.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// Normalize every version field in a manifest loaded from disk.
pub fn normalize_manifest_versions(manifest: &mut ActiveManifest) {
    manifest.active_version = normalize_optional_version(manifest.active_version.take());
    manifest.previous_good_version =
        normalize_optional_version(manifest.previous_good_version.take());
    manifest.candidate_version = normalize_optional_version(manifest.candidate_version.take());
    manifest.shadow_version = normalize_optional_version(manifest.shadow_version.take());
}

/// One process-wide lock per learning root. Promotion and rollback both do a
/// read-modify-write of `active_manifest.json`; without a shared lock their
/// writes can clobber one another and lose the last control action.
static ACTIVE_MANIFEST_LOCKS: OnceLock<
    std::sync::Mutex<HashMap<std::path::PathBuf, Arc<std::sync::Mutex<()>>>>,
> = OnceLock::new();

pub fn active_manifest_lock(root: &Path) -> Arc<std::sync::Mutex<()>> {
    let key: std::path::PathBuf = root.components().collect();
    let map = ACTIVE_MANIFEST_LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut map = map.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key)
        .or_insert_with(|| Arc::new(std::sync::Mutex::new(())))
        .clone()
}

/// Promotion is only legal when the report that supplied the score and the
/// bundle that will be served both declare the exact requested identity.
pub fn assert_candidate_identity(
    version: &ModelVersion,
    report: &EvaluationReport,
    bundle_version: &str,
) -> Result<()> {
    let expected = version.trim();
    if expected.is_empty() {
        return Err(anyhow!("Promotion refused: empty requested version"));
    }
    if report.candidate.trim() != expected {
        return Err(anyhow!(
            "Promotion refused: evaluation report candidate '{}' is not the requested version '{}'",
            report.candidate,
            expected
        ));
    }
    if bundle_version.trim() != expected {
        return Err(anyhow!(
            "Promotion refused: candidate bundle version '{}' is not the requested version '{}'",
            bundle_version,
            expected
        ));
    }
    Ok(())
}

/// Local training runtime wrapper used by the coordinator.
pub struct Trainer {
    runtime: Arc<LocalTrainingRuntime>,
}

fn calibration_row_key(example: &([f32; 6], bool)) -> ([u32; 6], bool) {
    let mut bits = [0u32; 6];
    for (slot, value) in bits.iter_mut().zip(example.0.iter()) {
        *slot = value.to_bits();
    }
    (bits, example.1)
}

fn filter_overlapping_calibration(
    train: &[([f32; 6], bool)],
    cal: Vec<([f32; 6], bool)>,
) -> Vec<([f32; 6], bool)> {
    let mut remaining: std::collections::HashMap<([u32; 6], bool), usize> =
        std::collections::HashMap::new();
    for row in train {
        *remaining.entry(calibration_row_key(row)).or_insert(0) += 1;
    }
    cal.into_iter()
        .filter(|row| match remaining.get_mut(&calibration_row_key(row)) {
            Some(count) if *count > 0 => {
                *count -= 1;
                false
            }
            _ => true,
        })
        .collect()
}

type FeatureExample = ([f32; 6], bool);
type CalibrationSplit = (Vec<FeatureExample>, Vec<FeatureExample>);

fn split_disjoint_calibration(
    effective_examples: &[FeatureExample],
    version: &str,
) -> CalibrationSplit {
    let len = effective_examples.len();
    let split = ((len * 4) / 5).clamp(1, len.saturating_sub(1));
    let mut shuffled = effective_examples.to_vec();
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    version.hash(&mut hasher);
    let seed = hasher.finish();
    for i in (1..len).rev() {
        let j = (seed as usize).wrapping_add(i) % (i + 1);
        shuffled.swap(i, j);
    }
    (shuffled[..split].to_vec(), shuffled[split..].to_vec())
}

fn safe_candidate_bundle_dir(model_cache: &Path, version: &str) -> Result<std::path::PathBuf> {
    let trimmed = version.trim();
    if trimmed.is_empty()
        || trimmed == ".."
        || trimmed == "."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || Path::new(trimmed).is_absolute()
    {
        return Err(anyhow!(
            "candidate bundle path refused: version '{trimmed}' is not a safe single path component"
        ));
    }
    Ok(model_cache.join("candidates").join(trimmed))
}

fn copy_bundle_to_root_cache(cand_bundle: &Path, root_cache: &Path) -> Result<()> {
    const BUNDLE_FILES: [&str; 4] = [
        "model.onnx",
        "manifest.json",
        "calibration.json",
        "tokenizer.json",
    ];
    static STAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    if !cand_bundle.is_dir() {
        return Err(anyhow!(
            "candidate bundle directory {} does not exist",
            cand_bundle.display()
        ));
    }

    for name in BUNDLE_FILES {
        let src = cand_bundle.join(name);
        if !src.is_file() {
            return Err(anyhow!(
                "candidate bundle {} missing required artifact {}",
                cand_bundle.display(),
                name
            ));
        }
    }

    std::fs::create_dir_all(root_cache)?;
    for name in BUNDLE_FILES {
        let dst = root_cache.join(name);
        if dst.is_dir() {
            return Err(anyhow!(
                "failed to copy {name} to root cache: destination is a directory"
            ));
        }
    }

    let pid = std::process::id();
    let seq = STAGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut staged: Vec<(String, std::path::PathBuf)> = Vec::new();
    for name in BUNDLE_FILES {
        let src = cand_bundle.join(name);
        let stage = root_cache.join(format!(".{name}.stage.{pid}.{seq}"));
        match std::fs::copy(&src, &stage) {
            Ok(_) => staged.push((name.to_string(), stage)),
            Err(e) => {
                for (_, p) in &staged {
                    let _ = std::fs::remove_file(p);
                }
                let _ = std::fs::remove_file(&stage);
                return Err(anyhow!("failed to copy {name} to root cache: {e}"));
            }
        }
    }

    let mut backups: Vec<(String, std::path::PathBuf, std::path::PathBuf)> = Vec::new(); // (name, dst, bak)
    let mut installed: Vec<std::path::PathBuf> = Vec::new();
    for (name, stage) in &staged {
        let dst = root_cache.join(name);
        let bak = root_cache.join(format!(".{name}.bak.{pid}.{seq}"));
        if dst.exists() {
            if let Err(e) = std::fs::rename(&dst, &bak) {
                for p in &installed {
                    let _ = std::fs::remove_file(p);
                }
                for (_, d, b) in backups.iter().rev() {
                    let _ = std::fs::rename(b, d);
                }
                for (_, s) in &staged {
                    let _ = std::fs::remove_file(s);
                }
                return Err(anyhow!("failed to copy {name} to root cache: {e}"));
            }
            backups.push((name.clone(), dst.clone(), bak));
        }
        if let Err(e) = std::fs::rename(stage, &dst) {
            let _ = std::fs::remove_file(stage);
            for p in &installed {
                let _ = std::fs::remove_file(p);
            }
            if dst.exists() {
                let _ = std::fs::remove_file(&dst);
            }
            for (_, d, b) in backups.iter().rev() {
                let _ = std::fs::rename(b, d);
            }
            for (_, s) in &staged {
                let _ = std::fs::remove_file(s);
            }
            return Err(anyhow!("failed to copy {name} to root cache: {e}"));
        }
        installed.push(dst);
    }

    for (_, _, bak) in &backups {
        let _ = std::fs::remove_file(bak);
    }
    for (_, stage) in &staged {
        let _ = std::fs::remove_file(stage);
    }

    Ok(())
}

impl Trainer {
    pub fn new(runtime: Arc<LocalTrainingRuntime>) -> Self {
        Self { runtime }
    }

    /// Run a training job for candidate version.
    /// Delegates to the provisioned `laya-train` executable when available;
    /// never fabricates a success marker.
    pub async fn train_candidate(&self, version: &ModelVersion) -> Result<()> {
        // A blank identity would join to the candidates directory itself and
        // overwrite shared artifacts, so refuse before creating any path.
        // Reject traversal/absolute components so `candidate_dir` cannot
        // escape `model_cache/candidates` (path-traversal guard).
        let trimmed = version.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("Training refused: blank candidate version"));
        }
        if trimmed == ".."
            || trimmed == "."
            || trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.contains('\0')
            || Path::new(trimmed).is_absolute()
        {
            return Err(anyhow!(
                "Training refused: candidate version '{trimmed}' is not a safe single path component"
            ));
        }
        if self.runtime.python.exists() && self.runtime.laya_train.exists() {
            // Delegate to external laya-train runtime.
            let mut cmd = tokio::process::Command::new(&self.runtime.laya_train);
            cmd.arg("--version")
                .arg(version)
                .arg("--model_cache")
                .arg(&self.runtime.model_cache)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let out = cmd
                .output()
                .await
                .map_err(|e| anyhow!("Failed to spawn laya-train: {}", e))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Err(anyhow!(
                    "laya-train failed (version={}): {}",
                    version,
                    stderr
                ));
            }
            return Ok(());
        }
        // Pure-Rust builtin fallback when the external binary is not installed
        // or is not present on disk.
        if !self.runtime.laya_train.is_absolute() || !self.runtime.laya_train.exists() {
            let cand_dir = self.runtime.model_cache.join("candidates").join(version);
            std::fs::create_dir_all(&cand_dir)?;

            // Prefer real labeled pairs from train.jsonl; fall back to sibling
            // dataset files written by build_dedup_dataset
            // (<learning-root>/dataset/<version>/{calibration,train}.jsonl), and only
            // then to deterministic proxy examples when no valid pairs exist.
            let dataset_dir = self
                .runtime
                .model_cache
                .parent()
                .and_then(|p| p.parent())
                .map(|root| root.join("dataset").join(version));
            let train_jsonl = self.runtime.model_cache.join("train.jsonl");
            let mut training_examples = read_training_examples(&train_jsonl);
            if training_examples.is_empty()
                && let Some(dir) = &dataset_dir
            {
                training_examples = read_training_examples(&dir.join("train.jsonl"));
            }
            let from_dataset = !training_examples.is_empty();
            // Real 6-feature rows are the only evidence that can certify the
            // full pair schema. Legacy scalar rows observe one feature; the
            // mapping keeps that honest, and a scalar-only dataset stays
            // proxy-tier (shadow-only).
            let held_out_eval_raw: Option<Vec<PairTrainingExample>> =
                dataset_dir.as_ref().and_then(|dir| {
                    for fallback_file in ["gold_eval.jsonl", "eval.jsonl"] {
                        let path = dir.join(fallback_file);
                        if path.exists() {
                            let examples = read_training_examples(&path);
                            if !examples.is_empty() {
                                return Some(examples);
                            }
                        }
                    }
                    None
                });
            // A legacy scalar row observes one feature; addressing it as a
            // six-feature vector asserts five zeros the data never showed. A
            // scalar-only dataset stays on that homogeneous scalar path, but a
            // dataset that also carries real rows must not be fitted as if the
            // missing features were observed zeros: fit the real rows alone and
            // record the excluded count.
            let real_training_rows = training_examples
                .iter()
                .filter(|ex| ex.has_real_features())
                .count();
            let training_uses_real_features = from_dataset && real_training_rows > 0;
            let mixed_training_schema = from_dataset
                && real_training_rows > 0
                && real_training_rows < training_examples.len();
            let legacy_rows_excluded = if mixed_training_schema {
                training_examples.len() - real_training_rows
            } else {
                0
            };
            // Held-out eval rows must match the schema the model was fitted on.
            // A legacy scalar row evaluated against a six-feature model would
            // be scored as five fabricated zeros, so drop it (and count it)
            // instead of letting it into the report. If nothing matching remains,
            // treat the partition as absent.
            let mut legacy_eval_rows_excluded = 0usize;
            let held_out_eval_filtered: Option<Vec<PairTrainingExample>> = held_out_eval_raw
                .as_ref()
                .map(|rows| {
                    if training_uses_real_features {
                        let total = rows.len();
                        let kept: Vec<PairTrainingExample> = rows
                            .iter()
                            .filter(|ex| ex.has_real_features())
                            .cloned()
                            .collect();
                        legacy_eval_rows_excluded = total - kept.len();
                        kept
                    } else {
                        rows.clone()
                    }
                })
                .filter(|rows| !rows.is_empty());
            // A dataset calibration needs a held-out eval partition whose rows
            // are all valid real features: without one there is no evidence
            // the fitted model generalizes, so the tier must stay proxy.
            let real_calibration_evidence = from_dataset
                && !training_examples.is_empty()
                && training_examples.iter().all(|ex| ex.has_real_features())
                && held_out_eval_raw.as_ref().is_some_and(|rows| {
                    !rows.is_empty() && rows.iter().all(|ex| ex.has_real_features())
                });
            let effective_examples: Vec<([f32; 6], bool)> = if from_dataset {
                training_examples
                    .iter()
                    .filter(|ex| !training_uses_real_features || ex.has_real_features())
                    .map(|ex| (example_to_features(ex), ex.label))
                    .collect()
            } else {
                // Deterministic proxy rows used only when no dataset file
                // exists; the manifest then records ProxyInternal so nobody
                // mistakes them for gold-calibrated data.
                vec![
                    ([0.95, 0.95, 0.90, 0.95, 0.95, 1.0], true),
                    ([0.85, 0.80, 0.75, 0.85, 0.90, 0.5], true),
                    ([0.10, 0.05, 0.05, 0.10, 0.40, 0.0], false),
                    ([0.30, 0.20, 0.15, 0.20, 0.60, 0.0], false),
                ]
            };

            // Calibration split: prefer an explicit calibration partition,
            // otherwise use a deterministic disjoint holdout for real datasets
            // with at least 4 examples. Proxy data or tiny datasets fall back to
            // using all examples for both.
            let explicit_calibration: Option<Vec<([f32; 6], bool)>> =
                if from_dataset && training_uses_real_features {
                    dataset_dir.as_ref().and_then(|dir| {
                        for filename in ["gold_calibration.jsonl", "calibration.jsonl"] {
                            let path = dir.join(filename);
                            if !path.exists() {
                                continue;
                            }
                            let rows: Vec<([f32; 6], bool)> = read_training_examples(&path)
                                .into_iter()
                                .filter(|ex| ex.has_real_features())
                                .map(|ex| (example_to_features(&ex), ex.label))
                                .collect();
                            if !rows.is_empty() {
                                return Some(rows);
                            }
                        }
                        None
                    })
                } else {
                    None
                };
            let (train_examples, cal_examples) = match explicit_calibration {
                Some(explicit) => {
                    let disjoint = filter_overlapping_calibration(&effective_examples, explicit);
                    if !disjoint.is_empty() {
                        (effective_examples.clone(), disjoint)
                    } else if from_dataset
                        && training_uses_real_features
                        && effective_examples.len() >= 4
                    {
                        split_disjoint_calibration(&effective_examples, version)
                    } else {
                        (effective_examples.clone(), effective_examples.clone())
                    }
                }
                None if from_dataset
                    && training_uses_real_features
                    && effective_examples.len() >= 4 =>
                {
                    split_disjoint_calibration(&effective_examples, version)
                }
                None => (effective_examples.clone(), effective_examples.clone()),
            };

            // Real deterministic logistic fit over the training split only.
            let model = fit_logistic_regression(&train_examples, 200, 0.1, 1e-3);
            // Temperature fitting on the DISJOINT calibration split.
            let cal_pairs: Vec<(f32, bool)> = cal_examples
                .iter()
                .map(|(f, label)| {
                    let z = model.bias
                        + f.iter()
                            .zip(model.weights.iter())
                            .map(|(x, w)| x * w)
                            .sum::<f32>();
                    (temperature_fit_probability(z), *label)
                })
                .collect();
            let fitted_temp =
                crate::learning::calibration::TemperatureFitter::new().fit(&cal_pairs)?;
            // A temperature fit is part of the certificate: without a finite
            // positive fitted temperature no dataset tier is granted.
            let temperature_fitted = fitted_temp.is_finite() && fitted_temp > 0.0;
            let dataset_calibrated = real_calibration_evidence && temperature_fitted;
            let model_bytes = build_calibrated_linear_onnx(&model.weights, model.bias);
            std::fs::write(cand_dir.join("model.onnx"), &model_bytes)?;
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(&model_bytes);
            let model_sha256 = hex::encode(hasher.finalize());

            let calibration = serde_json::json!({
                "feature_schema": LAYA_PAIR_FEATURE_SCHEMA_V1,
                "feature_names": LAYA_PAIR_FEATURE_NAMES,
                "weights": model.weights.to_vec(),
                "bias": model.bias,
                "temperature": fitted_temp,
                "pair_count": effective_examples.len(),
                "source": if !from_dataset {
                    "builtin_proxy_fixture"
                } else if !training_uses_real_features {
                    "builtin_scalar_similarity_proxy"
                } else if legacy_rows_excluded > 0 {
                    "builtin_logistic_regression_v1_real_rows_only"
                } else {
                    "builtin_logistic_regression_v1"
                },
                "legacy_rows_excluded": legacy_rows_excluded,
                "legacy_eval_rows_excluded": legacy_eval_rows_excluded,
            });
            let calibration_json = serde_json::to_string_pretty(&calibration)?;
            std::fs::write(cand_dir.join("calibration.json"), &calibration_json)?;
            let mut cal_hasher = Sha256::new();
            cal_hasher.update(calibration_json.as_bytes());
            let calibration_sha256 = hex::encode(cal_hasher.finalize());

            // Explicit tokenizer contract: loader fails closed on absent/corrupt
            // tokenizer.json so feature extraction cannot silently downgrade.
            let tokenizer_json =
                serde_json::to_string_pretty(&crate::laya::minimal_whitespace_tokenizer_json())?;
            std::fs::write(cand_dir.join("tokenizer.json"), &tokenizer_json)?;

            let manifest = serde_json::json!({
                "embedder_id": "laya",
                "model_version": version,
                "calibration_tier": if dataset_calibrated { "DatasetCalibrated" } else { "ProxyInternal" },
                "legacy_rows_excluded": legacy_rows_excluded,
                "legacy_eval_rows_excluded": legacy_eval_rows_excluded,
                "temperature": fitted_temp,
                "pair_count": effective_examples.len(),
                "model_sha256": model_sha256,
                "calibration_sha256": calibration_sha256,
                "is_stub": false,
                "trainer": "builtin_logistic_regression_v1",
                "feature_schema": LAYA_PAIR_FEATURE_SCHEMA_V1,
            });
            std::fs::write(cand_dir.join("manifest.json"), manifest.to_string())?;

            // Held-out evaluation: when the dataset build produced eval.jsonl
            // with usable pairs, evaluate on those rather than re-score the
            // training pairs (H6: no train-on-eval leakage in the report).
            // Every held-out row is projected through the fitted model first so
            // the report measures the deployed scoring path.
            let held_out_eval_examples: Option<Vec<([f32; 6], bool)>> =
                held_out_eval_filtered.as_ref().map(|rows| {
                    rows.iter()
                        .map(|ex| (example_to_features(ex), ex.label))
                        .collect()
                });
            let (eval_examples, suite_name) = match (held_out_eval_examples, from_dataset) {
                (Some(eval), _) => (eval, "dataset_eval".to_string()),
                (None, true) => (effective_examples.clone(), "dataset".to_string()),
                (None, false) => (effective_examples.clone(), "proxy_internal".to_string()),
            };
            let eval_pairs: Vec<(f32, bool)> = eval_examples
                .iter()
                .map(|(f, label)| {
                    let z = model.bias
                        + f.iter()
                            .zip(model.weights.iter())
                            .map(|(x, w)| x * w)
                            .sum::<f32>();
                    (1.0 / (1.0 + (-z).exp()), *label)
                })
                .collect();

            // Real evaluation with temperature-scaled metrics; written
            // alongside manifest.json so `learn train` (src/main.rs) reads a
            // measurable eval_report.json and promotes fail-closed.
            let eval_report = crate::learning::evaluator::evaluate_pairs(&eval_pairs, fitted_temp);
            let evaluation = EvaluationReport {
                candidate: version.clone(),
                suites: vec![SuiteReport {
                    name: suite_name,
                    metrics: serde_json::json!({
                        "score": eval_report.accuracy,
                        "accuracy": eval_report.accuracy,
                        "precision": eval_report.precision,
                        "recall": eval_report.recall,
                        "f1": eval_report.f1,
                        "brier_score": eval_report.brier_score,
                        "nll": eval_report.nll,
                        "temperature": eval_report.temperature,
                        "pair_count": eval_report.pair_count,
                    }),
                }],
            };
            std::fs::write(
                cand_dir.join("eval_report.json"),
                serde_json::to_string_pretty(&evaluation)?,
            )?;
            return Ok(());
        }
        Err(anyhow!(
            "Laya training runtime unavailable (python: {}, laya-train: {})",
            self.runtime.python.display(),
            self.runtime.laya_train.display()
        ))
    }

    /// Transition job state through the validated machine.
    /// Rejects invalid transitions (no fake progress).
    pub fn transition(
        &self,
        from: &TrainingJobState,
        to: TrainingJobState,
    ) -> Result<TrainingJobState> {
        if !from.can_transit_to(&to) {
            return Err(anyhow!("Invalid state transition: {:?} -> {:?}", from, to));
        }
        Ok(to)
    }

    /// Evaluate a candidate model using real evaluation reports.
    /// Does not fabricate metrics; requires actual suite reports.
    pub fn evaluate_candidate(&self, report: &EvaluationReport) -> Result<f64> {
        if !report.has_real_candidate() {
            return Err(anyhow!(
                "Candidate report has no real candidate identity; evaluation refused (fail-closed)"
            ));
        }
        tracing::debug!(candidate = %report.candidate, "evaluating candidate report");
        report.gold_metrics().ok_or_else(|| {
            anyhow!(
                "Candidate {} has no measurable metrics; evaluation refused (fail-closed)",
                report.candidate
            )
        })
    }

    /// Minimum evaluation score required to promote a candidate.
    pub const PROMOTION_MIN_SCORE: f64 = 0.5;

    /// Promote a gold-shadow candidate to active (with previous-good preservation).
    /// Only promotes when the evaluation score reaches the quality threshold.
    pub fn promote(
        &self,
        manifest: &mut ActiveManifest,
        version: &ModelVersion,
        score: f64,
    ) -> Result<()> {
        if score < Self::PROMOTION_MIN_SCORE {
            return Err(anyhow!(
                "Promotion refused: score {} below quality threshold {}",
                score,
                Self::PROMOTION_MIN_SCORE
            ));
        }
        // Persist the same normalized identity the serving provider reports;
        // an untrimmed active_version never matches and keeps the model shadow.
        let version = version.trim();
        if version.is_empty() {
            return Err(anyhow!("Promotion refused: empty candidate version"));
        }
        let cand_bundle = safe_candidate_bundle_dir(&self.runtime.model_cache, version)?;
        let root_cache = &self.runtime.model_cache;
        copy_bundle_to_root_cache(&cand_bundle, root_cache)?;
        tracing::debug!(candidate = %version, score = score, "promoting candidate report");
        manifest.previous_good_version = manifest.active_version.clone();
        manifest.active_version = Some(version.to_string());
        manifest.candidate_version = None;
        manifest.shadow_version = Some(version.to_string());
        Ok(())
    }

    /// Rollback to previous good version on failure (preserves history).
    pub fn rollback(&self, manifest: &mut ActiveManifest) -> Result<()> {
        if let Some(prev) = manifest.previous_good_version.as_ref() {
            let prev = prev.trim();
            if prev.is_empty() {
                return Err(anyhow!("Rollback refused: previous_good_version is empty"));
            }
            let cand_bundle = safe_candidate_bundle_dir(&self.runtime.model_cache, prev)?;
            let root_cache = &self.runtime.model_cache;
            copy_bundle_to_root_cache(&cand_bundle, root_cache)?;
        }
        manifest.active_version = manifest.previous_good_version.clone();
        manifest.candidate_version = None;
        manifest.shadow_version = None;
        Ok(())
    }
}

/// Parses a boolean duplicate label from a decision/outcome string.
/// `"duplicate" | "block" | "confirmed"` (substring match, so
/// `"blocked_exact"` counts) => `true`; `"distinct" | "allow" |
/// "rejected"` => `false`; anything else => `None` (row skipped).
fn duplicate_label_from_wording(word: &str) -> Option<bool> {
    let w = word.to_ascii_lowercase();
    if ["duplicate", "block", "confirmed"]
        .iter()
        .any(|k| w.contains(k))
    {
        Some(true)
    } else if ["distinct", "allow", "reject"]
        .iter()
        .any(|k| w.contains(k))
    {
        Some(false)
    } else {
        None
    }
}

/// Derives a similarity score in [0, 1] for a `DecisionObservation` JSONL
/// row (one written by `build_dedup_dataset`): the best candidate
/// `provider_confidence`, else the complement of the best `raw_distance`.
fn similarity_from_observation_row(value: &serde_json::Value) -> Option<f64> {
    let candidates = value.get("candidates")?.as_array()?;
    let best_conf = candidates
        .iter()
        .filter_map(|c| c.get("provider_confidence").and_then(|x| x.as_f64()))
        .fold(None::<f64>, |acc, v| Some(acc.map_or(v, |a| a.max(v))));
    let best_dist = candidates
        .iter()
        .filter_map(|c| c.get("raw_distance").and_then(|x| x.as_f64()))
        .fold(None::<f64>, |acc, v| Some(acc.map_or(v, |a| a.min(v))));
    best_conf.or_else(|| best_dist.map(|d| (1.0 - d).clamp(0.0, 1.0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::laya::builtin_onnx_model_bytes;
    use std::path::PathBuf;

    fn seed_candidate_bundle(model_cache: &std::path::Path, version: &str) {
        let cand_bundle = model_cache.join("candidates").join(version);
        std::fs::create_dir_all(&cand_bundle).unwrap();
        std::fs::write(cand_bundle.join("model.onnx"), b"onnx").unwrap();
        std::fs::write(cand_bundle.join("manifest.json"), b"{}").unwrap();
        std::fs::write(cand_bundle.join("calibration.json"), b"{}").unwrap();
        std::fs::write(cand_bundle.join("tokenizer.json"), b"{}").unwrap();
    }

    #[test]
    fn temperature_fit_probability_clamps_saturated_logits() {
        // A saturated logit would hand the fitter an exact 0/1 target; pin the
        // actual clamp bounds, not mere saturation.
        assert_eq!(temperature_fit_probability(1000.0), 1.0 - 1e-6);
        assert_eq!(temperature_fit_probability(-1000.0), 1e-6);
        assert_eq!(temperature_fit_probability(0.0), 0.5);
    }

    #[test]
    fn state_machine_transitions_are_valid() {
        let ts = TrainingJobState::WaitingForData;
        assert!(ts.can_transit_to(&TrainingJobState::Training));
        assert!(!TrainingJobState::Promoted.can_transit_to(&TrainingJobState::Training));
        // terminal
    }

    #[test]
    fn evaluation_report_computes_real_gold() {
        let report = EvaluationReport {
            candidate: "v1".to_string(),
            suites: vec![
                SuiteReport {
                    name: "proxy".to_string(),
                    metrics: serde_json::json!({"score": 0.82}),
                },
                SuiteReport {
                    name: "gold".to_string(),
                    metrics: serde_json::json!({"score": 0.91}),
                },
            ],
        };
        assert!(report.gold_metrics().is_some());
        assert!((report.gold_metrics().unwrap() - 0.865).abs() < 0.001);
    }

    #[test]
    fn default_evaluation_report_names_its_placeholder() {
        let report = EvaluationReport::default();
        assert_eq!(report.candidate, NO_CANDIDATE);
        assert!(report.suites.is_empty());
    }

    #[test]
    fn evaluation_refuses_default_report_even_with_metrics() {
        let mut report = EvaluationReport::default();
        report.suites.push(SuiteReport {
            name: "proxy".to_string(),
            metrics: serde_json::json!({"score": 0.9}),
        });
        assert!(report.gold_metrics().is_some());
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("python"),
            laya_train: PathBuf::from("laya-train"),
            model_cache: PathBuf::from(".cache/laya"),
        }));
        assert!(
            t.evaluate_candidate(&report).is_err(),
            "a default report's placeholder identity must never be attributed as a real candidate"
        );
        report.candidate = "v-real".to_string();
        assert!(t.evaluate_candidate(&report).is_ok());
    }

    #[test]
    fn normalize_version_trims_directly() {
        // Assert the CLI-boundary normalizer itself: checking only the value
        // that promote persists would let a broken normalizer pass.
        assert_eq!(normalize_version("  v-trimmed  "), "v-trimmed");
        assert!(normalize_version("   ").is_empty());
    }

    #[test]
    fn promote_normalizes_whitespace_version() {
        let normalized = normalize_version("  v-trimmed  ");
        assert_eq!(normalized, "v-trimmed");
        let tmp = tempfile::tempdir().unwrap();
        seed_candidate_bundle(tmp.path(), "v-trimmed");
        let mut manifest = ActiveManifest::default();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("python"),
            laya_train: PathBuf::from("laya-train"),
            model_cache: tmp.path().to_path_buf(),
        }));
        t.promote(&mut manifest, &normalized, 0.9).unwrap();
        // The provider trims the manifest identity, so active_version must be
        // the trimmed value for the exact-match gate to fire.
        assert_eq!(manifest.active_version.as_deref(), Some("v-trimmed"));
        assert!(t.promote(&mut manifest, &"   ".to_string(), 0.9).is_err());
    }

    #[test]
    fn promotion_requires_report_and_bundle_identity_match() {
        let report = EvaluationReport {
            candidate: "v-real".to_string(),
            suites: vec![SuiteReport {
                name: "gold".to_string(),
                metrics: serde_json::json!({"score": 0.9}),
            }],
        };
        assert!(assert_candidate_identity(&"v-real".to_string(), &report, "v-real").is_ok());
        // A different candidate's score cannot qualify this bundle.
        assert!(assert_candidate_identity(&"v-real".to_string(), &report, "v-other").is_err());
        let mut other = report.clone();
        other.candidate = "v-other".to_string();
        assert!(assert_candidate_identity(&"v-real".to_string(), &other, "v-real").is_err());
        assert!(assert_candidate_identity(&"   ".to_string(), &report, "v-real").is_err());
    }

    #[test]
    fn normalize_manifest_versions_trims_legacy_active() {
        let mut manifest = ActiveManifest {
            active_version: Some("  v-legacy  ".to_string()),
            previous_good_version: Some(" v-old ".to_string()),
            candidate_version: Some(" ".to_string()),
            shadow_version: None,
            provider_mode: "none".to_string(),
        };
        normalize_manifest_versions(&mut manifest);
        assert_eq!(manifest.active_version.as_deref(), Some("v-legacy"));
        assert_eq!(manifest.previous_good_version.as_deref(), Some("v-old"));
        assert_eq!(manifest.candidate_version, None);
    }

    #[test]
    fn active_manifest_lock_is_shared_per_root() {
        let first = active_manifest_lock(PathBuf::from("/tmp/ns-manifest-lock").as_path());
        let second = active_manifest_lock(PathBuf::from("/tmp/ns-manifest-lock/").as_path());
        let other = active_manifest_lock(PathBuf::from("/tmp/ns-other-lock").as_path());
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &other));
    }

    #[tokio::test]
    async fn train_candidate_rejects_blank_version_before_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("/nonexistent/python"),
            laya_train: PathBuf::from("/nonexistent/laya-train"),
            model_cache: tmp.path().to_path_buf(),
        }));
        assert!(t.train_candidate(&"   ".to_string()).await.is_err());
        assert!(
            std::fs::read_dir(tmp.path().join("candidates")).is_err(),
            "blank version must not create a candidate directory"
        );
    }

    #[test]
    fn evaluation_refuses_empty_metrics() {
        let report = EvaluationReport {
            candidate: "v0".to_string(),
            suites: vec![],
        };
        assert!(report.gold_metrics().is_none());
    }

    #[test]
    fn train_candidate_missing_absolute_bin_falls_back_to_builtin() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("/nonexistent/python"),
            laya_train: PathBuf::from("/nonexistent/laya-train"),
            model_cache: tmp_dir.path().to_path_buf(),
        }));
        let rt = tokio::runtime::Runtime::new().unwrap();
        let res = rt.block_on(t.train_candidate(&"v0.0.0".to_string()));
        assert!(
            res.is_ok(),
            "missing absolute laya-train should use builtin path: {:?}",
            res
        );
        let manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(tmp_dir.path().join("candidates/v0.0.0/manifest.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["calibration_tier"], "ProxyInternal");
    }

    #[test]
    fn disjoint_calibration_split_keeps_train_and_calibration_rows_disjoint() {
        let rows: Vec<([f32; 6], bool)> =
            (0..8).map(|i| ([i as f32 / 10.0; 6], i % 2 == 0)).collect();
        let (train, cal) = split_disjoint_calibration(&rows, "v1.0.0");
        assert_eq!(train.len(), 6);
        assert_eq!(cal.len(), 2);
        let train_keys: std::collections::HashSet<_> =
            train.iter().map(calibration_row_key).collect();
        let cal_keys: std::collections::HashSet<_> = cal.iter().map(calibration_row_key).collect();
        assert!(
            train_keys.is_disjoint(&cal_keys),
            "calibration rows must not overlap training rows"
        );
        let (train_again, cal_again) = split_disjoint_calibration(&rows, "v1.0.0");
        assert_eq!(train, train_again);
        assert_eq!(cal, cal_again);
    }

    #[tokio::test]
    async fn zero_data_proxy_candidate_stays_proxy_internal() {
        let tmp = tempfile::tempdir().unwrap();
        let model_cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&model_cache).unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("/nonexistent/python"),
            laya_train: PathBuf::from("/nonexistent/laya-train"),
            model_cache: model_cache.clone(),
        }));
        t.train_candidate(&"v10.0.0".to_string()).await.unwrap();
        let manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(model_cache.join("candidates/v10.0.0/manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["calibration_tier"], "ProxyInternal");
    }

    #[test]
    fn train_candidate_fails_when_binary_exists_but_python_missing() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let laya_train = tmp_dir.path().join("laya-train");
        std::fs::write(&laya_train, b"#!/bin/sh\n").unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("/nonexistent/python"),
            laya_train: laya_train.clone(),
            model_cache: tmp_dir.path().to_path_buf(),
        }));
        let rt = tokio::runtime::Runtime::new().unwrap();
        let res = rt.block_on(t.train_candidate(&"v0.0.0".to_string()));
        assert!(res.is_err());
    }

    #[test]
    fn train_candidate_uses_real_train_jsonl_pairs() {
        let tmp_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp_dir.path().join("train.jsonl"),
            "{\"logit\": 0.9, \"label\": true}\n{\"score\": 0.1, \"is_duplicate\": false}\nnot-json\n",
        ).unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("python"),
            laya_train: PathBuf::from("laya-train"), // relative => builtin path
            model_cache: tmp_dir.path().to_path_buf(),
        }));
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(t.train_candidate(&"v2.0.0".to_string()))
            .expect("builtin path with real train.jsonl pairs should succeed");
        let manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(tmp_dir.path().join("candidates/v2.0.0/manifest.json"))
                .unwrap(),
        )
        .unwrap();
        // Score-only rows observe just vector similarity, so the bundle is a
        // scalar proxy: it must never claim full-schema calibration.
        assert_eq!(manifest["calibration_tier"], "ProxyInternal");
        assert_eq!(manifest["pair_count"], 2);
        // Real fit: both pairs are well-separated from 0.5, so the optimizer
        // sharpens to the lower bound of the search range.
        assert!((manifest["temperature"].as_f64().unwrap() - 0.1).abs() < 1e-6);
    }

    /// A legacy scalar score observes only vector similarity. Projecting it
    /// onto all six features invented correlations the data never showed and
    /// promoted the result to DatasetCalibrated; the honest projection keeps
    /// the scalar on feature 0, zeros the unobserved features, and stays
    /// proxy-tier (shadow-only).
    #[tokio::test]
    async fn score_only_rows_train_a_scalar_model_and_stay_proxy_tier() {
        let tmp_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp_dir.path().join("train.jsonl"),
            "{\"score\": 0.9, \"label\": true}\n{\"score\": 0.1, \"label\": false}\n",
        )
        .unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("python"),
            laya_train: PathBuf::from("laya-train"), // relative => builtin path
            model_cache: tmp_dir.path().to_path_buf(),
        }));
        t.train_candidate(&"v4.0.0".to_string())
            .await
            .expect("score-only rows still train a scalar model");
        let cand = tmp_dir.path().join("candidates/v4.0.0");
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(cand.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(
            manifest["calibration_tier"], "ProxyInternal",
            "a scalar score cannot certify the full pair schema"
        );
        let calibration: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(cand.join("calibration.json")).unwrap())
                .unwrap();
        let weights: Vec<f64> = calibration["weights"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w.as_f64().unwrap())
            .collect();
        assert_eq!(weights.len(), 6);
        assert_eq!(
            calibration["source"], "builtin_scalar_similarity_proxy",
            "score-only rows must be labelled as the scalar proxy"
        );
        assert!(
            weights[0].abs() > 0.0,
            "the observed similarity feature carries the fit: {weights:?}"
        );
        for (i, w) in weights.iter().enumerate().skip(1) {
            assert_eq!(
                *w, 0.0,
                "unobserved feature {i} must carry no invented weight: {weights:?}"
            );
        }
    }

    /// Real training rows are not enough: a held-out eval row that only has a
    /// scalar score means the report cannot measure the full schema, so the
    /// bundle must stay proxy-tier too.
    #[tokio::test]
    async fn score_only_eval_rows_demote_real_feature_training_to_proxy() {
        let tmp = tempfile::tempdir().unwrap();
        let model_cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&model_cache).unwrap();
        let dataset = tmp.path().join("dataset").join("v5.0.0");
        std::fs::create_dir_all(&dataset).unwrap();
        std::fs::write(
            dataset.join("train.jsonl"),
            "{\"features\":[0.9,0.9,0.8,0.9,0.9,1.0],\"label\":true}\n{\"features\":[0.1,0.05,0.02,0.1,0.4,0.0],\"label\":false}\n",
        )
        .unwrap();
        std::fs::write(
            dataset.join("eval.jsonl"),
            "{\"score\":0.6,\"label\":true}\n",
        )
        .unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("/nonexistent/python"),
            laya_train: PathBuf::from("/nonexistent/laya-train"),
            model_cache: model_cache.clone(),
        }));
        t.train_candidate(&"v5.0.0".to_string()).await.unwrap();
        let manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(model_cache.join("candidates/v5.0.0/manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            manifest["calibration_tier"], "ProxyInternal",
            "a scalar-only eval row cannot certify the full pair schema"
        );
    }

    #[test]
    fn transition_validates_state_machine() {
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("python"),
            laya_train: PathBuf::from("laya-train"),
            model_cache: PathBuf::from(".cache/laya"),
        }));
        assert_eq!(
            t.transition(
                &TrainingJobState::WaitingForData,
                TrainingJobState::Training
            )
            .unwrap(),
            TrainingJobState::Training
        );
        assert_eq!(
            t.transition(&TrainingJobState::Training, TrainingJobState::ProxyShadow)
                .unwrap(),
            TrainingJobState::ProxyShadow
        );
        assert!(
            t.transition(&TrainingJobState::Promoted, TrainingJobState::Training)
                .is_err()
        ); // terminal
        assert!(
            t.transition(
                &TrainingJobState::WaitingForData,
                TrainingJobState::Promoted
            )
            .is_err()
        ); // invalid
    }

    #[test]
    fn promote_requires_real_quality_score() {
        let tmp = tempfile::tempdir().unwrap();
        seed_candidate_bundle(tmp.path(), "v1");
        let mut manifest = ActiveManifest::default();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("python"),
            laya_train: PathBuf::from("laya-train"),
            model_cache: tmp.path().to_path_buf(),
        }));
        assert!(t.promote(&mut manifest, &"v1".to_string(), 0.8).is_ok());
        assert_eq!(manifest.active_version.as_ref().unwrap(), "v1");
        // Below the 0.5 quality threshold: refused, including negative scores.
        assert!(t.promote(&mut manifest, &"v2".to_string(), -0.1).is_err());
        assert!(t.promote(&mut manifest, &"v3".to_string(), 0.4).is_err());
        assert_eq!(manifest.active_version.as_ref().unwrap(), "v1");
    }

    #[test]
    fn rollback_preserves_previous() {
        let tmp = tempfile::tempdir().unwrap();
        seed_candidate_bundle(tmp.path(), "prev");
        let mut manifest = ActiveManifest {
            active_version: Some("good".to_string()),
            previous_good_version: Some("prev".to_string()),
            ..ActiveManifest::default()
        };
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("python"),
            laya_train: PathBuf::from("laya-train"),
            model_cache: tmp.path().to_path_buf(),
        }));
        t.rollback(&mut manifest).unwrap();
        assert_eq!(manifest.active_version.as_ref().unwrap(), "prev");
    }

    #[test]
    fn promote_and_rollback_reject_missing_candidate_bundle_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("python"),
            laya_train: PathBuf::from("laya-train"),
            model_cache: tmp.path().to_path_buf(),
        }));

        let mut promote_manifest = ActiveManifest {
            active_version: Some("active".to_string()),
            previous_good_version: Some("prev".to_string()),
            candidate_version: Some("missing".to_string()),
            shadow_version: Some("shadow".to_string()),
            ..Default::default()
        };
        let promote_before = promote_manifest.clone();
        let promote_err = t
            .promote(&mut promote_manifest, &"missing".to_string(), 0.9)
            .unwrap_err()
            .to_string();
        assert!(
            promote_err.contains("candidate bundle directory"),
            "{promote_err}"
        );
        assert!(promote_err.contains("missing"), "{promote_err}");
        assert_eq!(
            promote_manifest.active_version,
            promote_before.active_version
        );
        assert_eq!(
            promote_manifest.previous_good_version,
            promote_before.previous_good_version
        );
        assert_eq!(
            promote_manifest.candidate_version,
            promote_before.candidate_version
        );
        assert_eq!(
            promote_manifest.shadow_version,
            promote_before.shadow_version
        );

        let mut rollback_manifest = ActiveManifest {
            active_version: Some("broken".to_string()),
            previous_good_version: Some("missing".to_string()),
            candidate_version: Some("cand".to_string()),
            shadow_version: Some("shadow".to_string()),
            ..Default::default()
        };
        let rollback_before = rollback_manifest.clone();
        let rollback_err = t.rollback(&mut rollback_manifest).unwrap_err().to_string();
        assert!(
            rollback_err.contains("candidate bundle directory"),
            "{rollback_err}"
        );
        assert!(rollback_err.contains("missing"), "{rollback_err}");
        assert_eq!(
            rollback_manifest.active_version,
            rollback_before.active_version
        );
        assert_eq!(
            rollback_manifest.previous_good_version,
            rollback_before.previous_good_version
        );
        assert_eq!(
            rollback_manifest.candidate_version,
            rollback_before.candidate_version
        );
        assert_eq!(
            rollback_manifest.shadow_version,
            rollback_before.shadow_version
        );
    }

    #[test]
    fn train_candidate_builtin_succeeds_and_writes_manifest() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("python"),
            laya_train: PathBuf::from("laya-train"), // relative => builtin path
            model_cache: tmp_dir.path().to_path_buf(),
        }));
        let rt = tokio::runtime::Runtime::new().unwrap();
        let res = rt.block_on(t.train_candidate(&"v1.0.0".to_string()));
        assert!(res.is_ok(), "builtin path should succeed: {:?}", res);
        let cand_dir = tmp_dir.path().join("candidates/v1.0.0");
        assert!(cand_dir.join("manifest.json").exists());
        assert!(
            cand_dir.join("eval_report.json").exists(),
            "builtin path must write eval_report.json for learn train end-to-end"
        );
        let manifest_text = std::fs::read_to_string(cand_dir.join("manifest.json")).unwrap();
        let manifest_json: serde_json::Value = serde_json::from_str(&manifest_text).unwrap();
        assert_eq!(manifest_json["embedder_id"], "laya");
        assert_eq!(manifest_json["calibration_tier"], "ProxyInternal");
        let calibration: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(cand_dir.join("calibration.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(calibration["source"], "builtin_proxy_fixture");
        // eval_report.json must be measurable and parseable by learn train.
        let eval: EvaluationReport = serde_json::from_str(
            &std::fs::read_to_string(cand_dir.join("eval_report.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(eval.candidate, "v1.0.0");
        assert_eq!(
            eval.gold_metrics(),
            Some(1.0),
            "fallback pairs are perfectly separable"
        );
    }

    #[tokio::test]
    async fn builtin_train_candidate_produces_valid_onnx_bundle() {
        use crate::judgment::JudgmentProvider;
        use crate::judgment::laya_onnx::LayaOnnxProvider;
        let tmp_dir = tempfile::tempdir().unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("python"),
            laya_train: PathBuf::from("laya-train"),
            model_cache: tmp_dir.path().to_path_buf(),
        }));
        t.train_candidate(&"v1.0.0".to_string()).await.unwrap();
        let cand_dir = tmp_dir.path().join("candidates/v1.0.0");
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(cand_dir.join("manifest.json")).unwrap())
                .unwrap();
        let cal_bytes = std::fs::read(cand_dir.join("calibration.json")).unwrap();
        use sha2::{Digest, Sha256};
        let mut cal_hasher = Sha256::new();
        cal_hasher.update(&cal_bytes);
        assert_eq!(
            manifest["calibration_sha256"].as_str().unwrap(),
            hex::encode(cal_hasher.finalize()),
            "manifest must hash the calibration.json it ships"
        );
        let anchor = crate::judgment::laya_onnx::fixture_anchor(&cand_dir);
        let provider =
            LayaOnnxProvider::load(&cand_dir, Arc::new(tokio::sync::Semaphore::new(1)), &anchor)
                .unwrap();
        assert_eq!(provider.state(), crate::judgment::RuntimeState::Ready);
        let mem = crate::traits::MemoryPayload {
            content: String::new(),
            user_id: String::new(),
            memory_type: String::new(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::Value::Null,
        };
        let cand = crate::traits::SearchResult {
            id: "c1".to_string(),
            score: 0.9,
            payload: mem.clone(),
            evidence: None,
        };
        let judgments = provider.judge_duplicates(&mem, &[cand]).await.unwrap();
        assert!(!judgments.is_empty());
        assert!(judgments.iter().any(|j| {
            j.reason
                .as_ref()
                .is_some_and(|r| r.contains("laya-onnx-model-logit"))
        }));
    }

    #[test]
    fn fit_logistic_regression_separates_obvious_pairs() {
        let examples = vec![
            ([0.95, 0.90, 0.85, 0.95, 0.90, 1.0], true),
            ([0.80, 0.75, 0.70, 0.80, 0.85, 0.5], true),
            ([0.05, 0.02, 0.01, 0.05, 0.30, 0.0], false),
            ([0.20, 0.10, 0.05, 0.15, 0.50, 0.0], false),
        ];
        let model = fit_logistic_regression(&examples, 200, 0.1, 1e-3);
        let logit = |f: &[f32; 6]| {
            model.bias
                + f.iter()
                    .zip(model.weights.iter())
                    .map(|(x, w)| x * w)
                    .sum::<f32>()
        };
        let pos = logit(&examples[0].0).min(logit(&examples[1].0));
        let neg = logit(&examples[2].0).max(logit(&examples[3].0));
        assert!(
            pos > neg,
            "positive logits ({pos}) must beat negative ({neg})"
        );
        // Determinism: same data, same weights.
        let again = fit_logistic_regression(&examples, 200, 0.1, 1e-3);
        assert_eq!(model.weights, again.weights);
        assert_eq!(model.bias, again.bias);
    }

    #[test]
    fn build_calibrated_linear_onnx_is_valid_and_deterministic() {
        let weights = [0.5f32, -0.25, 0.1, 0.2, -0.3, 0.75];
        let bias = -0.4f32;
        let bytes = build_calibrated_linear_onnx(&weights, bias);
        assert_eq!(
            bytes,
            build_calibrated_linear_onnx(&weights, bias),
            "same weights/bias must produce identical bytes"
        );
        assert!(
            bytes.len() > 256,
            "real graph must exceed the stub size cap"
        );
        assert_ne!(
            bytes,
            builtin_onnx_model_bytes(),
            "the legacy stub matrix must never be emitted"
        );
        let env = crate::embed::shared_ort_environment().expect("ORT environment");
        let mut session = ort::session::Session::builder(env)
            .expect("session builder")
            .commit_from_memory(&bytes)
            .expect("hand-assembled ONNX graph must load in ORT");
        let input = ndarray::Array2::from_shape_vec((1, 6), vec![0.0f32; 6]).unwrap();
        let value = ort::value::Value::from_array(input).unwrap();
        let outputs = session.run(ort::inputs! {"input" => value}).unwrap();
        let output = outputs.iter().next().unwrap().1;
        let (_, data) = output.try_extract_tensor::<f32>().unwrap();
        assert!(
            (data[0] - bias).abs() < 1e-5,
            "zero input must yield the bias, got {}",
            data[0]
        );
    }

    #[test]
    fn read_training_examples_accepts_legacy_score_and_feature_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("pairs.jsonl");
        std::fs::write(
            &path,
            "{\"score\":0.9,\"label\":true}\n{\"features\":[0.1,0.2,0.3,0.4,0.5,0.6],\"label\":false}\n{\"pair_features\":[0.7,0.1,0.0,0.2,0.3,0.4],\"label\":true}\n",
        )
        .unwrap();
        let examples = read_training_examples(&path);
        assert_eq!(examples.len(), 3);
        assert_eq!(examples[0].score, Some(0.9));
        assert!(examples[0].features.is_none());
        assert!(examples[0].label);
        assert_eq!(examples[1].features, Some([0.1, 0.2, 0.3, 0.4, 0.5, 0.6]));
        assert!(!examples[1].label);
        assert_eq!(
            examples[2].features,
            Some([0.7, 0.1, 0.0, 0.2, 0.3, 0.4]),
            "a recorded observation's pair_features are training features"
        );
        assert!(examples[2].label);
    }

    #[test]
    fn read_training_examples_rejects_invalid_feature_arrays_without_legacy_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("pairs.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"features\":[1,2,3],\"score\":0.9,\"label\":true}\n",
                "{\"features\":[\"oops\",0,0,0,0,0],\"score\":0.8,\"label\":false}\n",
                "{\"features\":[999.0,0,0,0,0,0],\"score\":0.7,\"label\":true}\n",
                "{\"score\":0.6,\"label\":true}\n"
            ),
        )
        .unwrap();
        let examples = read_training_examples(&path);
        assert_eq!(
            examples.len(),
            1,
            "invalid declared feature arrays must be rejected, not degraded to legacy score rows"
        );
        assert_eq!(examples[0].score, Some(0.6));
        assert!(examples[0].features.is_none());
    }

    #[tokio::test]
    async fn builtin_fallback_writes_real_calibrated_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let model_cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&model_cache).unwrap();
        let dataset = tmp.path().join("dataset").join("v3.0.0");
        std::fs::create_dir_all(&dataset).unwrap();
        std::fs::write(
            dataset.join("train.jsonl"),
            "{\"features\":[0.9,0.9,0.8,0.9,0.9,1.0],\"label\":true}\n{\"features\":[0.1,0.05,0.02,0.1,0.4,0.0],\"label\":false}\n",
        )
        .unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("/nonexistent/python"),
            laya_train: PathBuf::from("/nonexistent/laya-train"),
            model_cache: model_cache.clone(),
        }));
        t.train_candidate(&"v3.0.0".to_string()).await.unwrap();
        let cand = model_cache.join("candidates").join("v3.0.0");
        for artifact in [
            "model.onnx",
            "calibration.json",
            "tokenizer.json",
            "manifest.json",
            "eval_report.json",
        ] {
            assert!(cand.join(artifact).exists(), "{artifact} must be written");
        }
        let tokenizer: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(cand.join("tokenizer.json")).unwrap())
                .unwrap();
        assert_eq!(tokenizer["model"]["type"], "WordLevel");
        assert_eq!(tokenizer["pre_tokenizer"]["type"], "Whitespace");
        assert!(
            crate::laya::is_minimal_whitespace_tokenizer_json(&tokenizer),
            "trainer must emit the built-in minimal whitespace tokenizer contract \
             (recognized by the loader as the whitespace path, not a degenerate <unk> encoder)"
        );
        let model_bytes = std::fs::read(cand.join("model.onnx")).unwrap();
        assert!(model_bytes.len() > 256);
        assert_ne!(model_bytes, builtin_onnx_model_bytes());
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(cand.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["is_stub"], false);
        assert_eq!(manifest["feature_schema"], "laya_pair_v1");
        assert_eq!(manifest["trainer"], "builtin_logistic_regression_v1");
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(&model_bytes);
        assert_eq!(manifest["model_sha256"], hex::encode(hasher.finalize()));
        let calibration: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(cand.join("calibration.json")).unwrap())
                .unwrap();
        assert_eq!(
            calibration["source"], "builtin_logistic_regression_v1",
            "real feature rows must be labelled as the real-feature fit"
        );
        assert_eq!(calibration["weights"].as_array().unwrap().len(), 6);
        assert!(calibration["bias"].as_f64().is_some());
        let temperature = calibration["temperature"].as_f64().unwrap();
        assert!(temperature > 0.0);
        assert_eq!(manifest["legacy_eval_rows_excluded"], 0);
    }

    /// A held-out eval partition is the evidence that makes a dataset
    /// calibration; with none present the bundle must not claim
    /// `DatasetCalibrated` (the old `unwrap_or(true)` granted it blind).
    #[tokio::test]
    async fn real_rows_without_held_out_eval_stay_proxy_tier() {
        let tmp = tempfile::tempdir().unwrap();
        let model_cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&model_cache).unwrap();
        let dataset = tmp.path().join("dataset").join("v6.0.0");
        std::fs::create_dir_all(&dataset).unwrap();
        std::fs::write(
            dataset.join("train.jsonl"),
            "{\"features\":[0.9,0.9,0.8,0.9,0.9,1.0],\"label\":true}\n{\"features\":[0.1,0.05,0.02,0.1,0.4,0.0],\"label\":false}\n",
        )
        .unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("/nonexistent/python"),
            laya_train: PathBuf::from("/nonexistent/laya-train"),
            model_cache: model_cache.clone(),
        }));
        t.train_candidate(&"v6.0.0".to_string()).await.unwrap();
        let manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(model_cache.join("candidates/v6.0.0/manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            manifest["calibration_tier"], "ProxyInternal",
            "no held-out eval means no calibration evidence"
        );
    }

    /// The positive half of the same gate: real train rows plus a real
    /// held-out eval partition still certify the full pair schema.
    #[tokio::test]
    async fn real_rows_with_real_held_out_eval_are_dataset_calibrated() {
        let tmp = tempfile::tempdir().unwrap();
        let model_cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&model_cache).unwrap();
        let dataset = tmp.path().join("dataset").join("v7.0.0");
        std::fs::create_dir_all(&dataset).unwrap();
        std::fs::write(
            dataset.join("train.jsonl"),
            "{\"features\":[0.9,0.9,0.8,0.9,0.9,1.0],\"label\":true}\n{\"features\":[0.1,0.05,0.02,0.1,0.4,0.0],\"label\":false}\n",
        )
        .unwrap();
        std::fs::write(
            dataset.join("eval.jsonl"),
            "{\"features\":[0.8,0.8,0.7,0.8,0.8,1.0],\"label\":true}\n{\"features\":[0.2,0.1,0.1,0.2,0.5,0.0],\"label\":false}\n",
        )
        .unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("/nonexistent/python"),
            laya_train: PathBuf::from("/nonexistent/laya-train"),
            model_cache: model_cache.clone(),
        }));
        t.train_candidate(&"v7.0.0".to_string()).await.unwrap();
        let manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(model_cache.join("candidates/v7.0.0/manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["calibration_tier"], "DatasetCalibrated");
        let calibration: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(model_cache.join("candidates/v7.0.0/calibration.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            calibration["source"], "builtin_logistic_regression_v1",
            "a fully real dataset labels its source as the real-feature fit"
        );
    }

    /// A mixed dataset must not train legacy scalar rows as six-feature
    /// vectors with five fabricated zeros: only the real rows are fitted, and
    /// the excluded count is recorded.
    #[tokio::test]
    async fn mixed_feature_and_score_rows_fit_only_real_features() {
        let tmp = tempfile::tempdir().unwrap();
        let model_cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&model_cache).unwrap();
        let dataset = tmp.path().join("dataset").join("v8.0.0");
        std::fs::create_dir_all(&dataset).unwrap();
        std::fs::write(
            dataset.join("train.jsonl"),
            "{\"features\":[0.9,0.9,0.8,0.9,0.9,1.0],\"label\":true}\n{\"features\":[0.1,0.05,0.02,0.1,0.4,0.0],\"label\":false}\n{\"score\":0.5,\"label\":true}\n",
        )
        .unwrap();
        std::fs::write(
            dataset.join("eval.jsonl"),
            "{\"features\":[0.8,0.8,0.7,0.8,0.8,1.0],\"label\":true}\n{\"features\":[0.2,0.1,0.1,0.2,0.5,0.0],\"label\":false}\n",
        )
        .unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("/nonexistent/python"),
            laya_train: PathBuf::from("/nonexistent/laya-train"),
            model_cache: model_cache.clone(),
        }));
        t.train_candidate(&"v8.0.0".to_string()).await.unwrap();
        let manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(model_cache.join("candidates/v8.0.0/manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            manifest["pair_count"], 2,
            "legacy scalar rows must not be trained as fabricated six-feature zeros"
        );
        assert_eq!(manifest["legacy_rows_excluded"], 1);
        let calibration: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(model_cache.join("candidates/v8.0.0/calibration.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            calibration["source"],
            "builtin_logistic_regression_v1_real_rows_only"
        );
        assert_eq!(calibration["legacy_rows_excluded"], 1);
    }

    #[test]
    fn out_of_range_feature_vectors_are_not_real_schema_rows() {
        assert!(pair_features_are_valid(&[0.0, 0.5, 1.0, 0.2, 0.3, 0.4]));
        assert!(!pair_features_are_valid(&[999.0; 6]));
        assert!(
            parse_pair_training_example(&serde_json::json!({
                "features": [999.0, 999.0, 999.0, 999.0, 999.0, 999.0],
                "label": true
            }))
            .is_none(),
            "out-of-range arrays are not valid six-feature rows"
        );
        let parsed = parse_pair_training_example(&serde_json::json!({
            "features": [0.9, 0.8, 0.7, 0.6, 0.5, 1.0],
            "label": true
        }))
        .expect("in-range six-feature row parses");
        assert!(parsed.has_real_features());
    }

    /// Held-out eval rows must match the schema the model was fitted on: a
    /// legacy scalar row must be dropped (and counted), not scored as five
    /// fabricated zero features.
    #[tokio::test]
    async fn held_out_eval_drops_legacy_rows_instead_of_scoring_them_as_zeros() {
        let tmp = tempfile::tempdir().unwrap();
        let model_cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&model_cache).unwrap();
        let dataset = tmp.path().join("dataset").join("v9.0.0");
        std::fs::create_dir_all(&dataset).unwrap();
        std::fs::write(
            dataset.join("train.jsonl"),
            "{\"features\":[0.9,0.9,0.8,0.9,0.9,1.0],\"label\":true}\n{\"features\":[0.1,0.05,0.02,0.1,0.4,0.0],\"label\":false}\n",
        )
        .unwrap();
        std::fs::write(
            dataset.join("eval.jsonl"),
            "{\"features\":[0.8,0.8,0.7,0.8,0.8,1.0],\"label\":true}\n{\"features\":[0.2,0.1,0.1,0.2,0.5,0.0],\"label\":false}\n{\"score\":0.5,\"label\":true}\n",
        )
        .unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("/nonexistent/python"),
            laya_train: PathBuf::from("/nonexistent/laya-train"),
            model_cache: model_cache.clone(),
        }));
        t.train_candidate(&"v9.0.0".to_string()).await.unwrap();
        let cand = model_cache.join("candidates/v9.0.0");
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(cand.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["pair_count"], 2);
        assert_eq!(manifest["legacy_eval_rows_excluded"], 1);
        assert_eq!(
            manifest["calibration_tier"], "ProxyInternal",
            "a legacy held-out row means the partition is not all real features"
        );
        let calibration: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(cand.join("calibration.json")).unwrap())
                .unwrap();
        assert_eq!(calibration["source"], "builtin_logistic_regression_v1");
        assert_eq!(calibration["legacy_eval_rows_excluded"], 1);
        let eval: EvaluationReport =
            serde_json::from_str(&std::fs::read_to_string(cand.join("eval_report.json")).unwrap())
                .unwrap();
        assert_eq!(
            eval.suites[0].metrics["pair_count"], 2,
            "the legacy eval row must not be scored as a six-feature zero vector"
        );
    }

    /// An out-of-range feature array is not "real" evidence: with no valid
    /// feature rows the bundle must not claim DatasetCalibrated.
    #[tokio::test]
    async fn out_of_range_feature_rows_cannot_certify_dataset_tier() {
        let tmp = tempfile::tempdir().unwrap();
        let model_cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&model_cache).unwrap();
        let dataset = tmp.path().join("dataset").join("v10.0.0");
        std::fs::create_dir_all(&dataset).unwrap();
        std::fs::write(
            dataset.join("train.jsonl"),
            "{\"features\":[999.0,999.0,999.0,999.0,999.0,999.0],\"label\":true}\n",
        )
        .unwrap();
        std::fs::write(
            dataset.join("eval.jsonl"),
            "{\"features\":[0.8,0.8,0.7,0.8,0.8,1.0],\"label\":true}\n{\"features\":[0.2,0.1,0.1,0.2,0.5,0.0],\"label\":false}\n",
        )
        .unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("/nonexistent/python"),
            laya_train: PathBuf::from("/nonexistent/laya-train"),
            model_cache: model_cache.clone(),
        }));
        t.train_candidate(&"v10.0.0".to_string()).await.unwrap();
        let cand = model_cache.join("candidates/v10.0.0");
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(cand.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(
            manifest["calibration_tier"], "ProxyInternal",
            "out-of-range feature arrays must never certify DatasetCalibrated"
        );
        let calibration: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(cand.join("calibration.json")).unwrap())
                .unwrap();
        assert_eq!(calibration["source"], "builtin_proxy_fixture");
    }

    #[test]
    fn promote_fails_closed_on_root_cache_copy_failure_and_keeps_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let model_cache = tmp.path().join("model_cache");
        let version = "v-copy-fail";
        let cand_bundle = model_cache.join("candidates").join(version);
        std::fs::create_dir_all(&cand_bundle).unwrap();
        std::fs::write(cand_bundle.join("model.onnx"), b"onnx").unwrap();
        std::fs::write(cand_bundle.join("manifest.json"), b"{}").unwrap();
        std::fs::write(cand_bundle.join("calibration.json"), b"{}").unwrap();
        std::fs::write(cand_bundle.join("tokenizer.json"), b"{}").unwrap();
        std::fs::create_dir_all(model_cache.join("model.onnx")).unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("python"),
            laya_train: PathBuf::from("laya-train"),
            model_cache: model_cache.clone(),
        }));
        let mut manifest = ActiveManifest {
            active_version: Some("prev".to_string()),
            previous_good_version: Some("older".to_string()),
            candidate_version: Some(version.to_string()),
            shadow_version: Some("shadow".to_string()),
            ..Default::default()
        };
        let before = manifest.clone();
        let err = t
            .promote(&mut manifest, &version.to_string(), 0.9)
            .unwrap_err();
        assert!(
            err.to_string().contains("failed to copy model.onnx"),
            "{err}"
        );
        assert_eq!(manifest.active_version, before.active_version);
        assert_eq!(manifest.previous_good_version, before.previous_good_version);
        assert_eq!(manifest.candidate_version, before.candidate_version);
        assert_eq!(manifest.shadow_version, before.shadow_version);
    }

    #[test]
    fn rollback_fails_closed_on_root_cache_copy_failure_and_keeps_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let model_cache = tmp.path().join("model_cache");
        let prev = "v-prev-good";
        let cand_bundle = model_cache.join("candidates").join(prev);
        std::fs::create_dir_all(&cand_bundle).unwrap();
        std::fs::write(cand_bundle.join("model.onnx"), b"onnx").unwrap();
        std::fs::write(cand_bundle.join("manifest.json"), b"{}").unwrap();
        std::fs::write(cand_bundle.join("calibration.json"), b"{}").unwrap();
        std::fs::write(cand_bundle.join("tokenizer.json"), b"{}").unwrap();
        std::fs::create_dir_all(model_cache.join("model.onnx")).unwrap();
        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("python"),
            laya_train: PathBuf::from("laya-train"),
            model_cache: model_cache.clone(),
        }));
        let mut manifest = ActiveManifest {
            active_version: Some("broken".to_string()),
            previous_good_version: Some(prev.to_string()),
            candidate_version: Some("cand".to_string()),
            shadow_version: Some("shadow".to_string()),
            ..Default::default()
        };
        let before = manifest.clone();
        let err = t.rollback(&mut manifest).unwrap_err();
        assert!(
            err.to_string().contains("failed to copy model.onnx"),
            "{err}"
        );
        assert_eq!(manifest.active_version, before.active_version);
        assert_eq!(manifest.previous_good_version, before.previous_good_version);
        assert_eq!(manifest.candidate_version, before.candidate_version);
        assert_eq!(manifest.shadow_version, before.shadow_version);
    }

    #[test]
    fn promote_rejects_incomplete_candidate_bundle_without_modifying_root_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let model_cache = tmp.path().join("model_cache");
        let version = "v-incomplete";
        let cand_bundle = model_cache.join("candidates").join(version);
        std::fs::create_dir_all(&cand_bundle).unwrap();
        std::fs::write(cand_bundle.join("model.onnx"), b"new-onnx").unwrap();
        std::fs::write(cand_bundle.join("manifest.json"), b"{\"new\":true}").unwrap();
        std::fs::write(cand_bundle.join("calibration.json"), b"{\"new\":true}").unwrap();
        // tokenizer.json intentionally missing

        std::fs::create_dir_all(&model_cache).unwrap();
        std::fs::write(model_cache.join("model.onnx"), b"old-onnx").unwrap();
        std::fs::write(model_cache.join("manifest.json"), b"{\"old\":true}").unwrap();
        std::fs::write(model_cache.join("calibration.json"), b"{\"old\":true}").unwrap();
        std::fs::write(model_cache.join("tokenizer.json"), b"{\"old\":true}").unwrap();

        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("python"),
            laya_train: PathBuf::from("laya-train"),
            model_cache: model_cache.clone(),
        }));
        let mut manifest = ActiveManifest {
            active_version: Some("prev".to_string()),
            previous_good_version: Some("older".to_string()),
            candidate_version: Some(version.to_string()),
            shadow_version: Some("shadow".to_string()),
            ..Default::default()
        };
        let before = manifest.clone();
        let err = t
            .promote(&mut manifest, &version.to_string(), 0.9)
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("missing required artifact tokenizer.json"),
            "{err}"
        );
        assert_eq!(manifest.active_version, before.active_version);
        assert_eq!(manifest.previous_good_version, before.previous_good_version);
        assert_eq!(manifest.candidate_version, before.candidate_version);
        assert_eq!(manifest.shadow_version, before.shadow_version);
        assert_eq!(
            std::fs::read(model_cache.join("model.onnx")).unwrap(),
            b"old-onnx"
        );
        assert_eq!(
            std::fs::read(model_cache.join("manifest.json")).unwrap(),
            b"{\"old\":true}"
        );
        assert_eq!(
            std::fs::read(model_cache.join("calibration.json")).unwrap(),
            b"{\"old\":true}"
        );
        assert_eq!(
            std::fs::read(model_cache.join("tokenizer.json")).unwrap(),
            b"{\"old\":true}"
        );
    }

    #[test]
    fn promote_failure_on_later_artifact_leaves_existing_root_cache_intact() {
        let tmp = tempfile::tempdir().unwrap();
        let model_cache = tmp.path().join("model_cache");
        let version = "v-late-fail";
        let cand_bundle = model_cache.join("candidates").join(version);
        std::fs::create_dir_all(&cand_bundle).unwrap();
        std::fs::write(cand_bundle.join("model.onnx"), b"new-onnx").unwrap();
        std::fs::write(cand_bundle.join("manifest.json"), b"{\"new\":true}").unwrap();
        std::fs::write(cand_bundle.join("calibration.json"), b"{\"new\":true}").unwrap();
        std::fs::write(cand_bundle.join("tokenizer.json"), b"{\"new\":true}").unwrap();

        std::fs::create_dir_all(&model_cache).unwrap();
        std::fs::write(model_cache.join("model.onnx"), b"old-onnx").unwrap();
        std::fs::write(model_cache.join("manifest.json"), b"{\"old\":true}").unwrap();
        std::fs::create_dir_all(model_cache.join("calibration.json")).unwrap(); // force failure on later artifact
        std::fs::write(model_cache.join("tokenizer.json"), b"{\"old\":true}").unwrap();

        let t = Trainer::new(Arc::new(LocalTrainingRuntime {
            python: PathBuf::from("python"),
            laya_train: PathBuf::from("laya-train"),
            model_cache: model_cache.clone(),
        }));
        let mut manifest = ActiveManifest {
            active_version: Some("prev".to_string()),
            previous_good_version: Some("older".to_string()),
            candidate_version: Some(version.to_string()),
            shadow_version: Some("shadow".to_string()),
            ..Default::default()
        };
        let before = manifest.clone();
        let err = t
            .promote(&mut manifest, &version.to_string(), 0.9)
            .unwrap_err();
        assert!(
            err.to_string().contains("failed to copy calibration.json"),
            "{err}"
        );
        assert_eq!(manifest.active_version, before.active_version);
        assert_eq!(manifest.previous_good_version, before.previous_good_version);
        assert_eq!(manifest.candidate_version, before.candidate_version);
        assert_eq!(manifest.shadow_version, before.shadow_version);
        assert_eq!(
            std::fs::read(model_cache.join("model.onnx")).unwrap(),
            b"old-onnx"
        );
        assert_eq!(
            std::fs::read(model_cache.join("manifest.json")).unwrap(),
            b"{\"old\":true}"
        );
        assert!(model_cache.join("calibration.json").is_dir());
        assert_eq!(
            std::fs::read(model_cache.join("tokenizer.json")).unwrap(),
            b"{\"old\":true}"
        );
    }
}
