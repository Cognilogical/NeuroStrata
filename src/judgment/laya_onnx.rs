/// Local Laya ONNX inference provider implementing `JudgmentProvider` for
/// deduplication candidate judgment. Uses canonical Rust `noul` questions and a
/// provisioned local ONNX bundle path (`allow_download = false`). CPU inference
/// runs inside `spawn_blocking` to avoid blocking the async runtime.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use ort::session::Session;
use ort::value::TensorElementType;
use tokenizers::Tokenizer;

use crate::judgment::{CalibrationTier, DuplicateJudgment, JudgmentProvider};
use crate::traits::{MemoryPayload, SearchResult};

/// Maximum absolute value allowed for a calibration weight or bias.
pub const MAX_CALIBRATION_ABS: f32 = 1_000.0;
/// Maximum allowed calibration temperature (must also be finite and > 0).
pub const MAX_CALIBRATION_TEMPERATURE: f32 = 100.0;

/// Temperatures are semantically equal when they agree within a small
/// relative+absolute tolerance. This accepts JSON decimal round-trips that
/// land on a different f32 bit pattern while still rejecting genuinely
/// different values.
fn temperatures_match(a: f32, b: f32) -> bool {
    let diff = (a - b).abs();
    let scale = a.abs().max(b.abs());
    diff <= 1e-6_f32.max(scale * 1e-6_f32)
}
/// Maximum artifact sizes (fail closed on oversized reads/field accumulation).
pub const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
pub const MAX_CALIBRATION_BYTES: u64 = 1024 * 1024;
pub const MAX_TOKENIZER_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_MODEL_BYTES: u64 = 512 * 1024 * 1024;

fn read_capped(path: &Path, max_bytes: u64, label: &str) -> Result<Vec<u8>> {
    let meta = std::fs::metadata(path)
        .map_err(|e| anyhow!("Cannot read {label} at {}: {e}", path.display()))?;
    if meta.len() > max_bytes {
        return Err(anyhow!(
            "{label} at {} exceeds size cap ({} > {} bytes)",
            path.display(),
            meta.len(),
            max_bytes
        ));
    }
    let bytes = std::fs::read(path)
        .map_err(|e| anyhow!("Cannot read {label} at {}: {e}", path.display()))?;
    if bytes.len() as u64 > max_bytes {
        return Err(anyhow!(
            "{label} at {} exceeds size cap after read ({} > {} bytes)",
            path.display(),
            bytes.len(),
            max_bytes
        ));
    }
    Ok(bytes)
}
/// Compiled-in SHA-256 of the shipped `artifacts/laya-bundle/model.onnx`.
/// Loads of the default shipped bundle trust this anchor instead of any
/// declaration inside the bundle.
pub const DEFAULT_LAYA_MODEL_SHA256: &str =
    "695a4fbb2fc63288f2e6a29054304b9f0f157b08e4c5da8bada9bdb6072aa5e8";
/// Default external temperature pin for the shipped bundle.
pub const DEFAULT_LAYA_TEMPERATURE: f32 = 1.0;
/// Compiled-in model identity pin for the shipped bundle. The manifest must
/// resolve to this identity; it cannot promote another version into the
/// active slot.
pub const DEFAULT_LAYA_MODEL_VERSION: &str = "v1.11.1";
/// Compiled-in calibration-tier pin for the shipped bundle. Write blocking is
/// off unless an operator explicitly pins a Gold-tier bundle.
pub const DEFAULT_LAYA_CALIBRATION_TIER: CalibrationTier = CalibrationTier::ProxyInternal;

/// External trust anchor for a Laya bundle. It comes from operator config or
/// compiled-in shipped defaults, never from the bundle being validated, so a
/// tampered manifest or calibration file cannot authenticate itself or
/// promote its policy-driving identity/tier.
#[derive(Debug, Clone, PartialEq)]
pub struct LayaTrustAnchor {
    pub model_sha256: String,
    pub calibration_sha256: Option<String>,
    pub temperature: f32,
    /// Trusted candidate identity: the manifest `model_version` must match.
    pub model_version: String,
    /// Trusted policy tier: the manifest `calibration_tier` must match, and
    /// only a pinned Gold tier may gate writes.
    pub calibration_tier: CalibrationTier,
}

impl Default for LayaTrustAnchor {
    fn default() -> Self {
        Self {
            model_sha256: DEFAULT_LAYA_MODEL_SHA256.to_string(),
            calibration_sha256: None,
            temperature: DEFAULT_LAYA_TEMPERATURE,
            model_version: DEFAULT_LAYA_MODEL_VERSION.to_string(),
            calibration_tier: DEFAULT_LAYA_CALIBRATION_TIER,
        }
    }
}

fn validate_anchor_sha(label: &str, value: &str) -> Result<()> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(anyhow!(
            "Laya trust anchor {label} must be a 64-character hex SHA-256"
        ));
    }
    Ok(())
}

impl LayaTrustAnchor {
    pub fn validate(&self) -> Result<()> {
        validate_anchor_sha("model_sha256", &self.model_sha256)?;
        if let Some(calibration_sha256) = &self.calibration_sha256 {
            validate_anchor_sha("calibration_sha256", calibration_sha256)?;
        }
        if !self.temperature.is_finite()
            || self.temperature <= 0.0
            || self.temperature > MAX_CALIBRATION_TEMPERATURE
        {
            return Err(anyhow!(
                "Laya trust anchor temperature out of range (0 < t <= {MAX_CALIBRATION_TEMPERATURE} required)"
            ));
        }
        if self.model_version.trim().is_empty() {
            return Err(anyhow!(
                "Laya trust anchor model_version must be a non-empty string"
            ));
        }
        Ok(())
    }

    pub fn from_config(config: &crate::config::DeduplicationConfig) -> Result<Self> {
        let model_sha256 = match &config.laya_model_sha256 {
            Some(value) => value.trim().to_string(),
            None => DEFAULT_LAYA_MODEL_SHA256.to_string(),
        };
        let calibration_sha256 = config
            .laya_calibration_sha256
            .as_ref()
            .map(|value| value.trim().to_string());
        let temperature = config.laya_temperature.unwrap_or(DEFAULT_LAYA_TEMPERATURE);
        let model_version = match &config.laya_model_version {
            Some(value) => value.trim().to_string(),
            None => DEFAULT_LAYA_MODEL_VERSION.to_string(),
        };
        let calibration_tier = config
            .laya_calibration_tier
            .unwrap_or(DEFAULT_LAYA_CALIBRATION_TIER);
        let anchor = Self {
            model_sha256,
            calibration_sha256,
            temperature,
            model_version,
            calibration_tier,
        };
        anchor.validate()?;
        Ok(anchor)
    }
}

/// Test-only helper: derive the anchor a fixture's own producer would pin from
/// its model/calibration bytes. Production callers get anchors from operator
/// config or compiled-in shipped defaults, never from the bundle under test.
#[cfg(test)]
pub(crate) fn fixture_anchor(bundle_dir: &std::path::Path) -> LayaTrustAnchor {
    use sha2::{Digest, Sha256};
    let manifest = std::fs::read(bundle_dir.join("manifest.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let model_sha256 = std::fs::read(bundle_dir.join("model.onnx"))
        .map(|bytes| hex::encode(Sha256::digest(&bytes)))
        .unwrap_or_default();
    let calibration_bytes = std::fs::read(bundle_dir.join("calibration.json")).ok();
    let calibration_sha256 = calibration_bytes
        .as_deref()
        .map(|bytes| hex::encode(Sha256::digest(bytes)));
    let temperature = calibration_bytes
        .as_deref()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok())
        .and_then(|v| {
            v.pointer("/linear/temperature")
                .or_else(|| v.get("temperature"))
                .and_then(|t| t.as_f64())
        })
        .map(|t| t as f32)
        .filter(|t| t.is_finite() && *t > 0.0 && *t <= MAX_CALIBRATION_TEMPERATURE)
        .unwrap_or(DEFAULT_LAYA_TEMPERATURE);
    let model_version = manifest
        .as_ref()
        .and_then(resolve_manifest_identity)
        .unwrap_or_default();
    let calibration_tier = manifest
        .as_ref()
        .map(parse_manifest_calibration_tier)
        .unwrap_or(DEFAULT_LAYA_CALIBRATION_TIER);
    LayaTrustAnchor {
        model_sha256,
        calibration_sha256,
        temperature,
        model_version,
        calibration_tier,
    }
}

fn default_temperature() -> f32 {
    1.0
}

fn default_feature_schema_v1() -> String {
    LAYA_PAIR_FEATURE_SCHEMA_V1.to_string()
}

/// Explicit linear pair scorer loaded from `calibration.json`: the honest
/// fallback when the ONNX artifact is a stub or its input shape is unsupported.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinearCalibration {
    /// Pairwise feature weights, length must be 6.
    pub weights: [f32; 6],
    pub bias: f32,
    /// Temperature for sigmoid scaling; > 0.
    #[serde(default = "default_temperature")]
    pub temperature: f32,
    /// Feature schema version for forward compatibility.
    #[serde(default = "default_feature_schema_v1")]
    pub feature_schema: String,
}

/// Returns true when ONNX bytes fail structural graph validation (compact
/// stub, malformed, truncated, random, or missing the Laya graph contract).
pub fn is_stub_onnx_bytes(bytes: &[u8]) -> bool {
    crate::laya::is_stub_onnx_bytes(bytes)
}

/// Returns true when a bundle manifest declares (or phrases) a stub export.
pub fn is_stub_manifest(manifest: &serde_json::Value) -> bool {
    if manifest.get("is_stub").and_then(|v| v.as_bool()) == Some(true) {
        return true;
    }
    manifest
        .pointer("/onnx_export/note")
        .and_then(|v| v.as_str())
        .map(|s| s.to_ascii_lowercase().contains("compact stub"))
        .unwrap_or(false)
}

/// Loaded calibration plus whether temperature was explicitly declared.
struct CalibrationLoad {
    cal: LinearCalibration,
    temperature_explicit: bool,
}

/// One-shot test seam after calibration bytes are read and hash-verified but
/// before they are parsed. A test can swap or delete the on-disk file here and
/// prove the parser consumes the verified buffer, never a re-read.
#[cfg(test)]
mod calibration_read_seam {
    use std::cell::RefCell;

    thread_local! {
        static HOOK: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    /// Disarms the seam on drop so a failed test cannot leak it into the next
    /// test scheduled on the same thread.
    #[must_use = "dropping the seam guard releases the fault-injection window"]
    pub(super) struct ArmedSeam(());

    impl Drop for ArmedSeam {
        fn drop(&mut self) {
            HOOK.with(|h| *h.borrow_mut() = None);
        }
    }

    pub(super) fn arm(hook: Box<dyn FnOnce()>) -> ArmedSeam {
        HOOK.with(|h| *h.borrow_mut() = Some(hook));
        ArmedSeam(())
    }

    pub(super) fn after_verify() {
        if let Some(hook) = HOOK.with(|h| h.borrow_mut().take()) {
            hook();
        }
    }
}

/// Parse calibration from the exact bytes whose hash was verified. Accepts
/// flat `{weights,bias,...}` or nested `{linear:{...}}` layouts; any malformed,
/// non-finite, wrong-length, wrong-typed, out-of-range, or unknown-schema
/// calibration is refused (fail closed). `temperature` and `feature_schema` may
/// be absent (defaults: 1.0 and `laya_pair_v1`) but a present field of the wrong
/// type or out of range is an error, never silently replaced. The parser never
/// re-opens the path: a file swapped or deleted after the integrity check cannot
/// be parsed unverified, nor silently downgrade the bundle to uncalibrated
/// (`None` is only the absence observed before the hash check; `load()`
/// refuses outright when the manifest declared a calibration hash).
fn load_calibration_from_bytes(bytes: Option<&[u8]>) -> Result<Option<CalibrationLoad>> {
    match bytes {
        Some(bytes) => parse_calibration(bytes).map(Some),
        None => Ok(None),
    }
}

fn validate_calibration_declaration(
    manifest: &serde_json::Value,
    calibration_bytes: Option<&[u8]>,
) -> Result<()> {
    let declared_calibration_sha = manifest.get("calibration_sha256");
    match calibration_bytes {
        None => {
            if declared_calibration_sha.is_some() {
                return Err(anyhow!(
                    "Manifest declares calibration_sha256 but calibration.json is missing"
                ));
            }
        }
        Some(bytes) => {
            let expected_sha = declared_calibration_sha
                .and_then(|x| x.as_str())
                .ok_or_else(|| {
                    anyhow!(
                        "Manifest missing or non-string calibration_sha256 for calibration.json"
                    )
                })?;
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(bytes);
            let actual = hex::encode(hasher.finalize());
            if !actual.eq_ignore_ascii_case(expected_sha) {
                return Err(anyhow!("Manifest SHA-256 mismatch for calibration.json"));
            }
        }
    }
    Ok(())
}

fn validate_calibration_anchor(
    calibration_bytes: Option<&[u8]>,
    anchor: &LayaTrustAnchor,
) -> Result<()> {
    match (calibration_bytes, anchor.calibration_sha256.as_deref()) {
        (None, None) => Ok(()),
        (None, Some(_)) => Err(anyhow!(
            "Calibration SHA-256 is pinned by the external trust anchor but calibration.json is missing"
        )),
        (Some(_), None) => Err(anyhow!(
            "calibration.json requires an external calibration_sha256 pin; refusing unanchored calibration"
        )),
        (Some(bytes), Some(expected)) => {
            use sha2::{Digest, Sha256};
            let actual = hex::encode(Sha256::digest(bytes));
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(anyhow!(
                    "Calibration SHA-256 mismatch against external trust anchor"
                ));
            }
            Ok(())
        }
    }
}

fn parse_calibration(bytes: &[u8]) -> Result<CalibrationLoad> {
    let v: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| anyhow!("Bad calibration.json JSON: {e}"))?;
    let (weights_v, bias_v, temp_v, schema_v, names_v) = if let Some(lin) = v.get("linear") {
        (
            lin.get("weights"),
            lin.get("bias"),
            lin.get("temperature").or(v.get("temperature")),
            lin.get("feature_schema").or(v.get("feature_schema")),
            lin.get("feature_names").or(v.get("feature_names")),
        )
    } else {
        (
            v.get("weights"),
            v.get("bias"),
            v.get("temperature"),
            v.get("feature_schema"),
            v.get("feature_names"),
        )
    };
    let arr = weights_v
        .and_then(|x| x.as_array())
        .ok_or_else(|| anyhow!("calibration.json missing weights array"))?;
    if arr.len() != 6 {
        return Err(anyhow!(
            "calibration.json weights must have length 6, got {}",
            arr.len()
        ));
    }
    let mut weights = [0.0f32; 6];
    for (i, x) in arr.iter().enumerate() {
        let f = x
            .as_f64()
            .ok_or_else(|| anyhow!("calibration.json weight[{i}] is not a number"))?
            as f32;
        if !f.is_finite() || f.abs() > MAX_CALIBRATION_ABS {
            return Err(anyhow!(
                "calibration.json weight[{i}] out of range (finite, abs <= {MAX_CALIBRATION_ABS} required)"
            ));
        }
        weights[i] = f;
    }
    let bias = bias_v
        .and_then(|x| x.as_f64())
        .ok_or_else(|| anyhow!("calibration.json missing numeric bias"))? as f32;
    if !bias.is_finite() || bias.abs() > MAX_CALIBRATION_ABS {
        return Err(anyhow!(
            "calibration.json bias out of range (finite, abs <= {MAX_CALIBRATION_ABS} required)"
        ));
    }
    // Absence means the documented default for temperature only; presence with
    // the wrong type or out-of-range value is refused (fail closed, no silent
    // repair). feature_schema and feature_names are mandatory contract fields.
    let (temperature, temperature_explicit) = match temp_v {
        None => (default_temperature(), false),
        Some(x) => {
            let f = x
                .as_f64()
                .ok_or_else(|| anyhow!("calibration.json temperature is not a number"))?
                as f32;
            if !f.is_finite() || f <= 0.0 || f > MAX_CALIBRATION_TEMPERATURE {
                return Err(anyhow!(
                    "calibration.json temperature out of range (0 < t <= {MAX_CALIBRATION_TEMPERATURE} required)"
                ));
            }
            (f, true)
        }
    };
    let feature_schema = match schema_v {
        None => {
            return Err(anyhow!(
                "calibration.json missing feature_schema (expected {LAYA_PAIR_FEATURE_SCHEMA_V1})"
            ))
        }
        Some(x) => x
            .as_str()
            .ok_or_else(|| anyhow!("calibration.json feature_schema is not a string"))?
            .to_string(),
    };
    if feature_schema != LAYA_PAIR_FEATURE_SCHEMA_V1 {
        return Err(anyhow!(
            "calibration.json feature_schema must be {LAYA_PAIR_FEATURE_SCHEMA_V1}"
        ));
    }
    let names = names_v.ok_or_else(|| anyhow!("calibration.json missing feature_names"))?;
    let array = names
        .as_array()
        .ok_or_else(|| anyhow!("calibration.json feature_names must be an array of strings"))?;
    let declared: Vec<&str> = array
        .iter()
        .map(|name| {
            name.as_str().ok_or_else(|| {
                anyhow!("calibration.json feature_names must be an array of strings")
            })
        })
        .collect::<Result<Vec<_>>>()?;
    if declared.as_slice() != crate::laya::LAYA_PAIR_FEATURE_NAMES.as_slice() {
        return Err(anyhow!(
            "calibration.json feature_names must match {:?}, got {:?}",
            crate::laya::LAYA_PAIR_FEATURE_NAMES,
            declared
        ));
    }
    Ok(CalibrationLoad {
        cal: LinearCalibration {
            weights,
            bias,
            temperature,
            feature_schema,
        },
        temperature_explicit,
    })
}

/// Parse a bundle tokenizer from already-read bytes, surfacing a corrupt or
/// invalid tokenizer instead of silently falling back to whitespace.
fn parse_bundle_tokenizer(path: &Path, bytes: &[u8]) -> Result<Arc<Tokenizer>> {
    Tokenizer::from_bytes(bytes)
        .map(Arc::new)
        .map_err(|e| anyhow!("tokenizer.json at {} failed to parse: {e}", path.display()))
}

/// Outcome of reading a bundle's `tokenizer.json`.
///
/// A real tokenizer is authoritative for feature extraction. The built-in
/// minimal whitespace tokenizer is a present, valid contract artifact but is
/// intentionally degenerate as a WordLevel encoder (only `<unk>`), so it maps
/// to the whitespace tokenization path to keep ordinary words distinguishable.
#[derive(Clone)]
enum BundleTokenizerLoad {
    /// No `tokenizer.json` present (only allowed for the shipped stub bundle).
    Absent,
    /// The exact built-in minimal whitespace tokenizer: present and valid, but
    /// feature extraction must use the whitespace path.
    BuiltinWhitespace,
    /// A real supplied tokenizer; authoritative over whitespace.
    Real(Arc<Tokenizer>),
}

impl BundleTokenizerLoad {
    fn tokenizer(&self) -> Option<Arc<Tokenizer>> {
        match self {
            Self::Real(tok) => Some(Arc::clone(tok)),
            Self::Absent | Self::BuiltinWhitespace => None,
        }
    }

    fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }
}

/// The tokenizer a bundle supplies for pair-feature computation.
/// One loader feeds both scoring (`judge_duplicates`) and recording (the
/// server's pair-feature capture through `JudgmentProvider`), so the two paths
/// cannot disagree about how content is tokenized. A present-but-unreadable,
/// oversized, or corrupt file is an error (fail closed) — never an implicit
/// whitespace fallback that would silently change feature extraction. An absent
/// file is `Absent`: the shipped stub bundle predates the tokenizer and never
/// gates, while `load` still refuses a missing tokenizer for a non-stub bundle.
/// The built-in minimal whitespace tokenizer is recognized and mapped to the
/// whitespace path so its degenerate `<unk>` vocabulary cannot collapse features.
fn load_bundle_tokenizer(root: &Path) -> Result<BundleTokenizerLoad> {
    let path = root.join("tokenizer.json");
    let bytes = match std::fs::metadata(&path) {
        Ok(meta) => {
            if meta.len() > MAX_TOKENIZER_BYTES {
                return Err(anyhow!(
                    "tokenizer.json at {} exceeds size cap ({} > {} bytes)",
                    path.display(),
                    meta.len(),
                    MAX_TOKENIZER_BYTES
                ));
            }
            std::fs::read(&path)
                .map_err(|e| anyhow!("Cannot read tokenizer.json at {}: {e}", path.display()))?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BundleTokenizerLoad::Absent)
        }
        Err(e) => {
            return Err(anyhow!(
                "Cannot read tokenizer.json at {}: {e}",
                path.display()
            ))
        }
    };
    // Parse first so a corrupt present file is always a hard error, even if it
    // somehow resembled the minimal shape.
    let parsed = parse_bundle_tokenizer(&path, &bytes)?;
    let json: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| {
        anyhow!(
            "tokenizer.json at {} is not valid JSON: {e}",
            path.display()
        )
    })?;
    if crate::laya::is_minimal_whitespace_tokenizer_json(&json) {
        return Ok(BundleTokenizerLoad::BuiltinWhitespace);
    }
    Ok(BundleTokenizerLoad::Real(parsed))
}

/// Resolve the ONE identity a bundle manifest declares. Candidate identity
/// (`model_version`, then legacy `version`) wins over the bundle-level
/// `bundle_version` because promotion records the candidate as active; every
/// loader and the serving provider must therefore agree on this value.
/// Absent or whitespace-only fields are treated as absent.
pub fn resolve_manifest_identity(manifest: &serde_json::Value) -> Option<String> {
    let non_empty = |key: &str| {
        manifest
            .get(key)
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    non_empty("model_version")
        .or_else(|| non_empty("version"))
        .or_else(|| non_empty("bundle_version"))
        .map(str::to_string)
}

/// Map the manifest's declared calibration tier to the policy enum. Any
/// missing, unknown, or non-string declaration is treated as uncalibrated
/// (ProxyInternal); only an explicit Gold declaration maps to Gold, and `load`
/// additionally refuses it unless the external anchor pins the same tier.
fn parse_manifest_calibration_tier(manifest: &serde_json::Value) -> CalibrationTier {
    match manifest.get("calibration_tier").and_then(|x| x.as_str()) {
        Some("GoldShipped" | "gold_shipped" | "DatasetCalibrated" | "dataset_calibrated") => {
            CalibrationTier::Gold
        }
        _ => CalibrationTier::ProxyInternal,
    }
}

/// Journal written before an installed bundle is set aside. `target` is a
/// symlink into a content directory, so normal replacement is one atomic
/// rename; the journal exists only for the legacy real-directory conversion,
/// where the target is briefly moved, and lets a later fetch or load finish
/// or roll back an interrupted conversion.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SwapJournal {
    version: u32,
    target_name: String,
    new_content: String,
    old_content: Option<String>,
}

/// A `JudgmentProvider` for Laya ONNX models loaded and validated by the
/// runtime system. Inference is performed locally via ONNX Runtime with
/// `spawn_blocking` to avoid blocking the async runtime.
pub struct LayaOnnxProvider {
    /// Bundle tokenizer, shared by scoring (`judge_duplicates`) and the
    /// server's pair-feature recording so both agree on tokenization. `None`
    /// only for the shipped stub bundle, which carries no tokenizer.
    tokenizer: Option<Arc<Tokenizer>>,
    /// ONNX Runtime inference semaphore, bounding concurrent CPU inference.
    inference_semaphore: Arc<Semaphore>,
    /// The last-known runtime state of this provider.
    state: crate::judgment::RuntimeState,
    /// ONNX Runtime session for inference (local-first; disabled only on remote-model config).
    inference_session: Option<Arc<std::sync::Mutex<ort::session::Session>>>,
    /// Temperature for temperature-scaled confidence.
    temperature: f32,
    /// Model version recorded in the bundle manifest.
    model_version: String,
    /// Calibration tier recorded in the bundle manifest.
    calibration_tier: crate::judgment::CalibrationTier,
    /// Embedder identity recorded in the bundle manifest.
    embedder_id: String,
    /// Explicit linear calibration used when ONNX is stub/missing but
    /// calibration.json provides real weights. Also used as fallback when
    /// session exists but input shape is unsupported.
    calibration: Option<LinearCalibration>,
    /// True when model bytes/manifest are recognized as a compact stub.
    is_stub_model: bool,
}

impl LayaOnnxProvider {
    /// Load an ONNX bundle from `bundle_dir`, attaching it to the inference
    /// semaphore. Validates the bundle layout (manifest, checkpoint paths,
    /// embedder identity) against the external `anchor` before attaching.
    ///
    /// The anchor lives outside the bundle: model bytes, calibration bytes when
    /// present, the effective temperature, the candidate model identity, and
    /// the calibration tier must match it. Manifest-declared hashes/temperature/
    /// tier/version are checked for consistency with the anchor, never trusted
    /// as their own root. Validation gates on anchor and declaration integrity,
    /// while an ORT session that cannot be opened only degrades the state to
    /// `Unavailable`/`Degraded` because explicit linear calibration may still
    /// score. `validate_fetched_bundle` is load-equivalent by calling this same
    /// function and rejecting any non-usable result.
    pub fn load(
        bundle_dir: &Path,
        semaphore: Arc<Semaphore>,
        anchor: &LayaTrustAnchor,
    ) -> Result<Self> {
        anchor.validate()?;
        // A process may have stopped between set-aside and re-link of a legacy
        // bundle; serve the recovered artifact instead of a missing target.
        if let Err(e) = Self::recover_interrupted_swap(bundle_dir) {
            tracing::warn!(?e, "could not recover interrupted Laya bundle swap");
        }
        let canonical = std::fs::canonicalize(bundle_dir)?;
        // Present-file errors (unreadable, oversized, corrupt) fail closed here;
        // absence is judged below once the bundle is known to be stub or real.
        // The built-in minimal whitespace tokenizer is present+valid but maps to
        // the whitespace path so its degenerate `<unk>`-only vocab cannot collapse
        // unigram features.
        let tokenizer_load = load_bundle_tokenizer(&canonical)?;
        let manifest_path = canonical.join("manifest.json");
        if !manifest_path.exists() {
            return Err(anyhow!("Bundle missing manifest.json"));
        }
        let model_path = canonical.join("model.onnx");
        if !model_path.exists() {
            return Err(anyhow!("Bundle missing model.onnx"));
        }
        // Read manifest to validate embedder identity and extract version/temperature/tier
        let manifest_bytes = read_capped(&manifest_path, MAX_MANIFEST_BYTES, "manifest.json")?;
        let manifest_text = String::from_utf8(manifest_bytes)
            .map_err(|e| anyhow!("Manifest at {} is not UTF-8: {e}", manifest_path.display()))?;
        let manifest: serde_json::Value = serde_json::from_str(&manifest_text)
            .map_err(|e| anyhow!(format!("Bad manifest JSON: {e}")))?;

        // A version must be declared and non-empty after trimming: a
        // serving provider must never mint a fabricated model identity
        // for an unversioned bundle. Use the single shared precedence so
        // loading, promotion, and serving report the same identity.
        let model_version = resolve_manifest_identity(&manifest).ok_or_else(|| {
            anyhow!("Bundle manifest declares no model_version, version or bundle_version")
        })?;

        // Policy-driving manifest fields are never trusted on their own: both
        // the identity and the calibration tier must match the external anchor.
        // A manifest edit cannot promote a model to active or Gold tier.
        if model_version != anchor.model_version {
            return Err(anyhow!(
                "Manifest model_version does not match external trust anchor"
            ));
        }
        let declared_tier = parse_manifest_calibration_tier(&manifest);
        if declared_tier != anchor.calibration_tier {
            return Err(anyhow!(
                "Manifest calibration_tier does not match external trust anchor"
            ));
        }
        let calibration_tier = anchor.calibration_tier;

        // Manifest temperature: explicit presence must be valid (fail closed).
        let manifest_temperature: Option<f32> = match manifest.get("temperature") {
            None => None,
            Some(x) => {
                let f = x
                    .as_f64()
                    .ok_or_else(|| anyhow!("Manifest temperature invalid"))?
                    as f32;
                if !f.is_finite() || f <= 0.0 || f > MAX_CALIBRATION_TEMPERATURE {
                    return Err(anyhow!("Manifest temperature invalid"));
                }
                Some(f)
            }
        };

        // Read model bytes once: SHA-256 verification against the external
        // anchor and stub detection both judge the same artifact.
        let model_bytes = read_capped(&model_path, MAX_MODEL_BYTES, "model.onnx")?;
        let actual_model_sha = {
            use sha2::{Digest, Sha256};
            hex::encode(Sha256::digest(&model_bytes))
        };
        if !actual_model_sha.eq_ignore_ascii_case(&anchor.model_sha256) {
            return Err(anyhow!(
                "Model SHA-256 mismatch against external trust anchor"
            ));
        }
        if matches!(calibration_tier, CalibrationTier::Gold)
            && manifest.get("model_sha256").is_none()
        {
            return Err(anyhow!("Gold-tier manifest missing required model_sha256"));
        }
        if let Some(sha_val) = manifest.get("model_sha256") {
            let expected_sha = sha_val
                .as_str()
                .ok_or_else(|| anyhow!("Manifest model_sha256 must be a string"))?;
            let expected_sha = expected_sha.trim();
            if expected_sha.is_empty() {
                return Err(anyhow!("Manifest model_sha256 must not be empty"));
            }
            if !expected_sha.eq_ignore_ascii_case(&anchor.model_sha256) {
                return Err(anyhow!(
                    "Manifest model_sha256 does not match external trust anchor"
                ));
            }
            if !actual_model_sha.eq_ignore_ascii_case(expected_sha) {
                return Err(anyhow!("Manifest SHA-256 mismatch for model.onnx"));
            }
        }

        // Calibration integrity: when calibration.json exists, manifest must
        // declare calibration_sha256 and match, and the external anchor must
        // pin the calibration bytes (fail closed).
        let calibration_path = canonical.join("calibration.json");
        let calibration_bytes = match std::fs::metadata(&calibration_path) {
            Ok(meta) => {
                if meta.len() > MAX_CALIBRATION_BYTES {
                    return Err(anyhow!(
                        "calibration.json at {} exceeds size cap ({} > {} bytes)",
                        calibration_path.display(),
                        meta.len(),
                        MAX_CALIBRATION_BYTES
                    ));
                }
                Some(
                    std::fs::read(&calibration_path)
                        .map_err(|e| anyhow!("Cannot read calibration.json: {e}"))?,
                )
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(anyhow!("Cannot read calibration.json: {e}")),
        };
        validate_calibration_declaration(&manifest, calibration_bytes.as_deref())?;
        validate_calibration_anchor(calibration_bytes.as_deref(), anchor)?;
        // Test seam: the verified bytes are now in hand; a swap or deletion of
        // the on-disk file from here on must not change what is parsed.
        #[cfg(test)]
        calibration_read_seam::after_verify();

        let embedder_id = manifest
            .get("embedder_id")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Manifest missing or empty embedder_id"))?
            .to_string();

        let stub_manifest = is_stub_manifest(&manifest);
        let stub_bytes = is_stub_onnx_bytes(&model_bytes);
        let is_stub_model = stub_manifest || stub_bytes;
        // A stub bundle may omit tokenizer.json (the shipped artifact is a
        // structural stub that never gates). A real bundle must carry one:
        // feature extraction would otherwise silently downgrade to whitespace.
        // The built-in minimal whitespace tokenizer counts as present (its file
        // was read and validated) but is not a real encoder.
        if tokenizer_load.is_absent() && !is_stub_model {
            return Err(anyhow!(
                "Bundle missing tokenizer.json at {}",
                canonical.join("tokenizer.json").display()
            ));
        }
        let tokenizer = tokenizer_load.tokenizer();
        let calibration_load = load_calibration_from_bytes(calibration_bytes.as_deref())?;
        let (mut calibration, calibration_temperature_explicit) = match calibration_load {
            Some(load) => (Some(load.cal), load.temperature_explicit),
            None => (None, false),
        };

        // Temperature is pinned by the external anchor. Explicit values in
        // the bundle may agree with each other and the anchor, never override it.
        // Tolerance allows JSON decimal round-trips (same semantic value may
        // serialize to a different f32 bit pattern) while still failing closed
        // on genuinely different temperatures.
        if calibration_temperature_explicit {
            if let (Some(ct), Some(mt)) = (
                calibration.as_ref().map(|c| c.temperature),
                manifest_temperature,
            ) {
                if !temperatures_match(ct, mt) {
                    return Err(anyhow!("Manifest/calibration temperature mismatch"));
                }
            }
        }
        if let Some(mt) = manifest_temperature {
            if !temperatures_match(mt, anchor.temperature) {
                return Err(anyhow!(
                    "Manifest temperature does not match external trust anchor"
                ));
            }
        }
        if calibration_temperature_explicit {
            if let Some(ct) = calibration.as_ref().map(|c| c.temperature) {
                if !temperatures_match(ct, anchor.temperature) {
                    return Err(anyhow!(
                        "Calibration temperature does not match external trust anchor"
                    ));
                }
            }
        }
        // Every scoring path uses the external pin, including linear
        // calibration whose file omitted the optional temperature (the parser
        // supplied the 1.0 default only as a placeholder).
        if let Some(cal) = calibration.as_mut() {
            cal.temperature = anchor.temperature;
        }
        let temperature = anchor.temperature;

        // A compact stub is not neural inference: never build a session for it.
        // Real calibration weights (when present) keep the provider Ready in
        // linear mode; otherwise it is Unavailable.
        let inference_session = if is_stub_model {
            tracing::warn!(
                "Laya bundle at {} is a compact stub model (manifest_stub={}, bytes_stub={}); ONNX neural inference disabled",
                model_path.display(),
                stub_manifest,
                stub_bytes
            );
            None
        } else {
            let builder = crate::embed::shared_ort_environment()
                .and_then(|env| Session::builder(env).map_err(|e| anyhow!("{e}")));
            match builder {
                Err(e) => {
                    tracing::warn!("LayaOnnx failed to build ORT session: {e}");
                    None
                }
                Ok(mut b) => match b.commit_from_memory(&model_bytes) {
                    Ok(s) => {
                        let declared = laya_declared_input_shape(&s);
                        if let Err(reason) = validate_laya_model_shape(s.inputs().len(), declared) {
                            return Err(anyhow!(
                                "Laya bundle model.onnx at {} has unsupported input shape: {}",
                                model_path.display(),
                                reason
                            ));
                        }
                        Some(Arc::new(std::sync::Mutex::new(s)))
                    }
                    Err(e) => {
                        tracing::warn!(
                            "LayaOnnx failed to commit model from {}: {e}",
                            model_path.display()
                        );
                        None
                    }
                },
            }
        };

        let state = match (&inference_session, &calibration) {
            (Some(_), _) => crate::judgment::RuntimeState::Ready,
            // Calibrated linear mode: a real scoring path, but no opened graph.
            (None, Some(_)) => crate::judgment::RuntimeState::Degraded,
            (None, None) => crate::judgment::RuntimeState::Unavailable,
        };

        Ok(Self {
            tokenizer,
            inference_semaphore: semaphore,
            state,
            inference_session,
            temperature,
            model_version,
            calibration_tier,
            embedder_id,
            calibration,
            is_stub_model,
        })
    }

    /// Model version recorded in the bundle manifest.
    pub fn model_version(&self) -> &str {
        &self.model_version
    }

    /// Temperature recorded in the bundle manifest (defaults 1.0).
    pub fn temperature(&self) -> f32 {
        self.temperature
    }

    /// Calibration tier recorded in the bundle manifest.
    pub fn calibration_tier(&self) -> crate::judgment::CalibrationTier {
        self.calibration_tier
    }

    /// Embedder identity recorded in the bundle manifest.
    pub fn embedder_id(&self) -> &str {
        &self.embedder_id
    }

    /// True when model bytes/manifest are recognized as a compact stub.
    pub fn is_stub_model(&self) -> bool {
        self.is_stub_model
    }

    /// True when explicit linear calibration weights are loaded.
    pub fn has_calibration(&self) -> bool {
        self.calibration.is_some()
    }

    /// Whether this model may gate (block) a memory write, per the dedup
    /// policy: Gold tier + currently-active version + bare standalone add.
    /// A stub bundle never gates, with or without explicit calibration. A
    /// bundle with no live inference session (calibration-only) never gates
    /// either: calibration may score in shadow, but only an opened model is a
    /// validity-probed artifact that can block a write. Model bytes are
    /// verified against the external trust anchor at load, and the policy
    /// fields (`calibration_tier`, `model_version`) come from that anchor after
    /// the manifest is checked to agree; the manifest's optional
    /// `model_sha256` is checked for consistency with that anchor, never
    /// trusted on its own. Integrity does not substitute for the session
    /// probe, which is what proves the bytes are a usable graph.
    pub fn may_block(&self, active_version: Option<&str>, is_bare_standalone_add: bool) -> bool {
        if self.is_stub_model || self.inference_session.is_none() {
            return false;
        }
        crate::judgment::policy::model_may_block(
            self.calibration_tier,
            &self.model_version,
            active_version,
            is_bare_standalone_add,
        )
    }

    /// Probe the provider's runtime state. Does not attempt inference.
    pub fn state(&self) -> crate::judgment::RuntimeState {
        self.state
    }

    /// Get a reference to the inference session for use in judge_duplicates.
    /// Returns None if no session loaded (e.g., remote-model config).
    fn inference_session(&self) -> Option<&Arc<std::sync::Mutex<ort::session::Session>>> {
        self.inference_session.as_ref()
    }

    /// Validate a downloaded bundle before reporting a successful fetch.
    /// Load-equivalent: construct the real provider on the staged bundle so a
    /// bundle that cannot be loaded never swaps in. This parses manifest/model,
    /// verifies declared hashes/calibration, and opens the ONNX model for any
    /// non-stub bundle (a commit/load failure is rejected, not downgraded).
    fn validate_fetched_bundle(target_path: &Path, anchor: &LayaTrustAnchor) -> Result<()> {
        let provider = Self::load(target_path, Arc::new(Semaphore::new(1)), anchor)?;
        let state = provider.state();
        let usable = state == crate::judgment::RuntimeState::Ready
            || (state == crate::judgment::RuntimeState::Degraded && provider.has_calibration());
        if !usable {
            return Err(anyhow!(
                "Downloaded Laya bundle at {} is not load-usable (state={:?}, stub={}, calibration={})",
                target_path.display(),
                state,
                provider.is_stub_model(),
                provider.has_calibration()
            ));
        }
        // A non-stub bundle must yield a real inference session. load() logs
        // and degrades on ORT commit failure; reject that here so a broken
        // "real" model never replaces a working bundle.
        if !provider.is_stub_model() && provider.inference_session().is_none() {
            return Err(anyhow!(
                "Downloaded Laya bundle at {} has a non-stub model but no usable ONNX inference session",
                target_path.display()
            ));
        }
        Ok(())
    }

    fn bundle_parent(target: &Path) -> &Path {
        target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    }

    fn bundle_target_name(target: &Path) -> String {
        target
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "bundle".to_string())
    }

    fn swap_journal_path(parent: &Path, name: &str) -> PathBuf {
        parent.join(format!(".{name}.swap.json"))
    }

    fn orphan_list_path(parent: &Path, name: &str) -> PathBuf {
        parent.join(format!(".{name}.orphans.json"))
    }

    /// A journal/content name must be a single plain path component beneath the
    /// bundle parent. Reject absolute/traversing/multi-component values so a
    /// malformed journal cannot make recovery delete or link outside the bundle.
    fn is_safe_bundle_child_name(name: &str) -> bool {
        if name.is_empty() || name == "." || name == ".." {
            return false;
        }
        let mut comps = Path::new(name).components();
        matches!(comps.next(), Some(std::path::Component::Normal(_))) && comps.next().is_none()
    }

    /// True only for orphan/content names this code actually records for the
    /// given bundle target name. Prevents a malformed sidecar from deleting an
    /// unrelated sibling or the live bundle target.
    fn is_recorded_orphan_name(name: &str, bundle_name: &str) -> bool {
        Self::is_safe_bundle_child_name(name)
            && (name.starts_with(&format!(".{bundle_name}.content-"))
                || name == format!(".{bundle_name}.legacy")
                || name.starts_with(&format!(".{bundle_name}.legacy-")))
    }

    fn write_orphan_list(path: &Path, orphans: &[String]) {
        let Ok(text) = serde_json::to_string(orphans) else {
            return;
        };
        let tmp = path.with_extension(format!("json.tmp-{}", uuid::Uuid::new_v4()));
        match std::fs::write(&tmp, text) {
            Ok(()) => {
                if let Err(e) = std::fs::rename(&tmp, path) {
                    tracing::warn!(error = %e, path = %path.display(), "failed to atomically update Laya orphan sidecar");
                    let _ = std::fs::remove_file(&tmp);
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, path = %tmp.display(), "failed to write Laya orphan sidecar");
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }

    fn record_orphan(parent: &Path, name: &str, orphan: &str) {
        if !Self::is_recorded_orphan_name(orphan, name) {
            tracing::warn!(orphan = %orphan, bundle = %name, "refusing to record non-owned Laya orphan name");
            return;
        }
        let path = Self::orphan_list_path(parent, name);
        let mut orphans: Vec<String> = match std::fs::read_to_string(&path) {
            Ok(t) => match serde_json::from_str(&t) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(error = %e, path = %path.display(), "corrupt Laya orphan sidecar");
                    // Never drop the new orphan because the old list is
                    // unreadable: quarantine the corrupt bytes (kept for
                    // inspection) and start a fresh list with this entry.
                    if !Self::quarantine_cleanup_state(&path, name) {
                        return;
                    }
                    Vec::new()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "failed to read Laya orphan sidecar");
                return;
            }
        };
        if !orphans.iter().any(|o| o == orphan) {
            orphans.push(orphan.to_string());
            Self::write_orphan_list(&path, &orphans);
        }
    }

    /// Move unreadable cleanup state aside under a fresh name so it stops
    /// blocking every later fetch while its bytes stay available for manual
    /// inspection. Returns false when the file could not be moved.
    fn quarantine_cleanup_state(path: &Path, name: &str) -> bool {
        let quarantined =
            path.with_file_name(format!(".{name}.corrupt-{}.json", uuid::Uuid::new_v4()));
        match std::fs::rename(path, &quarantined) {
            Ok(()) => {
                tracing::warn!(
                    path = %path.display(),
                    quarantined = %quarantined.display(),
                    "quarantined corrupt Laya cleanup state for manual inspection"
                );
                true
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    path = %path.display(),
                    "failed to quarantine corrupt Laya cleanup state"
                );
                false
            }
        }
    }

    fn drain_orphans(parent: &Path, name: &str) {
        let path = Self::orphan_list_path(parent, name);
        let orphans: Vec<String> = match std::fs::read_to_string(&path) {
            Ok(t) => match serde_json::from_str(&t) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(error = %e, path = %path.display(), "corrupt Laya orphan sidecar; refusing to delete unknown entries");
                    let _ = Self::quarantine_cleanup_state(&path, name);
                    return;
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "failed to read Laya orphan sidecar");
                return;
            }
        };
        if orphans.is_empty() {
            let _ = std::fs::remove_file(path);
            return;
        }
        let target = parent.join(name);
        // Resolve the parent once: a deletion is only safe when every orphan
        // resolves inside it. Failing to resolve is not evidence of safety.
        let parent_real = match std::fs::canonicalize(parent) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(error = %e, parent = %parent.display(), "cannot resolve Laya bundle parent; keeping orphan sidecar");
                return;
            }
        };
        let target_real = std::fs::canonicalize(&target).ok();
        let mut remaining = Vec::new();
        for orphan in orphans {
            if !Self::is_recorded_orphan_name(&orphan, name) {
                tracing::warn!(orphan = %orphan, bundle = %name, "ignoring non-owned Laya orphan sidecar entry");
                continue;
            }
            let dir = parent.join(&orphan);
            if dir == target || dir == parent {
                tracing::warn!(orphan = %orphan, "refusing to delete live/parent bundle path from orphan sidecar");
                continue;
            }
            match std::fs::symlink_metadata(&dir) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    tracing::warn!(error = %e, orphan = %dir.display(), "cannot inspect orphaned Laya bundle directory; will retry");
                    remaining.push(orphan);
                    continue;
                }
                Ok(_) => {}
            }
            let dir_real = match std::fs::canonicalize(&dir) {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!(error = %e, orphan = %dir.display(), "cannot resolve orphaned Laya bundle directory; will retry");
                    remaining.push(orphan);
                    continue;
                }
            };
            if dir_real.strip_prefix(&parent_real).is_err() {
                tracing::warn!(orphan = %orphan, "refusing to delete orphan outside the bundle parent");
                continue;
            }
            if target_real.as_ref().is_some_and(|tr| dir_real == *tr) {
                tracing::warn!(orphan = %orphan, "refusing to delete target alias from orphan sidecar");
                continue;
            }
            if dir_real == parent_real {
                tracing::warn!(orphan = %orphan, "refusing to delete bundle parent alias from orphan sidecar");
                continue;
            }
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        orphan = %dir.display(),
                        "failed to remove orphaned Laya bundle directory; will retry"
                    );
                    remaining.push(orphan);
                }
            }
        }
        if remaining.is_empty() {
            let _ = std::fs::remove_file(path);
        } else {
            Self::write_orphan_list(&path, &remaining);
        }
    }

    fn write_swap_journal(parent: &Path, name: &str, journal: &SwapJournal) -> Result<()> {
        let tmp = parent.join(format!(".{name}.swap-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(&tmp, serde_json::to_string(journal)?)?;
        std::fs::rename(&tmp, Self::swap_journal_path(parent, name))?;
        Ok(())
    }

    /// Point `target` at a sibling content directory with one atomic symlink
    /// rename. Readers following `target` always see a complete bundle.
    /// Platform-aware: uses symlink_dir on Windows, symlink on Unix.
    fn point_target_to_content(parent: &Path, target: &Path, content_name: &str) -> Result<()> {
        if !Self::is_safe_bundle_child_name(content_name) {
            return Err(anyhow!(
                "Refusing to link bundle target to unsafe content name {:?}",
                content_name
            ));
        }
        let link = parent.join(format!(
            ".{}.link-{}",
            Self::bundle_target_name(target),
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_file(&link);
        #[cfg(target_os = "windows")]
        {
            std::os::windows::fs::symlink_dir(content_name, &link)
                .map_err(|e| anyhow!("Cannot create replacement bundle link on Windows: {e}"))?;
        }
        #[cfg(not(target_os = "windows"))]
        {
            std::os::unix::fs::symlink(content_name, &link)
                .map_err(|e| anyhow!("Cannot create replacement bundle link: {e}"))?;
        }
        std::fs::rename(&link, target).map_err(|e| {
            let _ = std::fs::remove_file(&link);
            anyhow!(
                "Cannot atomically replace bundle at {}: {e}",
                target.display()
            )
        })?;
        Ok(())
    }

    /// Build an error that names the preserved backup when restoring the
    /// installed bundle fails; never let a missing target look like success.
    fn restore_failure(
        target: &Path,
        backup: &Path,
        install_err: anyhow::Error,
        restore_err: Option<anyhow::Error>,
    ) -> anyhow::Error {
        let base = format!(
            "Cannot install staged bundle at {}: {install_err}",
            target.display()
        );
        match restore_err {
            None => anyhow!("{base}; legacy bundle restored from {}", backup.display()),
            Some(re) => anyhow!(
                "{base}; FAILED to restore legacy bundle from {}: {re}; backup preserved at {} for manual recovery",
                backup.display(),
                backup.display()
            ),
        }
    }

    /// Remove the previous content directory only once the target resolves to
    /// a complete bundle; then drop the journal. If the old directory cannot
    /// be removed, the journal stays and the orphan is recorded so a later
    /// fetch/load retries instead of leaking the directory forever.
    fn finish_swap_cleanup(parent: &Path, name: &str, old_content: Option<&str>) {
        let target = parent.join(name);
        Self::drain_orphans(parent, name);
        // Probe the real bundle layout: manifest and model live under the
        // target, not beside it. A complete target means the swap installed
        // successfully and the old content is unreferenced by the link.
        let target_is_complete =
            target.join("manifest.json").exists() && target.join("model.onnx").exists();
        // Keep the journal when the target is not a complete bundle: it is the
        // only record of the previous content a later recovery could restore.
        let mut cleanup_ok = target_is_complete;
        if target_is_complete {
            if let Some(old) = old_content.filter(|s| !s.is_empty()) {
                if !Self::is_safe_bundle_child_name(old) {
                    tracing::warn!(
                        old_content = %old,
                        "ignoring unsafe Laya swap journal old_content"
                    );
                    cleanup_ok = false;
                } else if !Self::is_recorded_orphan_name(old, name) {
                    // A safe name is not enough: the journal may only name
                    // content this bundle itself created, never a sibling.
                    tracing::warn!(
                        old_content = %old,
                        bundle = %name,
                        "ignoring Laya swap journal old_content not owned by this bundle"
                    );
                    cleanup_ok = false;
                } else {
                    let old_dir = parent.join(old);
                    // A malformed journal must never delete the live target (or
                    // the whole bundle parent), and a symlinked child must not
                    // escape the bundle parent.
                    let target_real = std::fs::canonicalize(&target).ok();
                    let old_real = std::fs::canonicalize(&old_dir).ok();
                    let parent_real = std::fs::canonicalize(parent).ok();
                    let old_present = std::fs::symlink_metadata(&old_dir).is_ok();
                    let escapes_parent = match (&old_real, &parent_real) {
                        (Some(or), Some(pr)) => or.strip_prefix(pr).is_err(),
                        // An existing path that cannot be resolved is not
                        // evidence of containment: refuse instead of deleting.
                        (None, Some(_)) if old_present => true,
                        _ => false,
                    };
                    if old_dir != target
                        && old_dir != parent
                        && !(old_real.is_some() && old_real == target_real)
                        && !(old_real.is_some() && old_real == parent_real)
                        && !escapes_parent
                    {
                        match std::fs::remove_dir_all(&old_dir) {
                            Ok(()) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(e) => {
                                tracing::warn!(
                                    error = %e,
                                    old_dir = %old_dir.display(),
                                    "failed to remove previous Laya bundle content; preserving cleanup state for retry"
                                );
                                Self::record_orphan(parent, name, old);
                                cleanup_ok = false;
                            }
                        }
                    }
                }
            }
        }
        if cleanup_ok {
            let _ = std::fs::remove_file(Self::swap_journal_path(parent, name));
        }
    }

    /// Validate a fully staged bundle, then swap it into `target`. Never
    /// touch the target until validation succeeds: a failed download must
    /// leave a usable installed bundle in place.
    fn install_validated_bundle(
        staging: &Path,
        target: &Path,
        anchor: &LayaTrustAnchor,
    ) -> Result<()> {
        Self::validate_fetched_bundle(staging, anchor)?;
        Self::swap_bundle_dirs(staging, target)
    }

    /// Replace the bundle by re-pointing a symlink, so `target` is never
    /// absent and a crash cannot strand an installed bundle. A legacy real
    /// directory is journaled before being set aside; the journal lets a
    /// later fetch or load finish or roll back the conversion.
    /// Fix for thread QUP: journal is written BEFORE the staging→content rename,
    /// and old_content always records the target's current name before it changes.
    fn swap_bundle_dirs(staging: &Path, target: &Path) -> Result<()> {
        let parent = Self::bundle_parent(target);
        let name = Self::bundle_target_name(target);
        Self::drain_orphans(parent, &name);
        let content_name = format!(".{name}.content-{}", uuid::Uuid::new_v4());
        let content = parent.join(&content_name);
        if !staging.is_dir() {
            return Err(anyhow!(
                "Cannot install staged bundle: staging dir {} is missing",
                staging.display()
            ));
        }
        // Capture old target identity BEFORE we move staging into place.
        // This ensures finish_swap_cleanup always has an accurate record,
        // preventing unrelated bundle data from being silently deleted.
        let old_target_name = std::fs::symlink_metadata(target)
            .ok()
            .and_then(|md| {
                if md.file_type().is_symlink() {
                    std::fs::read_link(target).ok().map(|p| {
                        p.file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default()
                    })
                } else if md.is_dir() {
                    Some(format!(".{name}.legacy"))
                } else {
                    None
                }
            })
            .unwrap_or_default();
        let journal = SwapJournal {
            version: 1,
            target_name: name.clone(),
            new_content: content_name.clone(),
            old_content: if old_target_name.is_empty() {
                None
            } else {
                Some(old_target_name)
            },
        };
        Self::write_swap_journal(parent, &name, &journal)?;
        std::fs::rename(staging, &content).map_err(|e| {
            let _ = std::fs::remove_file(Self::swap_journal_path(parent, &name));
            anyhow!("Cannot promote staged bundle to {}: {e}", content.display())
        })?;

        match std::fs::symlink_metadata(target) {
            Ok(md) if md.file_type().is_symlink() => {
                // Swap is one atomic rename; the old target stays readable
                // until the new link is in place, and a crash only leaks an
                // orphan content directory.
                if let Err(e) = Self::point_target_to_content(parent, target, &content_name) {
                    let _ = std::fs::remove_dir_all(&content);
                    let _ = std::fs::remove_file(Self::swap_journal_path(parent, &name));
                    return Err(e);
                }
                Self::finish_swap_cleanup(parent, &name, journal.old_content.as_deref());
                Ok(())
            }
            Ok(md) if md.is_dir() => {
                // Legacy layout: record the actual backup name before rename so
                // recovery removes the right directory and retains the journal on
                // cleanup failure.
                let backup_name = format!(".{name}.legacy-{}", uuid::Uuid::new_v4());
                let legacy_journal = SwapJournal {
                    version: 1,
                    target_name: name.clone(),
                    new_content: content_name.clone(),
                    old_content: Some(backup_name.clone()),
                };
                Self::write_swap_journal(parent, &name, &legacy_journal)?;
                let backup = parent.join(&backup_name);
                if let Err(e) = std::fs::rename(target, &backup) {
                    let _ = std::fs::remove_file(Self::swap_journal_path(parent, &name));
                    let _ = std::fs::remove_dir_all(&content);
                    return Err(anyhow!(
                        "Cannot set aside legacy bundle at {}: {e}",
                        target.display()
                    ));
                }
                if let Err(install_err) =
                    Self::point_target_to_content(parent, target, &content_name)
                {
                    let restore = std::fs::rename(&backup, target);
                    return Err(Self::restore_failure(
                        target,
                        &backup,
                        install_err,
                        restore.err().map(anyhow::Error::from),
                    ));
                }
                match std::fs::remove_dir_all(&backup) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            backup = %backup.display(),
                            "failed to remove legacy Laya bundle backup; preserving cleanup state for retry"
                        );
                        Self::record_orphan(parent, &name, &backup_name);
                        // Keep journal/orphan record for retry.
                        return Ok(());
                    }
                }
                let _ = std::fs::remove_file(Self::swap_journal_path(parent, &name));
                Ok(())
            }
            _ => {
                // No installed bundle: a single symlink creation.
                Self::point_target_to_content(parent, target, &content_name)?;
                Ok(())
            }
        }
    }

    /// Complete or roll back a swap interrupted by a process stop, so a
    /// reader never finds the configured bundle path missing.
    pub(crate) fn recover_interrupted_swap(target: &Path) -> Result<()> {
        let parent = Self::bundle_parent(target);
        let name = Self::bundle_target_name(target);
        Self::drain_orphans(parent, &name);
        let journal_path = Self::swap_journal_path(parent, &name);
        if !journal_path.exists() {
            return Ok(());
        }
        let text = match std::fs::read_to_string(&journal_path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                tracing::warn!(
                    path = %journal_path.display(),
                    error = %e,
                    "failed to read interrupted Laya swap journal"
                );
                return Err(anyhow::anyhow!(
                    "failed to read interrupted Laya swap journal {}: {e}",
                    journal_path.display()
                ));
            }
        };
        let journal: SwapJournal = match serde_json::from_str::<SwapJournal>(&text) {
            Ok(j) if j.version == 1 => j,
            _ => {
                // Quarantine instead of leaving it in place: an unreadable
                // journal would otherwise block every later fetch forever.
                Self::quarantine_cleanup_state(&journal_path, &name);
                return Ok(());
            }
        };
        if !Self::is_safe_bundle_child_name(&journal.new_content) {
            tracing::warn!(
                new_content = %journal.new_content,
                "ignoring interrupted Laya swap journal with unsafe new_content"
            );
            return Ok(());
        }
        if let Some(old) = journal.old_content.as_deref() {
            if !Self::is_safe_bundle_child_name(old) {
                tracing::warn!(
                    old_content = %old,
                    "ignoring interrupted Laya swap journal with unsafe old_content"
                );
                return Ok(());
            }
        }
        match std::fs::symlink_metadata(target) {
            Ok(md) if md.file_type().is_symlink() => {
                // A link resolving to a complete bundle means the swap
                // finished; only stale backup/journal cleanup remains.
                if target.join("manifest.json").exists() && target.join("model.onnx").exists() {
                    Self::finish_swap_cleanup(parent, &name, journal.old_content.as_deref());
                } else {
                    // Target link is not a complete bundle; keep journal for
                    // a later recovery attempt rather than deleting evidence.
                    tracing::warn!(
                        target = %target.display(),
                        "interrupted Laya swap left an incomplete target link; journal preserved"
                    );
                }
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let new = parent.join(&journal.new_content);
                let old = journal
                    .old_content
                    .as_ref()
                    .map(|o| parent.join(o))
                    .filter(|p| p.is_dir());
                if new.is_dir() {
                    Self::point_target_to_content(parent, target, &journal.new_content)?;
                    Self::finish_swap_cleanup(parent, &name, journal.old_content.as_deref());
                    Ok(())
                } else if let Some(old) = old {
                    let old_name = old
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    if !Self::is_safe_bundle_child_name(&old_name) {
                        return Err(anyhow!(
                            "Interrupted bundle swap at {} has unsafe old content name (journal {})",
                            target.display(),
                            journal_path.display()
                        ));
                    }
                    Self::point_target_to_content(parent, target, &old_name)?;
                    Self::finish_swap_cleanup(parent, &name, None);
                    Ok(())
                } else {
                    Err(anyhow!(
                        "Interrupted bundle swap at {} has no recoverable content (journal {})",
                        target.display(),
                        journal_path.display()
                    ))
                }
            }
            _ => {
                // A legacy real directory is still usable; drop stale journal.
                let _ = std::fs::remove_file(&journal_path);
                Ok(())
            }
        }
    }

    /// Blocking half of `fetch_model`. One exclusive lock per target covers
    /// the entire download-validate-swap sequence so concurrent fetches can
    /// neither interleave files nor replace each other's result.
    fn fetch_model_blocking(model_id: &str, target: &Path, anchor: &LayaTrustAnchor) -> Result<()> {
        let parent = Self::bundle_parent(target);
        std::fs::create_dir_all(parent)?;
        let name = Self::bundle_target_name(target);
        use fs2::FileExt;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(parent.join(format!(".{name}.fetch.lock")))?;
        lock.lock_exclusive()?;
        let result = (|| {
            Self::recover_interrupted_swap(target)?;
            let staging = parent.join(format!(".{name}.staging-{}", uuid::Uuid::new_v4()));
            let _ = std::fs::remove_dir_all(&staging);
            std::fs::create_dir_all(&staging)?;
            // Reuse the installed bundle's pins if present, so a fetch stays
            // deterministic instead of falling back to a remote default.
            let registry = target.join("registry.json");
            if registry.exists() {
                std::fs::copy(&registry, staging.join("registry.json"))?;
            }
            let fetched = crate::model_downloader::fetch_from_registry(model_id, &staging);
            match fetched.and_then(|_| Self::install_validated_bundle(&staging, target, anchor)) {
                Ok(()) => Ok(()),
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&staging);
                    Err(e)
                }
            }
        })();
        let _ = lock.unlock();
        result
    }

    /// Fetch a pinned Laya model bundle by model identifier. Downloads into
    /// an isolated staging directory, validates the complete bundle against
    /// the compiled-in shipped trust anchor, and only then atomically replaces
    /// the target. Failed or invalid fetches never replace a usable installed
    /// bundle.
    ///
    /// This convenience path is shipped-anchor-only. The `laya` CLI loads
    /// operator config and calls [`Self::fetch_model_with_anchor`] with the
    /// configured anchor; callers that need a non-shipped/operator anchor must
    /// use `fetch_model_with_anchor` directly.
    #[allow(dead_code)] // Public convenience API; CLI uses fetch_model_with_anchor with operator config.
    pub async fn fetch_model(model_id: &str, target_dir: &str) -> Result<()> {
        Self::fetch_model_with_anchor(model_id, target_dir, &LayaTrustAnchor::default()).await
    }

    /// Fetch and validate against an explicit external trust anchor pinned by
    /// the operator (custom models, non-shipped bundles, tests).
    pub async fn fetch_model_with_anchor(
        model_id: &str,
        target_dir: &str,
        anchor: &LayaTrustAnchor,
    ) -> Result<()> {
        let target_path = PathBuf::from(target_dir);
        // Build the success line before moving both values into the blocking
        // closure; the downloader must own them for the whole fetch.
        let success = format!(
            "Laya model '{}' fetched and verified to '{}'",
            model_id,
            target_path.display()
        );
        let model_id = model_id.to_string();
        let anchor = anchor.clone();
        tokio::task::spawn_blocking(move || {
            Self::fetch_model_blocking(&model_id, &target_path, &anchor)
        })
        .await??;
        println!("{success}");
        Ok(())
    }
}

#[async_trait]
impl JudgmentProvider for LayaOnnxProvider {
    /// Judge whether a new memory is a duplicate of existing ones.
    /// Returns actual duplicate judgments using ONNX inference when available.
    async fn judge_duplicates(
        &self,
        new_memory: &MemoryPayload,
        candidates: &[SearchResult],
    ) -> Result<Vec<DuplicateJudgment>> {
        if candidates.is_empty() {
            return Ok(Vec::new());
        }

        // Fail-closed: Ready requires a real session; Degraded is allowed only
        // for an explicit calibration (linear scoring), never for fabricated
        // judgments.
        let state = self.state();
        let usable = state == crate::judgment::RuntimeState::Ready
            || (state == crate::judgment::RuntimeState::Degraded && self.calibration.is_some());
        if !usable || (self.inference_session().is_none() && self.calibration.is_none()) {
            anyhow::bail!("Laya inference unavailable (model not loaded and no calibration)");
        }
        // Bound concurrent inference: owned semaphore permit.
        let permit = self
            .inference_semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| anyhow::anyhow!("Laya inference semaphore closed: {e}"))?;

        // Gating comes from the dedup policy: a Gold-calibrated model may gate
        // a bare standalone add only when it is the currently-promoted
        // version. Shadow (non-promoted) verdicts record alongside without
        // gating the write, and the reason string says which mode produced it.
        let inline_extraction = new_memory
            .metadata
            .get("extracted_from")
            .and_then(|v| v.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false);
        let active_version = crate::laya::read_active_version();
        let gating = self.may_block(active_version.as_deref(), !inline_extraction);
        let verdict_mode = if gating { "gating" } else { "shadow" };
        let model_meta = format!(
            "; schema={}; model_version={}; embedder_id={}; calibration_tier={:?}; mode={}; stub_model={}",
            LAYA_PAIR_FEATURE_SCHEMA_V1,
            self.model_version(),
            self.embedder_id(),
            self.calibration_tier(),
            verdict_mode,
            self.is_stub_model(),
        );

        let new_memory = new_memory.clone();
        let candidates_vec: Vec<SearchResult> = candidates.to_vec();
        let session_arc = self.inference_session.clone();
        let calibration = self.calibration.clone();
        let is_stub_model = self.is_stub_model;
        let temperature = self.temperature;
        let tokenizer = self.tokenizer.clone();

        // Defense-in-depth: a serving provider must never run inference on a
        // model whose declared input width is unsupported/missing. load() and
        // ensure_ready() validate this, but judge_duplicates must not silently
        // normalize a concrete unsupported width to the default path.
        if let Some(session_arc_check) = &session_arc {
            let session = session_arc_check.lock().unwrap_or_else(|e| e.into_inner());
            let declared = laya_declared_input_shape(&session);
            validate_laya_model_shape(session.inputs().len(), declared)
                .map_err(|reason| anyhow!("Laya model input shape is unsupported: {reason}"))?;
        }

        let judgments = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            // Resolve the real input name/width once: no hardcoded 2.
            let session_input: Option<(String, usize)> = session_arc.as_ref().map(|s| {
                let session = s.lock().unwrap_or_else(|e| e.into_inner());
                (
                    session
                        .inputs()
                        .first()
                        .map(|i| i.name().to_string())
                        .unwrap_or_else(|| "input".to_string()),
                    laya_input_width(&session),
                )
            });
            let mut judgments = Vec::new();
            for candidate in candidates_vec {
                let features = compute_pair_features(&new_memory, &candidate, tokenizer.as_deref());
                let fallback_logit = ((features[0] * 0.35)
                    + (features[1] * 0.25)
                    + (features[2] * 0.20)
                    + (features[3] * 0.10)
                    + (features[4] * 0.05)
                    + (features[5] * 0.05)
                    - 0.5)
                    * 6.0;
                let mut decided: Option<(f32, &'static str, f32)> = None;
                if let Some((input_name, width)) = session_input.as_ref() {
                    if !is_stub_model {
                        // Prefer the width the session actually declares; retry
                        // the other supported width so legacy [1,2] graphs keep
                        // working without inspecting brittle ValueType fields.
                        let widths: [usize; 2] = if *width == 2 { [2, 6] } else { [6, 2] };
                        let session_ref = session_arc
                            .as_ref()
                            .expect("session_input implies a session");
                        let mut session = session_ref.lock().unwrap_or_else(|e| e.into_inner());
                        for w in widths {
                            let feature_vec: Vec<f32> = if w == 2 {
                                vec![features[1], features[0]]
                            } else {
                                features.to_vec()
                            };
                            let arr = match ndarray::Array2::from_shape_vec((1, w), feature_vec) {
                                Ok(a) => a,
                                Err(_) => continue,
                            };
                            let value = match ort::value::Value::from_array(arr) {
                                Ok(v) => v,
                                Err(_) => continue,
                            };
                            match session.run(ort::inputs![input_name.as_str() => value]) {
                                Ok(outputs) => {
                                    let logit =
                                        outputs.iter().next().and_then(
                                            |(_name, value)| match value.try_extract_tensor::<f32>()
                                            {
                                                Ok((_, data)) => laya_logit_from_tensor(data),
                                                Err(_) => None,
                                            },
                                        );
                                    if let Some(logit) = logit {
                                        decided =
                                            Some((logit, "laya-onnx-model-logit", temperature));
                                        break;
                                    }
                                }
                                Err(_) => continue,
                            }
                        }
                    }
                }
                if decided.is_none() {
                    if let Some(cal) = calibration.as_ref() {
                        let logit = cal.bias
                            + features
                                .iter()
                                .zip(cal.weights.iter())
                                .map(|(x, w)| x * w)
                                .sum::<f32>();
                        decided = Some((logit, "laya-linear-calibrated", cal.temperature));
                    } else {
                        decided = Some((
                            fallback_logit,
                            "laya-onnx-token-overlap-fallback",
                            temperature,
                        ));
                    }
                }
                let (logit, reason, effective_temperature) = decided.unwrap_or((
                    fallback_logit,
                    "laya-onnx-token-overlap-fallback",
                    temperature,
                ));
                let similarity =
                    temperature_scaled_sigmoid(logit, effective_temperature).clamp(0.0, 1.0);
                judgments.push(DuplicateJudgment {
                    existing_memory_id: candidate.id.clone(),
                    confidence: similarity,
                    reason: Some(format!("{}{}", reason, model_meta)),
                });
            }
            judgments
        })
        .await
        .map_err(|e| anyhow::anyhow!("Laya inference task panicked: {e}"))?;

        Ok(judgments)
    }

    /// Health check - verify the provider is operational.
    /// Health is neural readiness: only an opened ONNX session (Ready) is
    /// healthy. A Degraded provider may still score linearly, but reporting it
    /// healthy would hide that no graph was probed.
    async fn health_check(&self) -> Result<bool> {
        let is_healthy = self.state() == crate::judgment::RuntimeState::Ready
            && self.inference_session().is_some();
        // Model identity is part of the health record: a green health
        // check for the wrong bundle is an operator-visible failure.
        tracing::debug!(
            provider = self.name(),
            model_version = self.model_version(),
            embedder_id = self.embedder_id(),
            calibration_tier = ?self.calibration_tier(),
            temperature = self.temperature(),
            is_stub_model = self.is_stub_model(),
            has_calibration = self.has_calibration(),
            ready = is_healthy,
            "laya-onnx provider health"
        );
        Ok(is_healthy)
    }

    /// Provider name for logging/metrics.
    fn name(&self) -> &str {
        "laya-onnx"
    }

    fn pair_feature_tokenizer(&self) -> Option<Arc<Tokenizer>> {
        self.tokenizer.clone()
    }
}

/// Computes the dedup logit from ONNX output tensor values:
/// `[neg_logit, pos_logit]` => `pos - neg`; `[logit]` => logit;
/// empty, non-finite, or unsupported shapes => `None` (caller must fall back).
fn laya_logit_from_tensor(values: &[f32]) -> Option<f32> {
    let logit = match values {
        [neg, pos] => pos - neg,
        [logit] => *logit,
        _ => return None,
    };
    logit.is_finite().then_some(logit)
}

/// Temperature-scaled sigmoid confidence derived from a model logit.
fn temperature_scaled_sigmoid(logit: f32, temperature: f32) -> f32 {
    if !logit.is_finite() {
        return 0.5;
    }
    let temp = if temperature.is_finite() && temperature > 0.0 {
        temperature
    } else {
        1.0
    };
    1.0 / (1.0 + (-logit / temp).exp())
}

/// Canonical 6-feature pairwise schema shared with training via `crate::laya`.
pub use crate::laya::LAYA_PAIR_FEATURE_SCHEMA_V1;

fn normalize_token(s: &str) -> String {
    s.chars()
        .flat_map(|c| c.to_lowercase())
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
        .collect()
}

fn unigram_token_set(
    content: &str,
    tokenizer: Option<&Tokenizer>,
) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    if let Some(tok) = tokenizer {
        // A supplied bundle tokenizer is the sole tokenization authority: a
        // failed or empty encoding yields no tokens, never a whitespace
        // fallback that would disagree with the recorded feature vector.
        let Ok(enc) = tok.encode(content, false) else {
            return out;
        };
        for t in enc.get_tokens() {
            let n = normalize_token(
                t.trim_start_matches("##")
                    .trim_start_matches('Ġ')
                    .trim_start_matches('▁'),
            );
            if !n.is_empty() {
                out.insert(n);
            }
        }
        return out;
    }
    for w in content.split_whitespace() {
        let n = normalize_token(w);
        if !n.is_empty() {
            out.insert(n);
        }
    }
    out
}

fn char_shingles(s: &str, n: usize) -> std::collections::HashSet<String> {
    let chars: Vec<char> = s.chars().flat_map(|c| c.to_lowercase()).collect();
    if chars.is_empty() {
        return std::collections::HashSet::new();
    }
    if chars.len() < n {
        return [chars.into_iter().collect::<String>()]
            .into_iter()
            .collect();
    }
    chars
        .windows(n)
        .map(|w| w.iter().copied().collect::<String>())
        .collect()
}

fn jaccard_sets<T: std::hash::Hash + Eq>(
    a: &std::collections::HashSet<T>,
    b: &std::collections::HashSet<T>,
) -> f32 {
    let union = a.union(b).count();
    if union == 0 {
        0.0
    } else {
        a.intersection(b).count() as f32 / union as f32
    }
}

fn structural_match_score(new_memory: &MemoryPayload, candidate: &SearchResult) -> f32 {
    let new_type = new_memory.memory_type.trim();
    let cand_type = candidate.payload.memory_type.trim();
    let same_type = !new_type.is_empty() && new_type == cand_type;
    let new_domain = crate::domain::domain_keys(&new_memory.metadata);
    let cand_domain = crate::domain::domain_keys(&candidate.payload.metadata);
    let shared_domain = new_domain.iter().any(|k| cand_domain.contains(k));
    let new_loc = new_memory.location.trim();
    let cand_loc = candidate.payload.location.trim();
    let shared_loc = !new_loc.is_empty() && new_loc == cand_loc;
    if same_type && (shared_domain || shared_loc) {
        1.0
    } else if same_type {
        0.5
    } else {
        0.0
    }
}

/// The 6-feature pairwise vector (`laya_pair_v1`) for one candidate pair.
pub fn compute_pair_features(
    new_memory: &MemoryPayload,
    candidate: &SearchResult,
    tokenizer: Option<&Tokenizer>,
) -> [f32; 6] {
    let new_content = &new_memory.content;
    let cand_content = &candidate.payload.content;
    let safe_score = if candidate.score.is_finite() {
        candidate.score
    } else {
        1.0
    };
    let vector_similarity = (1.0 - safe_score.clamp(0.0, 1.0)).clamp(0.0, 1.0);

    let new_tokens = unigram_token_set(new_content, tokenizer);
    let cand_tokens = unigram_token_set(cand_content, tokenizer);
    let unigram_jaccard = jaccard_sets(&new_tokens, &cand_tokens);

    let new_tri = char_shingles(new_content, 3);
    let cand_tri = char_shingles(cand_content, 3);
    let char_trigram_jaccard = jaccard_sets(&new_tri, &cand_tri);

    let intersection = new_tokens.intersection(&cand_tokens).count();
    let token_containment = if new_tokens.is_empty() {
        0.0
    } else {
        intersection as f32 / new_tokens.len() as f32
    };

    let new_len = new_content.chars().count();
    let cand_len = cand_content.chars().count();
    let length_ratio = if new_len.max(cand_len) == 0 {
        1.0
    } else {
        (new_len.min(cand_len) as f32) / (new_len.max(cand_len) as f32)
    };

    let structural_match = structural_match_score(new_memory, candidate);
    [
        vector_similarity,
        unigram_jaccard,
        char_trigram_jaccard,
        token_containment.clamp(0.0, 1.0),
        length_ratio.clamp(0.0, 1.0),
        structural_match,
    ]
}

/// Concrete last-dimension width of a session's first input when it is 2 or 6;
/// defaults to 6 (current schema) for symbolic/unknown shapes.
pub fn laya_input_width(session: &Session) -> usize {
    session
        .inputs()
        .first()
        .and_then(|i| i.dtype().tensor_shape())
        .and_then(|shape| shape.last().copied())
        .and_then(|d| usize::try_from(d).ok())
        .filter(|w| *w == 2 || *w == 6)
        .unwrap_or(6)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::laya::{builtin_onnx_model_bytes, LAYA_PAIR_FEATURE_NAMES};

    /// Write the explicit whitespace tokenizer a bundle must carry now that
    /// `load()` fails closed on an absent tokenizer.json.
    fn write_minimal_tokenizer(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("tokenizer.json"),
            serde_json::to_vec(&crate::laya::minimal_whitespace_tokenizer_json()).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn laya_logit_extraction_computes_different_confidences_for_different_slices() {
        let conf = |slice: &[f32]| {
            laya_logit_from_tensor(slice).map(|logit| temperature_scaled_sigmoid(logit, 1.0))
        };
        // [neg, pos] => pos - neg = 5.0 => high confidence
        let high = conf(&[-2.0, 3.0]);
        // [neg, pos] flipped => pos - neg = -5.0 => low confidence
        let low = conf(&[3.0, -2.0]);
        assert_eq!(high, Some(1.0 / (1.0 + (-5.0_f32).exp())));
        assert_eq!(low, Some(1.0 / (1.0 + 5.0_f32.exp())));
        assert_ne!(
            high, low,
            "different tensor slices must yield different confidences"
        );
        // Single-element tensor: the logit is used directly.
        assert_eq!(conf(&[0.0]), Some(0.5));
        // Empty tensor or unsupported shape: extraction fails => caller falls back.
        assert_eq!(conf(&[]), None);
        assert_eq!(conf(&[1.0, 2.0, 3.0]), None);
    }

    #[tokio::test]
    async fn laya_does_not_return_fake_confidence() {
        // load may fail on missing bundle; if it succeeds, judge must not fake 0.75
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        // Create a minimal bundle dir with manifest
        let dir = std::env::temp_dir().join("ns-laya-bundle");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = serde_json::json!({"embedder_id": "laya", "model_version": "v1"});
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        // Place a model.onnx file so the judge enters the inference branch
        std::fs::write(dir.join("model.onnx"), b"fake").unwrap();
        if let Ok(p) = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir)) {
            // With a present model and non-empty candidates, must error (not fake 0.75).
            let mem = MemoryPayload {
                content: String::new(),
                user_id: String::new(),
                memory_type: String::new(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: serde_json::Value::Null,
            };
            let cand = SearchResult {
                id: "c1".to_string(),
                score: 1.0,
                payload: mem.clone(),
                evidence: None,
            };
            let res = p.judge_duplicates(&mem, &[cand]).await;
            {
                // With gliner feature, session fails on fake model, so error expected
                assert!(res.is_err() || res.unwrap().is_empty());
            }
            // candidates empty -> Ok(empty)
            let res2 = p.judge_duplicates(&mem, &[]).await;
            assert!(res2.unwrap().is_empty());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn laya_health_check_reflects_session() {
        {
            let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
            let dir = std::env::temp_dir().join("ns-laya-health-check");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            write_minimal_tokenizer(&dir);
            let manifest = serde_json::json!({"embedder_id": "laya", "model_version": "v1"});
            std::fs::write(
                dir.join("manifest.json"),
                serde_json::to_string(&manifest).unwrap(),
            )
            .unwrap();
            // Place model.onnx file
            std::fs::write(dir.join("model.onnx"), b"fake").unwrap();
            // With fake model, session creation will fail -> health_check false
            let p = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir))
                .expect("bundle with manifest and model loads");
            assert!(!p.health_check().await.unwrap());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn laya_provider_state_unavailable_with_fake_model() {
        {
            let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
            let dir = std::env::temp_dir().join("ns-laya-ready");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            write_minimal_tokenizer(&dir);
            let manifest = serde_json::json!({"embedder_id": "laya", "model_version": "v1"});
            std::fs::write(
                dir.join("manifest.json"),
                serde_json::to_string(&manifest).unwrap(),
            )
            .unwrap();
            std::fs::write(dir.join("model.onnx"), b"fake").unwrap();
            let p = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir))
                .expect("bundle with manifest and model loads");
            assert_eq!(p.state(), RuntimeState::Unavailable); // fake model fails session creation
                                                              // Manifest fields must be stored, not discarded.
            assert_eq!(p.model_version(), "v1");
            assert_eq!(p.embedder_id(), "laya");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn laya_load_rejects_unversioned_manifest() {
        for (label, manifest) in [
            ("noversion", serde_json::json!({"embedder_id": "laya"})),
            (
                "blankversion",
                serde_json::json!({"embedder_id": "laya", "model_version": "   "}),
            ),
        ] {
            let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
            let dir =
                std::env::temp_dir().join(format!("ns-laya-{label}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("manifest.json"),
                serde_json::to_string(&manifest).unwrap(),
            )
            .unwrap();
            std::fs::write(dir.join("model.onnx"), b"fake").unwrap();
            let res = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir));
            assert!(
                res.is_err(),
                "manifest {manifest} must be refused, not served under a fabricated version"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn laya_load_uses_declared_bundle_version() {
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let dir = std::env::temp_dir().join(format!("ns-laya-bundlever-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let manifest =
            serde_json::json!({"embedder_id": "laya", "bundle_version": "0.4.14-bridge"});
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("model.onnx"), b"fake").unwrap();
        std::fs::write(
            dir.join("tokenizer.json"),
            serde_json::to_vec(&crate::laya::minimal_whitespace_tokenizer_json()).unwrap(),
        )
        .unwrap();
        let p = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir))
            .expect("bundle with declared bundle_version loads");
        assert_eq!(
            p.model_version(),
            "0.4.14-bridge",
            "serving must report the manifest's declared bundle_version, not a fabricated one"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P1: a real width-3 ONNX artifact must not load as a Ready serving provider.
    #[tokio::test]
    async fn laya_load_rejects_real_width3_artifact() {
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let dir = std::env::temp_dir().join(format!("ns-laya-width3-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_minimal_tokenizer(&dir);
        let manifest = serde_json::json!({"embedder_id": "laya", "model_version": "v-width3"});
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.join("model.onnx"),
            crate::laya::build_linear_onnx(&[1.0, 2.0, 3.0], 0.0),
        )
        .unwrap();
        let res = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir));
        assert!(
            res.is_err(),
            "width-3 model must not load as a serving provider"
        );
        let msg = res.err().unwrap().to_string();
        assert!(msg.contains("input width 3"), "must name bad width: {msg}");
        assert!(
            msg.contains("not a supported Laya feature width"),
            "must explain rejection: {msg}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn laya_reports_promoted_candidate_identity() {
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let dir = std::env::temp_dir().join(format!("ns-laya-promoted-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_minimal_tokenizer(&dir);
        // Promotion records `model_version` as active; a different declared
        // bundle_version must not leave the promoted bundle shadow-only.
        let model = crate::laya::build_calibrated_linear_onnx(&[1.0; 6], 0.0);
        let manifest = serde_json::json!({
            "embedder_id": "laya",
            "bundle_version": "0.4.14-bridge",
            "model_version": "candidate-7",
            "model_sha256": sha256_hex(&model),
            "calibration_tier": "GoldShipped"
        });
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("model.onnx"), &model).unwrap();
        let p = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir))
            .expect("promoted bundle loads");
        assert_eq!(p.model_version(), "candidate-7");
        assert!(p.may_block(Some("candidate-7"), true));
        assert!(!p.may_block(Some("0.4.14-bridge"), true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_validation_refuses_unversioned_bundle() {
        let dir = std::env::temp_dir().join(format!("ns-laya-fetch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("model.onnx"), b"fake").unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            r#"{"embedder_id":"laya", "version":"   "}"#,
        )
        .unwrap();
        let err = LayaOnnxProvider::validate_fetched_bundle(&dir, &fixture_anchor(&dir))
            .expect_err("unversioned download must be refused before success is reported");
        let msg = format!("{err}");
        assert!(
            msg.contains("model_version") || msg.contains("version") || msg.contains("non-empty"),
            "unexpected error: {msg}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_validation_accepts_versioned_bundle() {
        let dir = std::env::temp_dir().join(format!("ns-laya-fetch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_minimal_tokenizer(&dir);
        std::fs::write(
            dir.join("model.onnx"),
            crate::laya::build_calibrated_linear_onnx(&[1.0; 6], 0.0),
        )
        .unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            r#"{"embedder_id":"laya", "version":"v1"}"#,
        )
        .unwrap();
        assert!(LayaOnnxProvider::validate_fetched_bundle(&dir, &fixture_anchor(&dir)).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_validation_matches_loadable_set_for_embedder_identity() {
        // validate_fetched_bundle is load-equivalent: a bundle load() refuses
        // must not be fetchable, and the same bundle with the missing identity
        // restored must be. This pins the fetchable set to the loadable set.
        let dir = std::env::temp_dir().join(format!("ns-laya-fetch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_minimal_tokenizer(&dir);
        std::fs::write(
            dir.join("model.onnx"),
            crate::laya::build_calibrated_linear_onnx(&[1.0; 6], 0.0),
        )
        .unwrap();
        std::fs::write(dir.join("manifest.json"), r#"{"version":"v1"}"#).unwrap();
        let err = LayaOnnxProvider::validate_fetched_bundle(&dir, &fixture_anchor(&dir))
            .expect_err("bundle without embedder identity must not be fetchable");
        assert!(
            format!("{err}").contains("embedder_id"),
            "unexpected error: {err}"
        );
        std::fs::write(
            dir.join("manifest.json"),
            r#"{"embedder_id":"laya","version":"v1"}"#,
        )
        .unwrap();
        assert!(
            LayaOnnxProvider::validate_fetched_bundle(&dir, &fixture_anchor(&dir)).is_ok(),
            "bundle load() accepts must be fetchable"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_validation_rejects_fake_nonstub_model_before_swap() {
        // A model that is not stub-sized but is not a loadable ONNX graph must
        // be rejected by load-equivalent validation (S4): parsing/constructing
        // the provider happens before any swap/destructive step.
        let dir = std::env::temp_dir().join(format!("ns-laya-fetch-fake-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_minimal_tokenizer(&dir);
        // >256 bytes, no stub marker => treated as a real (non-stub) model.
        std::fs::write(dir.join("model.onnx"), vec![b'X'; 512]).unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            r#"{"embedder_id":"laya", "version":"v1"}"#,
        )
        .unwrap();
        let err = LayaOnnxProvider::validate_fetched_bundle(&dir, &fixture_anchor(&dir))
            .expect_err("non-loadable model must be rejected before swap");
        let msg = format!("{err}");
        assert!(
            msg.contains("not load-usable") && msg.contains("Unavailable"),
            "unexpected error: {msg}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_validated_bundle_rejects_fake_model_without_touching_target() {
        let root =
            std::env::temp_dir().join(format!("ns-laya-install-fake-{}", uuid::Uuid::new_v4()));
        let target = root.join("bundle");
        let staging = root.join("staging");
        let backup = root.join("bundle-backup");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        write_minimal_tokenizer(&staging);
        // Existing installed bundle sentinel.
        std::fs::write(target.join("sentinel.txt"), b"keep").unwrap();
        std::fs::write(
            target.join("manifest.json"),
            r#"{"embedder_id":"laya","version":"old"}"#,
        )
        .unwrap();
        std::fs::write(target.join("model.onnx"), b"old").unwrap();
        // Staged bundle looks structurally plausible but model is not loadable.
        std::fs::write(
            staging.join("manifest.json"),
            r#"{"embedder_id":"laya","version":"new"}"#,
        )
        .unwrap();
        std::fs::write(staging.join("model.onnx"), vec![b'Y'; 512]).unwrap();
        let err = LayaOnnxProvider::install_validated_bundle(
            &staging,
            &target,
            &fixture_anchor(&staging),
        )
        .expect_err("broken staged model must not swap in");
        assert!(
            format!("{err}").contains("not load-usable"),
            "unexpected error: {err}"
        );
        // Target must remain intact; no destructive swap/cleanup happened.
        assert_eq!(std::fs::read(target.join("sentinel.txt")).unwrap(), b"keep");
        assert_eq!(
            std::fs::read_to_string(target.join("manifest.json")).unwrap(),
            r#"{"embedder_id":"laya","version":"old"}"#
        );
        // Staging still exists (not consumed by a swap).
        assert!(staging.join("model.onnx").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fetch_validation_rejects_non_string_calibration_sha_when_file_missing() {
        let dir = std::env::temp_dir().join(format!(
            "ns-laya-validate-cal-nonstr-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        write_minimal_tokenizer(&dir);
        std::fs::write(dir.join("model.onnx"), b"fake").unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::json!({
                "embedder_id":"laya",
                "model_version":"v1",
                "calibration_sha256": {"bad": "type"}
            })
            .to_string(),
        )
        .unwrap();
        let err = LayaOnnxProvider::validate_fetched_bundle(&dir, &fixture_anchor(&dir))
            .expect_err(
                "non-string calibration_sha256 with missing calibration.json must be rejected",
            );
        assert!(
            format!("{err}").contains("calibration.json is missing"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_validation_rejects_non_string_model_sha256() {
        let dir = std::env::temp_dir().join(format!(
            "ns-laya-validate-modelsha-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        write_minimal_tokenizer(&dir);
        std::fs::write(
            dir.join("model.onnx"),
            crate::laya::build_calibrated_linear_onnx(&[1.0; 6], 0.0),
        )
        .unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::json!({
                "embedder_id":"laya",
                "model_version":"v1",
                "model_sha256": 12345
            })
            .to_string(),
        )
        .unwrap();
        let err = LayaOnnxProvider::validate_fetched_bundle(&dir, &fixture_anchor(&dir))
            .expect_err("non-string model_sha256 must be rejected");
        assert!(format!("{err}").contains("model_sha256"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_validation_rejects_invalid_manifest_temperature_before_install() {
        let dir = std::env::temp_dir().join(format!(
            "ns-laya-validate-bad-temp-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        write_minimal_tokenizer(&dir);
        std::fs::write(dir.join("model.onnx"), b"fake").unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::json!({
                "embedder_id":"laya",
                "model_version":"v1",
                "temperature":"hot"
            })
            .to_string(),
        )
        .unwrap();
        let err = LayaOnnxProvider::validate_fetched_bundle(&dir, &fixture_anchor(&dir))
            .expect_err("invalid manifest temperature must be rejected before install");
        assert!(
            format!("{err}").contains("Manifest temperature invalid"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Build a local `.tar.gz` bundle plus registry so fetch tests never
    /// touch the network. The archive always carries manifest + model.onnx.
    #[cfg(unix)]
    #[test]
    fn finish_swap_cleanup_preserves_journal_and_records_orphan_on_remove_failure() {
        let root = std::env::temp_dir().join(format!("ns-laya-s8-{}", uuid::Uuid::new_v4()));
        let parent = root.join("bundles");
        let name = "bundle";
        let target = parent.join(name);
        let old = ".bundle.content-old";
        let old_dir = parent.join(old);
        std::fs::create_dir_all(&target).unwrap();
        // Make target look complete so cleanup is eligible.
        std::fs::write(target.join("manifest.json"), "{}").unwrap();
        std::fs::write(target.join("model.onnx"), "ok").unwrap();
        // A regular file at the old content path makes remove_dir_all fail
        // with NotADirectory for every uid; chmod-based injection does not
        // stop a privileged process.
        std::fs::write(&old_dir, "stuck").unwrap();
        let journal = SwapJournal {
            version: 1,
            target_name: name.to_string(),
            new_content: ".bundle.content-new".to_string(),
            old_content: Some(old.to_string()),
        };
        std::fs::write(
            LayaOnnxProvider::swap_journal_path(&parent, name),
            serde_json::to_string(&journal).unwrap(),
        )
        .unwrap();

        LayaOnnxProvider::finish_swap_cleanup(&parent, name, Some(old));

        // Journal must be preserved for retry.
        assert!(
            LayaOnnxProvider::swap_journal_path(&parent, name).exists(),
            "journal must be preserved on cleanup failure"
        );
        // Orphan must be recorded.
        let orphans: Vec<String> = serde_json::from_str(
            &std::fs::read_to_string(LayaOnnxProvider::orphan_list_path(&parent, name)).unwrap(),
        )
        .unwrap();
        assert!(
            orphans.iter().any(|o| o == old),
            "old content must be recorded as orphan"
        );
        // The undeletable content itself is left for the retry.
        assert!(old_dir.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn drain_orphans_ignores_malformed_sidecar_and_preserves_live_target() {
        let root = std::env::temp_dir().join(format!("ns-laya-orphan-{}", uuid::Uuid::new_v4()));
        let parent = root.join("bundles");
        let target = parent.join("bundle");
        let sibling = parent.join("sibling");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(target.join("manifest.json"), "{}").unwrap();
        std::fs::write(target.join("model.onnx"), "ok").unwrap();
        std::fs::write(sibling.join("keep.txt"), "keep").unwrap();
        // Hostile/malformed sidecar tries to delete live target and sibling.
        std::fs::write(
            parent.join(".bundle.orphans.json"),
            r#"["bundle","sibling","../oops",".bundle.legacy-../../etc"]"#,
        )
        .unwrap();
        LayaOnnxProvider::drain_orphans(&parent, "bundle");
        assert!(
            target.join("manifest.json").exists(),
            "live target must survive"
        );
        assert!(
            target.join("model.onnx").exists(),
            "live target model must survive"
        );
        assert!(
            sibling.join("keep.txt").exists(),
            "sibling dir must survive"
        );
        // Corrupt sidecar must not cause deletion either, and is quarantined
        // so it cannot block cleanup forever.
        std::fs::write(parent.join(".bundle.orphans.json"), "{not json").unwrap();
        LayaOnnxProvider::drain_orphans(&parent, "bundle");
        assert!(target.join("manifest.json").exists());
        assert!(
            !parent.join(".bundle.orphans.json").exists(),
            "corrupt sidecar must be moved aside"
        );
        let quarantined = quarantined_cleanup_files(&parent, "bundle");
        assert_eq!(quarantined.len(), 1);
        assert_eq!(
            std::fs::read_to_string(&quarantined[0]).unwrap(),
            "{not json"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn drain_orphans_refuses_entries_escaping_the_bundle_parent() {
        let root = std::env::temp_dir().join(format!("ns-laya-orphan-{}", uuid::Uuid::new_v4()));
        let parent = root.join("bundles");
        let target = parent.join("bundle");
        let outside = root.join("outside");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep.txt"), "keep").unwrap();
        std::fs::write(target.join("manifest.json"), "{}").unwrap();
        std::fs::write(target.join("model.onnx"), "ok").unwrap();
        // An owned-looking name that is a symlink out of the parent must not
        // be followed and deleted.
        let escape = parent.join(".bundle.content-escape");
        std::os::unix::fs::symlink(&outside, &escape).unwrap();
        std::fs::write(
            parent.join(".bundle.orphans.json"),
            serde_json::json!([".bundle.content-escape"]).to_string(),
        )
        .unwrap();
        LayaOnnxProvider::drain_orphans(&parent, "bundle");
        assert!(
            outside.join("keep.txt").exists(),
            "orphan escaping the bundle parent must survive"
        );
        assert!(escape.exists(), "the symlink itself must be left in place");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn record_orphan_quarantines_corrupt_sidecar_and_keeps_new_entry() {
        let root = std::env::temp_dir().join(format!("ns-laya-orphan-{}", uuid::Uuid::new_v4()));
        let parent = root.join("bundles");
        std::fs::create_dir_all(&parent).unwrap();
        let sidecar = LayaOnnxProvider::orphan_list_path(&parent, "bundle");
        std::fs::write(&sidecar, "{not json").unwrap();
        LayaOnnxProvider::record_orphan(&parent, "bundle", ".bundle.content-new");
        let orphans: Vec<String> =
            serde_json::from_str(&std::fs::read_to_string(&sidecar).unwrap()).unwrap();
        assert_eq!(orphans, vec![".bundle.content-new".to_string()]);
        let quarantined = quarantined_cleanup_files(&parent, "bundle");
        assert_eq!(quarantined.len(), 1);
        assert_eq!(
            std::fs::read_to_string(&quarantined[0]).unwrap(),
            "{not json"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finish_swap_cleanup_refuses_old_content_it_does_not_own() {
        let root = std::env::temp_dir().join(format!("ns-laya-s8-{}", uuid::Uuid::new_v4()));
        let parent = root.join("bundles");
        let name = "bundle";
        let target = parent.join(name);
        let sibling = parent.join("sibling");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(target.join("manifest.json"), "{}").unwrap();
        std::fs::write(target.join("model.onnx"), "ok").unwrap();
        std::fs::write(sibling.join("keep.txt"), "keep").unwrap();
        // Journal names a safe single component that this bundle never made.
        std::fs::write(
            LayaOnnxProvider::swap_journal_path(&parent, name),
            serde_json::json!({
                "version": 1,
                "target_name": name,
                "new_content": ".bundle.content-new",
                "old_content": "sibling"
            })
            .to_string(),
        )
        .unwrap();
        LayaOnnxProvider::finish_swap_cleanup(&parent, name, Some("sibling"));
        assert!(
            sibling.join("keep.txt").exists(),
            "unowned sibling must never be deleted"
        );
        assert!(
            LayaOnnxProvider::swap_journal_path(&parent, name).exists(),
            "journal must be kept when its content is not owned"
        );
        assert!(
            !LayaOnnxProvider::orphan_list_path(&parent, name).exists(),
            "unowned content must not be recorded as an orphan"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn local_registry_with_bundle(root: &Path, manifest: &str) {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use sha2::{Digest, Sha256};
        use tar::Builder;
        let model_bytes = crate::laya::build_calibrated_linear_onnx(&[1.0; 6], 0.0);
        let mut manifest_value: serde_json::Value = serde_json::from_str(manifest).unwrap();
        if let Some(obj) = manifest_value.as_object_mut() {
            obj.insert(
                "model_sha256".to_string(),
                serde_json::Value::String(hex::encode(Sha256::digest(&model_bytes))),
            );
        }
        let manifest = manifest_value.to_string();
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = Builder::new(&mut encoder);
            for (name, bytes) in [
                ("manifest.json", manifest.as_bytes().to_vec()),
                ("model.onnx", model_bytes.clone()),
                (
                    "tokenizer.json",
                    serde_json::to_vec(&crate::laya::minimal_whitespace_tokenizer_json()).unwrap(),
                ),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(bytes.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder
                    .append_data(&mut header, name, bytes.as_slice())
                    .unwrap();
            }
            builder.finish().unwrap();
        }
        let archive = encoder.finish().unwrap();
        let archive_path = root.join("bundle.tar.gz");
        std::fs::write(&archive_path, &archive).unwrap();
        let hash = hex::encode(Sha256::digest(&archive));
        let registry = serde_json::json!({
            "version": "test",
            "models": [{
                "name": "laya-test",
                "url": format!("file://{}", archive_path.display()),
                "sha256": hash,
                "path": "model.onnx",
                "files": ["manifest.json", "model.onnx", "tokenizer.json"]
            }]
        });
        std::fs::write(root.join("registry.json"), registry.to_string()).unwrap();
    }

    fn staging_leftovers(root: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(root)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains("staging"))
            })
            .collect()
    }

    fn fetched_model_anchor(
        model_version: &str,
        calibration_tier: CalibrationTier,
    ) -> LayaTrustAnchor {
        let model = crate::laya::build_calibrated_linear_onnx(&[1.0; 6], 0.0);
        LayaTrustAnchor {
            model_sha256: sha256_hex(&model),
            calibration_sha256: None,
            temperature: DEFAULT_LAYA_TEMPERATURE,
            model_version: model_version.to_string(),
            calibration_tier,
        }
    }

    #[tokio::test]
    async fn invalid_fetch_preserves_installed_bundle() {
        let root = std::env::temp_dir().join(format!("ns-fetch-safe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        // Download declares no usable version: staging validation must fail.
        local_registry_with_bundle(&root, r#"{"embedder_id":"laya","version":"   "}"#);
        let target = root.join("bundle");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(
            target.join("manifest.json"),
            r#"{"embedder_id":"laya","model_version":"installed-v1"}"#,
        )
        .unwrap();
        std::fs::write(target.join("model.onnx"), b"installed-model").unwrap();
        std::fs::copy(root.join("registry.json"), target.join("registry.json")).unwrap();

        assert!(LayaOnnxProvider::fetch_model_with_anchor(
            "laya-test",
            target.to_str().unwrap(),
            &fetched_model_anchor("new-v2", CalibrationTier::Gold)
        )
        .await
        .is_err());
        let manifest = std::fs::read_to_string(target.join("manifest.json")).unwrap();
        assert!(
            manifest.contains("installed-v1"),
            "a failed fetch must not replace the usable bundle: {manifest}"
        );
        assert_eq!(
            std::fs::read(target.join("model.onnx")).unwrap(),
            b"installed-model"
        );
        assert!(staging_leftovers(&root).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Whether this Windows account may not create symlinks (error 1314), which
    /// the bundle swap needs. Says so past the test harness's output capture.
    fn symlinks_refused(test: &str) -> bool {
        #[cfg(windows)]
        {
            use std::io::Write as _;
            let dir = tempfile::tempdir().unwrap();
            let refused = std::os::windows::fs::symlink_dir("target", dir.path().join("link"))
                .is_err_and(|e| e.raw_os_error() == Some(1314));
            if refused {
                let _ = writeln!(
                    std::io::stderr(),
                    "SKIPPED {test}: this account may not create symlinks; turn on Windows Developer Mode to run it"
                );
            }
            refused
        }
        #[cfg(not(windows))]
        {
            let _ = test;
            false
        }
    }

    #[tokio::test]
    async fn valid_fetch_replaces_installed_bundle() {
        if symlinks_refused("valid_fetch_replaces_installed_bundle") {
            return;
        }
        let root = std::env::temp_dir().join(format!("ns-fetch-swap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        local_registry_with_bundle(
            &root,
            r#"{"embedder_id":"laya","model_version":"new-v2","calibration_tier":"GoldShipped"}"#,
        );
        let target = root.join("bundle");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(
            target.join("manifest.json"),
            r#"{"embedder_id":"laya","model_version":"installed-v1"}"#,
        )
        .unwrap();
        std::fs::copy(root.join("registry.json"), target.join("registry.json")).unwrap();

        LayaOnnxProvider::fetch_model_with_anchor(
            "laya-test",
            target.to_str().unwrap(),
            &fetched_model_anchor("new-v2", CalibrationTier::Gold),
        )
        .await
        .expect("valid downloaded bundle installs");
        let manifest = std::fs::read_to_string(target.join("manifest.json")).unwrap();
        assert!(manifest.contains("new-v2"));
        // A successful fetch must install a usable bundle, not just a new
        // manifest: the downloaded model bytes have to be present and loadable.
        assert_eq!(
            std::fs::read(target.join("model.onnx")).unwrap(),
            crate::laya::build_calibrated_linear_onnx(&[1.0; 6], 0.0)
        );
        assert!(
            std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink(),
            "a validated fetch installs through a symlink so target never disappears"
        );
        LayaOnnxProvider::load(
            &target,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &fixture_anchor(&target),
        )
        .expect("installed bundle must be loadable");
        assert!(staging_leftovers(&root).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn invalid_fetch_missing_embedder_preserves_installed_bundle() {
        let root = std::env::temp_dir().join(format!("ns-fetch-embedder-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        local_registry_with_bundle(&root, r#"{"model_version":"new-v2"}"#);
        let target = root.join("bundle");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(
            target.join("manifest.json"),
            r#"{"embedder_id":"laya","model_version":"installed-v1"}"#,
        )
        .unwrap();
        std::fs::write(target.join("model.onnx"), b"installed-model").unwrap();
        std::fs::copy(root.join("registry.json"), target.join("registry.json")).unwrap();

        assert!(LayaOnnxProvider::fetch_model_with_anchor(
            "laya-test",
            target.to_str().unwrap(),
            &fetched_model_anchor("new-v2", CalibrationTier::ProxyInternal)
        )
        .await
        .is_err());
        assert!(std::fs::read_to_string(target.join("manifest.json"))
            .unwrap()
            .contains("installed-v1"));
        assert_eq!(
            std::fs::read(target.join("model.onnx")).unwrap(),
            b"installed-model"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn recover_interrupted_swap_quarantines_corrupt_journal() {
        let root =
            std::env::temp_dir().join(format!("ns-laya-corrupt-journal-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("bundle");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("manifest.json"), "{}").unwrap();
        std::fs::write(target.join("model.onnx"), "ok").unwrap();
        let journal = root.join(".bundle.swap.json");
        std::fs::write(&journal, "{not json").unwrap();
        LayaOnnxProvider::recover_interrupted_swap(&target).unwrap();
        assert!(
            !journal.exists(),
            "corrupt journal must stop blocking later fetches"
        );
        let quarantined = quarantined_cleanup_files(&root, "bundle");
        assert_eq!(
            quarantined.len(),
            1,
            "corrupt journal must be preserved once"
        );
        assert_eq!(
            std::fs::read_to_string(&quarantined[0]).unwrap(),
            "{not json",
            "quarantine must keep the original bytes for inspection"
        );
        assert!(
            target.join("manifest.json").exists(),
            "target must remain intact"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn interrupted_legacy_swap_recovers_installed_bundle() {
        if symlinks_refused("interrupted_legacy_swap_recovers_installed_bundle") {
            return;
        }
        let root = std::env::temp_dir().join(format!("ns-swap-recovery-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("bundle");
        // Simulate a crash after the legacy target was set aside but before
        // the symlink was installed: journal present, target absent, new
        // content fully validated.
        std::fs::create_dir_all(root.join(".bundle.content-recovered")).unwrap();
        std::fs::write(
            root.join(".bundle.content-recovered/manifest.json"),
            r#"{"embedder_id":"laya","model_version":"new-v2"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join(".bundle.content-recovered/model.onnx"),
            b"new-model",
        )
        .unwrap();
        std::fs::write(
            root.join(".bundle.swap.json"),
            serde_json::json!({
                "version": 1,
                "target_name": "bundle",
                "new_content": ".bundle.content-recovered",
                "old_content": ".bundle.legacy-old"
            })
            .to_string(),
        )
        .unwrap();

        LayaOnnxProvider::recover_interrupted_swap(&target).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join("manifest.json")).unwrap(),
            r#"{"embedder_id":"laya","model_version":"new-v2"}"#
        );
        assert_eq!(
            std::fs::read(target.join("model.onnx")).unwrap(),
            b"new-model"
        );
        assert!(!root.join(".bundle.swap.json").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn interrupted_symlink_swap_cleanup_removes_old_content() {
        if symlinks_refused("interrupted_symlink_swap_cleanup_removes_old_content") {
            return;
        }
        // Crash after the target was re-pointed at the new content but before
        // the old content and journal were cleaned up. Recovery must find the
        // complete bundle through the target (not a sibling manifest path) and
        // remove the replaced content.
        let root =
            std::env::temp_dir().join(format!("ns-swap-link-recovery-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("bundle");
        let old = root.join(".bundle.content-old");
        let new = root.join(".bundle.content-new");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("stale-marker"), b"old").unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(
            new.join("manifest.json"),
            r#"{"embedder_id":"laya","model_version":"new-v2"}"#,
        )
        .unwrap();
        std::fs::write(new.join("model.onnx"), b"new-model").unwrap();
        LayaOnnxProvider::point_target_to_content(&root, &target, ".bundle.content-new").unwrap();
        std::fs::write(
            root.join(".bundle.swap.json"),
            serde_json::json!({
                "version": 1,
                "target_name": "bundle",
                "new_content": ".bundle.content-new",
                "old_content": ".bundle.content-old"
            })
            .to_string(),
        )
        .unwrap();

        LayaOnnxProvider::recover_interrupted_swap(&target).unwrap();
        assert!(
            !old.exists(),
            "recovered swap must remove the replaced content directory"
        );
        assert!(!root.join(".bundle.swap.json").exists());
        assert_eq!(
            std::fs::read(target.join("model.onnx")).unwrap(),
            b"new-model"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn recover_interrupted_swap_rejects_traversing_old_content() {
        if symlinks_refused("recover_interrupted_swap_rejects_traversing_old_content") {
            return;
        }
        let root = std::env::temp_dir().join(format!("ns-swap-traversal-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let parent = root.join("bundles");
        std::fs::create_dir_all(&parent).unwrap();
        let target = parent.join("bundle");
        let new = parent.join(".bundle.content-new");
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(
            new.join("manifest.json"),
            r#"{"embedder_id":"laya","model_version":"v2"}"#,
        )
        .unwrap();
        std::fs::write(new.join("model.onnx"), b"new-model").unwrap();
        LayaOnnxProvider::point_target_to_content(&parent, &target, ".bundle.content-new").unwrap();
        let victim = root.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("keep.txt"), b"keep").unwrap();
        std::fs::write(
            parent.join(".bundle.swap.json"),
            serde_json::json!({
                "version": 1,
                "target_name": "bundle",
                "new_content": ".bundle.content-new",
                "old_content": "../victim"
            })
            .to_string(),
        )
        .unwrap();

        LayaOnnxProvider::recover_interrupted_swap(&target).unwrap();
        assert!(
            victim.exists(),
            "traversing old_content must not delete outside directories"
        );
        assert!(victim.join("keep.txt").exists());
        assert!(parent.join(".bundle.swap.json").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn recover_interrupted_swap_rejects_absolute_old_content() {
        if symlinks_refused("recover_interrupted_swap_rejects_absolute_old_content") {
            return;
        }
        let root = std::env::temp_dir().join(format!("ns-swap-abs-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let parent = root.join("bundles");
        std::fs::create_dir_all(&parent).unwrap();
        let target = parent.join("bundle");
        let new = parent.join(".bundle.content-new");
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(
            new.join("manifest.json"),
            r#"{"embedder_id":"laya","model_version":"v2"}"#,
        )
        .unwrap();
        std::fs::write(new.join("model.onnx"), b"new-model").unwrap();
        LayaOnnxProvider::point_target_to_content(&parent, &target, ".bundle.content-new").unwrap();
        let victim = root.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(
            parent.join(".bundle.swap.json"),
            serde_json::json!({
                "version": 1,
                "target_name": "bundle",
                "new_content": ".bundle.content-new",
                "old_content": victim.to_string_lossy().to_string()
            })
            .to_string(),
        )
        .unwrap();

        LayaOnnxProvider::recover_interrupted_swap(&target).unwrap();
        assert!(
            victim.exists(),
            "absolute old_content must not delete outside directories"
        );
        assert!(parent.join(".bundle.swap.json").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn recover_interrupted_swap_errors_when_journal_is_unreadable() {
        let root = std::env::temp_dir().join(format!("ns-swap-dir-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&root);
        let parent = root.join("bundles");
        std::fs::create_dir_all(parent.join(".bundle.swap.json")).unwrap();
        let target = parent.join("bundle");
        let err = LayaOnnxProvider::recover_interrupted_swap(&target)
            .expect_err("unreadable swap journal must return Err");
        assert!(
            err.to_string().to_lowercase().contains("journal"),
            "unexpected error: {err}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// chmod-based failure injection is a no-op for a privileged process
    /// (root or CAP_DAC_OVERRIDE). Probe on a throwaway tree so a test asserts
    /// the behavior actually reachable here instead of assuming enforcement.
    #[cfg(unix)]
    fn chmod_injection_is_enforced() -> bool {
        use std::os::unix::fs::PermissionsExt;
        let probe =
            std::env::temp_dir().join(format!("ns-laya-perm-probe-{}", uuid::Uuid::new_v4()));
        let inner = probe.join("inner");
        let enforced = std::fs::create_dir_all(&inner).is_ok()
            && std::fs::write(inner.join("stuck.txt"), b"stuck").is_ok()
            && std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o555)).is_ok()
            && std::fs::remove_dir_all(&probe).is_err();
        let _ = std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::remove_dir_all(&probe);
        enforced
    }

    #[cfg(unix)]
    #[test]
    fn legacy_swap_bundle_dirs_records_actual_uuid_backup_on_cleanup_failure() {
        use std::os::unix::fs::PermissionsExt;
        // Regression (S9): swap_bundle_dirs must record the actual UUID backup
        // name before rename; on cleanup failure the journal/orphan must point at
        // that real backup, not a fixed ".bundle.legacy" name.
        let enforced = chmod_injection_is_enforced();
        let root =
            std::env::temp_dir().join(format!("ns-swap-legacy-uuid-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("bundle");
        let staging = root.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(
            staging.join("manifest.json"),
            r#"{"embedder_id":"laya","model_version":"v2"}"#,
        )
        .unwrap();
        std::fs::write(staging.join("model.onnx"), b"new-model").unwrap();
        // Legacy real-directory target with an undeletable child so backup
        // removal fails after swap_bundle_dirs re-points the target.
        std::fs::create_dir_all(target.join("nested")).unwrap();
        std::fs::write(
            target.join("manifest.json"),
            r#"{"embedder_id":"laya","model_version":"v1"}"#,
        )
        .unwrap();
        std::fs::write(target.join("model.onnx"), b"old-model").unwrap();
        std::fs::write(target.join("nested/stuck.txt"), b"stuck").unwrap();
        std::fs::set_permissions(
            target.join("nested"),
            std::fs::Permissions::from_mode(0o555),
        )
        .unwrap();

        // Drives swap_bundle_dirs (not just recovery): this is the discriminating path.
        LayaOnnxProvider::swap_bundle_dirs(&staging, &target).unwrap();

        // New bundle is installed.
        assert_eq!(
            std::fs::read(target.join("model.onnx")).unwrap(),
            b"new-model"
        );
        let journal_path = root.join(".bundle.swap.json");
        let orphan_path = root.join(".bundle.orphans.json");
        if !enforced {
            // A privileged process ignores the permission bits, so cleanup
            // cannot be made to fail; assert the success path instead of
            // pretending to cover the failure path.
            assert!(
                !journal_path.exists(),
                "journal must be dropped after successful cleanup"
            );
            assert!(
                !orphan_path.exists(),
                "no orphan must be recorded after successful cleanup"
            );
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        // Cleanup failed, so journal/orphan must be preserved.
        assert!(
            journal_path.exists(),
            "journal must be preserved when legacy backup cleanup fails"
        );
        let journal: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&journal_path).unwrap()).unwrap();
        let old_content = journal
            .get("old_content")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        assert!(
            old_content.starts_with(".bundle.legacy-"),
            "journal must record actual UUID legacy backup name, got {old_content}"
        );
        assert_ne!(
            old_content, ".bundle.legacy",
            "must not use fixed legacy name"
        );
        assert!(
            orphan_path.exists(),
            "orphan sidecar must be recorded on cleanup failure"
        );
        let orphans: Vec<String> =
            serde_json::from_str(&std::fs::read_to_string(&orphan_path).unwrap()).unwrap();
        assert!(
            orphans.iter().any(|o| o == old_content),
            "orphan sidecar must contain actual backup name"
        );

        // Make backup removable for temp cleanup.
        let backup = root.join(old_content);
        if backup.exists() {
            let _ = std::fs::set_permissions(
                backup.join("nested"),
                std::fs::Permissions::from_mode(0o755),
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_staging_never_removes_installed_bundle() {
        let root = std::env::temp_dir().join(format!("ns-swap-safe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("bundle");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("model.onnx"), b"installed-model").unwrap();
        assert!(LayaOnnxProvider::swap_bundle_dirs(&root.join("absent"), &target).is_err());
        assert_eq!(
            std::fs::read(target.join("model.onnx")).unwrap(),
            b"installed-model"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_restore_names_preserved_backup() {
        let target = PathBuf::from("/tmp/ns-bundle/bundle");
        let backup = PathBuf::from("/tmp/ns-bundle/.bundle.legacy-old");
        let err = LayaOnnxProvider::restore_failure(
            &target,
            &backup,
            anyhow!("install failed"),
            Some(anyhow!("restore failed")),
        );
        let msg = format!("{err:?}");
        assert!(msg.contains("install failed"));
        assert!(msg.contains("restore failed"));
        assert!(msg.contains(".bundle.legacy-old"));
        assert!(msg.contains("manual recovery"));
    }

    #[tokio::test]
    async fn concurrent_fetches_to_one_target_do_not_interleave() {
        if symlinks_refused("concurrent_fetches_to_one_target_do_not_interleave") {
            return;
        }
        let root = std::env::temp_dir().join(format!("ns-fetch-parallel-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        local_registry_with_bundle(
            &root,
            r#"{"embedder_id":"laya","model_version":"new-v2","calibration_tier":"GoldShipped"}"#,
        );
        let target = root.join("bundle");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::copy(root.join("registry.json"), target.join("registry.json")).unwrap();
        let target_str = target.to_str().unwrap().to_string();
        let anchor = fetched_model_anchor("new-v2", CalibrationTier::Gold);

        let (first, second) = tokio::join!(
            LayaOnnxProvider::fetch_model_with_anchor("laya-test", &target_str, &anchor),
            LayaOnnxProvider::fetch_model_with_anchor("laya-test", &target_str, &anchor)
        );
        assert!(first.is_ok() && second.is_ok());
        let manifest = std::fs::read_to_string(target.join("manifest.json")).unwrap();
        assert!(manifest.contains("new-v2"));
        assert!(staging_leftovers(&root).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn laya_may_block_follows_policy() {
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let dir = std::env::temp_dir().join("ns-laya-may-block");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_minimal_tokenizer(&dir);
        let model = crate::laya::build_calibrated_linear_onnx(&[1.0; 6], 0.0);
        let manifest = serde_json::json!({
            "embedder_id": "laya",
            "model_version": "v1",
            "model_sha256": sha256_hex(&model),
            "calibration_tier": "GoldShipped"
        });
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("model.onnx"), &model).unwrap();
        let p = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir)).expect("bundle loads");
        assert_eq!(p.calibration_tier(), crate::judgment::CalibrationTier::Gold);
        // Gold + active + bare standalone add -> may block.
        assert!(p.may_block(Some("v1"), true));
        // Not the active version (shadow) -> may not block.
        assert!(!p.may_block(Some("v0"), true));
        // Inline task extraction -> never model-blocks.
        assert!(!p.may_block(Some("v1"), false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(bytes))
    }

    /// Files the cleanup code moved aside as unreadable, newest naming scheme.
    fn quarantined_cleanup_files(parent: &Path, name: &str) -> Vec<PathBuf> {
        let prefix = format!(".{name}.corrupt-");
        std::fs::read_dir(parent)
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".json"))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Attach an explicit calibration hash to a fixture manifest. Nothing
    /// injects it implicitly: a fixture that forgets to declare the hash must
    /// behave exactly like a producer that forgot it (F-P2-4).
    fn manifest_with_calibration(
        mut manifest: serde_json::Value,
        calibration: &serde_json::Value,
    ) -> serde_json::Value {
        let cal_bytes = serde_json::to_vec(calibration).unwrap();
        manifest["calibration_sha256"] = serde_json::Value::String(sha256_hex(&cal_bytes));
        manifest
    }

    fn test_bundle(
        dir: &Path,
        manifest: serde_json::Value,
        model: &[u8],
        calibration: Option<serde_json::Value>,
    ) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("model.onnx"), model).unwrap();
        if let Some(c) = calibration {
            let cal_bytes = serde_json::to_vec(&c).unwrap();
            std::fs::write(dir.join("calibration.json"), cal_bytes).unwrap();
        }
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        // A valid tokenizer is written by default; tests that exercise
        // tokenizer failure modes overwrite or remove this file.
        write_wordlevel_tokenizer(dir);
    }

    /// Minimal WordLevel tokenizer: whitespace split, one known word, `<unk>`
    /// for everything else, so its token set is observably different from the
    /// whitespace fallback.
    fn write_wordlevel_tokenizer(dir: &Path) {
        let tokenizer = serde_json::json!({
            "version": "1.0",
            "truncation": null,
            "padding": null,
            "added_tokens": [],
            "normalizer": null,
            "pre_tokenizer": {"type": "Whitespace"},
            "post_processor": null,
            "decoder": null,
            "model": {
                "type": "WordLevel",
                "vocab": {"alpha": 0, "<unk>": 1},
                "unk_token": "<unk>"
            }
        });
        std::fs::write(
            dir.join("tokenizer.json"),
            serde_json::to_vec(&tokenizer).unwrap(),
        )
        .unwrap();
    }

    fn payload(content: &str, memory_type: &str, domain: Option<&str>) -> MemoryPayload {
        MemoryPayload {
            content: content.to_string(),
            user_id: "u".to_string(),
            memory_type: memory_type.to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: match domain {
                Some(d) => serde_json::json!({ "domain": [d] }),
                None => serde_json::json!({}),
            },
        }
    }

    fn result(id: &str, score: f32, p: &MemoryPayload) -> SearchResult {
        SearchResult {
            id: id.to_string(),
            score,
            payload: p.clone(),
            evidence: None,
        }
    }

    #[test]
    fn is_stub_onnx_bytes_uses_graph_structure_not_size_or_marker() {
        assert!(is_stub_onnx_bytes(&[]), "empty bytes are not a graph");
        assert!(
            is_stub_onnx_bytes(&[0u8; 100]),
            "zero bytes are not a graph"
        );
        assert!(
            is_stub_onnx_bytes(&[0xABu8; 1024]),
            "random bytes are not a graph"
        );
        assert!(
            is_stub_onnx_bytes(&builtin_onnx_model_bytes()),
            "legacy compact stub must be rejected"
        );

        // Removing the marker substring must not smuggle the legacy stub past
        // validation; the graph itself is structurally invalid.
        let mut stripped = builtin_onnx_model_bytes();
        let marker = b"builtin-graph";
        let pos = stripped
            .windows(marker.len())
            .position(|w| w == marker)
            .expect("legacy stub carries the marker");
        stripped[pos..pos + marker.len()].copy_from_slice(b"xxxxxxxxxxxxx");
        assert!(!stripped.windows(marker.len()).any(|w| w == marker));
        assert!(
            is_stub_onnx_bytes(&stripped),
            "marker-stripped legacy stub must still be rejected"
        );

        // A small real ONNX graph without the marker is accepted: detection is
        // structural, not size- or substring-based.
        let small = crate::laya::build_calibrated_linear_onnx(&[1.0; 6], 0.0);
        assert!(!small.windows(marker.len()).any(|w| w == marker));
        assert!(
            !is_stub_onnx_bytes(&small),
            "small real ONNX graph must be accepted"
        );

        // The shipped exported graph has no schema metadata; validation still
        // accepts it while rejecting the compact stub.
        let shipped = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/artifacts/laya-bundle/model.onnx"
        ))
        .expect("shipped model artifact");
        assert!(
            !is_stub_onnx_bytes(&shipped),
            "shipped ONNX graph must pass structural validation"
        );
    }

    #[test]
    fn is_stub_manifest_detects_flag_and_note() {
        assert!(is_stub_manifest(&serde_json::json!({"is_stub": true})));
        assert!(is_stub_manifest(&serde_json::json!({
            "onnx_export": {"note": "Compact stub used for bundle structure validation."}
        })));
        assert!(!is_stub_manifest(&serde_json::json!({
            "embedder_id": "laya", "model_version": "v1"
        })));
    }

    #[test]
    fn load_calibration_refuses_wrong_typed_fields_and_accepts_nested() {
        let weights = || serde_json::json!([0.1, 0.2, 0.3, 0.4, 0.5, 0.6]);
        let load = |v: serde_json::Value| -> Result<Option<CalibrationLoad>> {
            let bytes = serde_json::to_vec(&v).unwrap();
            load_calibration_from_bytes(Some(&bytes))
        };

        // Absent temperature takes the documented default; the schema and
        // feature-name contract fields are mandatory.
        let cal = load(serde_json::json!({
            "weights": weights(),
            "bias": 0.0,
            "feature_schema": LAYA_PAIR_FEATURE_SCHEMA_V1,
            "feature_names": LAYA_PAIR_FEATURE_NAMES,
        }))
        .expect("absent temperature uses the default")
        .expect("calibration present");
        assert_eq!(cal.cal.temperature, 1.0);
        assert_eq!(cal.cal.feature_schema, "laya_pair_v1");
        assert!(!cal.temperature_explicit);

        let mut base = serde_json::Map::new();
        base.insert("weights".to_string(), weights());
        base.insert("bias".to_string(), serde_json::json!(0.0));
        base.insert("temperature".to_string(), serde_json::json!(1.0));
        base.insert(
            "feature_schema".to_string(),
            serde_json::json!(LAYA_PAIR_FEATURE_SCHEMA_V1),
        );
        base.insert(
            "feature_names".to_string(),
            serde_json::json!(LAYA_PAIR_FEATURE_NAMES),
        );

        // Table-driven across every calibration field, in both the flat and
        // nested `linear` object layouts.
        let cases: Vec<(&str, &str, serde_json::Value)> = vec![
            (
                "weights string",
                "weights",
                serde_json::json!("not-an-array"),
            ),
            (
                "weight element string",
                "weights",
                serde_json::json!([0.1, "bad", 0.3, 0.4, 0.5, 0.6]),
            ),
            (
                "weights wrong width",
                "weights",
                serde_json::json!([1.0, 2.0]),
            ),
            (
                "weight out of range",
                "weights",
                serde_json::json!([1001.0, 0.2, 0.3, 0.4, 0.5, 0.6]),
            ),
            ("bias string", "bias", serde_json::json!("0.0")),
            ("bias out of range", "bias", serde_json::json!(1001.0)),
            (
                "temperature string",
                "temperature",
                serde_json::json!("1.0"),
            ),
            ("temperature zero", "temperature", serde_json::json!(0.0)),
            (
                "temperature out of range",
                "temperature",
                serde_json::json!(101.0),
            ),
            ("schema number", "feature_schema", serde_json::json!(3)),
            (
                "schema unknown string",
                "feature_schema",
                serde_json::json!("other"),
            ),
            (
                "feature_names string",
                "feature_names",
                serde_json::json!("not-an-array"),
            ),
            (
                "feature_names wrong list",
                "feature_names",
                serde_json::json!(["wrong"]),
            ),
            (
                "feature_names element number",
                "feature_names",
                serde_json::json!([
                    "vector_similarity",
                    2,
                    "char_trigram_jaccard",
                    "token_containment",
                    "length_ratio",
                    "structural_match"
                ]),
            ),
        ];
        for (label, field, bad) in &cases {
            for nested in [false, true] {
                let mut doc = base.clone();
                doc.insert((*field).to_string(), bad.clone());
                let value = if nested {
                    let mut outer = serde_json::Map::new();
                    outer.insert("linear".to_string(), serde_json::Value::Object(doc));
                    serde_json::Value::Object(outer)
                } else {
                    serde_json::Value::Object(doc)
                };
                assert!(
                    load(value).is_err(),
                    "{label} must be refused (nested={nested})"
                );
            }
        }

        // Valid nested layout wins and explicit feature_names are accepted.
        let cal = load(serde_json::json!({
            "linear": {
                "weights": weights(),
                "bias": 0.5,
                "temperature": 2.0,
                "feature_schema": "laya_pair_v1",
                "feature_names": LAYA_PAIR_FEATURE_NAMES
            }
        }))
        .expect("nested layout accepted")
        .expect("calibration present");
        assert_eq!(cal.cal.temperature, 2.0);
        assert_eq!(cal.cal.bias, 0.5);
        assert!(cal.temperature_explicit);
    }

    #[tokio::test]
    async fn load_parses_verified_calibration_after_disk_swap() {
        // F-P2-2: the loader reads and hashes one buffer; a file swapped after
        // that read must not change what is parsed. The nested `linear` weights
        // are the embedded ones and must win over the competing flat file the
        // seam writes.
        let dir = std::env::temp_dir().join(format!("ns-laya-cal-swap-{}", uuid::Uuid::new_v4()));
        let embedded = serde_json::json!({
            "linear": {
                "weights": [1.0, 0.5, 0.25, 0.25, 0.1, 0.1],
                "bias": -0.2,
                "temperature": 1.5,
                "feature_schema": "laya_pair_v1",
                "feature_names": LAYA_PAIR_FEATURE_NAMES
            }
        });
        let competing = serde_json::json!({
            "weights": [9.0, 9.0, 9.0, 9.0, 9.0, 9.0],
            "bias": 9.0,
            "feature_schema": "laya_pair_v1",
            "feature_names": LAYA_PAIR_FEATURE_NAMES
        });
        test_bundle(
            &dir,
            manifest_with_calibration(
                serde_json::json!({"embedder_id": "laya", "model_version": "v1"}),
                &embedded,
            ),
            b"stub",
            Some(embedded),
        );
        let calibration_path = dir.join("calibration.json");
        let competing_bytes = serde_json::to_vec(&competing).unwrap();
        let _seam = calibration_read_seam::arm(Box::new(move || {
            std::fs::write(&calibration_path, competing_bytes).unwrap();
        }));
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let p = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir))
            .expect("verified bytes still parse");
        let cal = p.calibration.as_ref().expect("calibration loaded");
        assert_eq!(cal.weights, [1.0f32, 0.5, 0.25, 0.25, 0.1, 0.1]);
        assert_eq!(cal.bias, -0.2);
        assert_eq!(p.temperature, 1.5);
        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("calibration.json")).unwrap()).unwrap();
        assert_eq!(on_disk, competing, "the seam really swapped the file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn load_parses_verified_calibration_after_disk_deletion() {
        // F-P2-2 silent-downgrade half: deleting the file after the verified
        // read must neither re-read nor downgrade the bundle to uncalibrated.
        let dir = std::env::temp_dir().join(format!("ns-laya-cal-delete-{}", uuid::Uuid::new_v4()));
        let embedded = serde_json::json!({
            "weights": [1.0, 0.5, 0.25, 0.25, 0.1, 0.1],
            "bias": -0.2,
            "feature_schema": "laya_pair_v1",
            "feature_names": LAYA_PAIR_FEATURE_NAMES
        });
        test_bundle(
            &dir,
            manifest_with_calibration(
                serde_json::json!({"embedder_id": "laya", "model_version": "v1"}),
                &embedded,
            ),
            b"stub",
            Some(embedded),
        );
        let calibration_path = dir.join("calibration.json");
        let _seam = calibration_read_seam::arm(Box::new(move || {
            std::fs::remove_file(&calibration_path).unwrap();
        }));
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let p = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir))
            .expect("verified bytes still parse");
        let cal = p.calibration.as_ref().expect("calibration loaded");
        assert_eq!(cal.weights, [1.0f32, 0.5, 0.25, 0.25, 0.1, 0.1]);
        assert_eq!(cal.bias, -0.2);
        assert!(
            !dir.join("calibration.json").exists(),
            "the seam really deleted the file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn load_marks_stub_bundle_unavailable_without_calibration() {
        let dir = std::env::temp_dir().join(format!("ns-laya-stub-{}", uuid::Uuid::new_v4()));
        test_bundle(
            &dir,
            serde_json::json!({
                "embedder_id": "laya",
                "model_version": "v1",
                "model_sha256": sha256_hex(b"stub"),
                "calibration_tier": "GoldShipped",
                "onnx_export": {"note": "Compact stub used for bundle structure validation."}
            }),
            b"stub",
            None,
        );
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let p = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir))
            .expect("stub bundle still loads");
        assert_eq!(p.state(), RuntimeState::Unavailable);
        assert!(p.is_stub_model());
        assert!(!p.has_calibration());
        assert!(!p.health_check().await.unwrap());
        assert!(!p.may_block(Some("v1"), true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn load_uses_calibration_when_stub_model_present() {
        let dir = std::env::temp_dir().join(format!("ns-laya-cal-{}", uuid::Uuid::new_v4()));
        let calibration = serde_json::json!({
            "weights": [1.0, 0.5, 0.25, 0.25, 0.1, 0.1],
            "bias": -0.2,
            "temperature": 1.5,
            "feature_schema": "laya_pair_v1",
            "feature_names": LAYA_PAIR_FEATURE_NAMES
        });
        test_bundle(
            &dir,
            manifest_with_calibration(
                serde_json::json!({"embedder_id": "laya", "model_version": "v1"}),
                &calibration,
            ),
            b"stub",
            Some(calibration),
        );
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let p = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir))
            .expect("calibrated stub bundle loads");
        assert_eq!(p.state(), RuntimeState::Degraded);
        assert!(p.has_calibration());
        assert!(
            !p.health_check().await.unwrap(),
            "a stub without an opened ONNX session is not healthy"
        );
        assert!(p.is_stub_model());
        assert_eq!(p.temperature(), 1.5, "calibration temperature wins");
        assert!(!p.may_block(Some("v1"), true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A calibration with no openable model reports Ready for linear scoring,
    /// but must never gate a write: there is no validity-probed session.
    #[tokio::test]
    async fn calibration_only_bundle_scores_but_never_gates() {
        let dir = std::env::temp_dir().join(format!("ns-laya-cal-only-{}", uuid::Uuid::new_v4()));
        let calibration = serde_json::json!({
            "weights": [1.0, 0.5, 0.25, 0.25, 0.1, 0.1],
            "bias": -0.2,
            "temperature": 1.0,
            "feature_schema": "laya_pair_v1",
            "feature_names": LAYA_PAIR_FEATURE_NAMES
        });
        test_bundle(
            &dir,
            manifest_with_calibration(
                serde_json::json!({
                    "embedder_id": "laya",
                    "model_version": "v1",
                    "model_sha256": sha256_hex(&[0x7fu8; 300]),
                    "calibration_tier": "GoldShipped"
                }),
                &calibration,
            ),
            &[0x7fu8; 300],
            Some(calibration),
        );
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let p = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir))
            .expect("calibrated bundle loads");
        assert_eq!(
            p.state(),
            RuntimeState::Degraded,
            "linear calibration can score, but without a probed graph it is degraded, not Ready"
        );
        assert!(p.has_calibration());
        assert!(
            !p.may_block(Some("v1"), true),
            "without a loaded session a calibration must stay shadow-only"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A calibrated stub is still a stub: it may score in shadow, but it must
    /// never gate a write, even when its manifest claims Gold and the version
    /// is active.
    #[tokio::test]
    async fn calibrated_stub_bundle_remains_shadow_and_never_blocks_writes() {
        let dir = std::env::temp_dir().join(format!("ns-laya-stub-gold-{}", uuid::Uuid::new_v4()));
        let calibration = serde_json::json!({
            "weights": [1.0, 0.5, 0.25, 0.25, 0.1, 0.1],
            "bias": -0.2,
            "temperature": 1.0,
            "feature_schema": "laya_pair_v1",
            "feature_names": LAYA_PAIR_FEATURE_NAMES
        });
        test_bundle(
            &dir,
            manifest_with_calibration(
                serde_json::json!({
                    "embedder_id": "laya",
                    "model_version": "v1",
                    "model_sha256": sha256_hex(b"stub"),
                    "calibration_tier": "GoldShipped"
                }),
                &calibration,
            ),
            b"stub",
            Some(calibration),
        );
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let p = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir))
            .expect("calibrated stub bundle loads");
        assert!(p.is_stub_model());
        assert!(p.has_calibration());
        assert_eq!(
            p.calibration_tier(),
            crate::judgment::CalibrationTier::Gold,
            "the manifest tier is Gold; the stub check is what must refuse gating"
        );
        assert!(
            !p.may_block(Some("v1"), true),
            "a stub model is shadow-only even when calibrated, Gold-tier and active"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compute_pair_features_schema_v1() {
        let identical = payload("alpha beta gamma", "fact", Some("core"));
        let f = compute_pair_features(&identical, &result("c1", 0.0, &identical), None);
        for (i, v) in f.iter().enumerate() {
            assert!(
                (v - 1.0).abs() < 1e-6,
                "feature {i} of identical pair = {v}"
            );
        }

        let disjoint = payload("zzz yyy", "fact", Some("core"));
        let f = compute_pair_features(&identical, &result("c2", 1.0, &disjoint), None);
        assert_eq!(f[0], 0.0);
        assert_eq!(f[1], 0.0);
        assert_eq!(f[2], 0.0);
        assert_eq!(f[3], 0.0);

        let subset = payload("alpha beta", "fact", Some("core"));
        let superset = payload("alpha beta gamma", "fact", Some("core"));
        let f = compute_pair_features(&subset, &result("c3", 0.0, &superset), None);
        assert!(
            (f[3] - 1.0).abs() < 1e-6,
            "containment of new in candidate is 1.0"
        );
        assert!(f[1] < 1.0, "jaccard must stay below 1 for a strict subset");

        // Structural match: same type + same domain => 1.0.
        let same = payload("x", "fact", Some("core"));
        assert_eq!(
            compute_pair_features(&same, &result("c4", 0.0, &same), None)[5],
            1.0
        );
        // Same type only => 0.5.
        let other_domain = payload("x", "fact", Some("other"));
        assert_eq!(
            compute_pair_features(&same, &result("c5", 0.0, &other_domain), None)[5],
            0.5
        );
        // Different type => 0.0.
        let other_type = payload("x", "rule", Some("core"));
        assert_eq!(
            compute_pair_features(&same, &result("c6", 0.0, &other_type), None)[5],
            0.0
        );
    }

    /// A supplied bundle tokenizer is the sole tokenization authority: its
    /// tokens are used even when they differ from (or normalize away from)
    /// whitespace words.
    #[test]
    fn bundle_tokenizer_is_authoritative_over_whitespace() {
        let dir = std::env::temp_dir().join(format!("ns-laya-tok-auth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_wordlevel_tokenizer(&dir);
        let tok = Tokenizer::from_bytes(std::fs::read(dir.join("tokenizer.json")).unwrap())
            .expect("fixture tokenizer parses");
        let set = unigram_token_set("alpha beta", Some(&tok));
        assert!(
            set.contains("alpha") && set.contains("unk"),
            "known word and <unk> are the tokenizer's tokens, got {set:?}"
        );
        assert!(
            !set.contains("beta"),
            "unknown word must not reappear from whitespace fallback, got {set:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An encode failure with a supplied tokenizer yields no tokens instead of
    /// silently switching to whitespace tokenization.
    #[test]
    fn bundle_tokenizer_encode_failure_yields_no_tokens() {
        let tok_json = serde_json::json!({
            "version": "1.0",
            "truncation": null,
            "padding": null,
            "added_tokens": [],
            "normalizer": null,
            "pre_tokenizer": {"type": "Whitespace"},
            "post_processor": null,
            "decoder": null,
            // No [UNK] in the vocabulary: encoding any word errors.
            "model": {"type": "WordLevel", "vocab": {}, "unk_token": "<unk>"}
        });
        let tok = Tokenizer::from_bytes(serde_json::to_vec(&tok_json).unwrap())
            .expect("fixture tokenizer parses");
        assert!(
            tok.encode("alpha", false).is_err(),
            "fixture must actually fail to encode"
        );
        let set = unigram_token_set("alpha beta", Some(&tok));
        assert!(
            set.is_empty(),
            "encode failure must not fall back to whitespace, got {set:?}"
        );
        // The same content without a tokenizer still hashes whitespace words.
        assert!(!unigram_token_set("alpha beta", None).is_empty());
    }

    /// The generated minimal whitespace tokenizer is a present, valid contract
    /// artifact but its WordLevel vocab is only `<unk>`. Loading must recognize
    /// it and use the whitespace path so unrelated ordinary words remain
    /// distinguishable (the failure mode this fixes: every word -> unk -> jaccard 1).
    #[test]
    fn generated_minimal_tokenizer_keeps_unrelated_unigrams_distinct() {
        let dir =
            std::env::temp_dir().join(format!("ns-laya-minimal-tok-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_minimal_tokenizer(&dir);
        let loaded = load_bundle_tokenizer(&dir).expect("generated tokenizer loads");
        assert!(
            matches!(loaded, BundleTokenizerLoad::BuiltinWhitespace),
            "generated minimal tokenizer must be recognized as the whitespace contract"
        );
        let tok = loaded.tokenizer();
        assert!(
            tok.is_none(),
            "builtin whitespace tokenizer must use whitespace path, not <unk> encoding"
        );
        let a = unigram_token_set("alpha beta", tok.as_deref());
        let b = unigram_token_set("gamma delta", tok.as_deref());
        assert_eq!(
            a,
            ["alpha", "beta"]
                .into_iter()
                .map(str::to_owned)
                .collect::<std::collections::HashSet<_>>()
        );
        assert_eq!(
            b,
            ["gamma", "delta"]
                .into_iter()
                .map(str::to_owned)
                .collect::<std::collections::HashSet<_>>()
        );
        assert!(a.is_disjoint(&b));

        let pa = payload("alpha beta", "fact", Some("core"));
        let pb = payload("gamma delta", "fact", Some("core"));
        let f = compute_pair_features(&pa, &result("c", 1.0, &pb), tok.as_deref());
        assert!(
            f[1] < 1.0,
            "unigram_jaccard must distinguish unrelated texts, got {f:?}"
        );
        assert!(
            f[3] < 1.0,
            "token_containment must distinguish unrelated texts, got {f:?}"
        );
        assert_eq!(f[1], 0.0);
        assert_eq!(f[3], 0.0);

        // No tokens still yields 0.0 (no collapse to a shared sentinel).
        let empty = compute_pair_features(
            &payload("!!!", "fact", None),
            &result("e", 1.0, &payload("???", "fact", None)),
            tok.as_deref(),
        );
        assert_eq!(empty[1], 0.0);
        assert_eq!(empty[3], 0.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tokens that normalize away leave the set empty; they are not replaced
    /// by whitespace words.
    #[test]
    fn bundle_tokenizer_empty_normalized_tokens_yield_no_tokens() {
        let tok_json = serde_json::json!({
            "version": "1.0",
            "truncation": null,
            "padding": null,
            "added_tokens": [],
            "normalizer": {"type": "Replace", "pattern": {"String": "hello"}, "content": "!!!"},
            "pre_tokenizer": {"type": "Whitespace"},
            "post_processor": null,
            "decoder": null,
            "model": {"type": "WordLevel", "vocab": {"!!!": 0}, "unk_token": "!!!"}
        });
        let tok = Tokenizer::from_bytes(serde_json::to_vec(&tok_json).unwrap())
            .expect("fixture tokenizer parses");
        let enc = tok.encode("hello", false).expect("fixture encodes");
        assert_eq!(enc.get_tokens(), ["!!!"]);
        let set = unigram_token_set("hello", Some(&tok));
        assert!(
            set.is_empty(),
            "tokens that normalize away must not fall back to whitespace, got {set:?}"
        );
    }

    /// The seam under test is the server's recording path: a configured
    /// `DeduplicationChecker` runs scoring and then exposes the active
    /// provider tokenizer through `checker.pair_feature_tokenizer()`. A
    /// calibration that weights only `unigram_jaccard` proves the recorded
    /// features correspond to the scoring path, and differ from fallback.
    #[tokio::test]
    async fn recorded_and_scored_pair_features_share_the_bundle_tokenizer() {
        let dir = std::env::temp_dir().join(format!("ns-laya-tokenizer-{}", uuid::Uuid::new_v4()));
        let calibration = serde_json::json!({
            "weights": [0.0, 2.0, 0.0, 0.0, 0.0, 0.0],
            "bias": 0.0,
            "temperature": 1.0,
            "feature_schema": LAYA_PAIR_FEATURE_SCHEMA_V1,
            "feature_names": LAYA_PAIR_FEATURE_NAMES
        });
        let manifest = manifest_with_calibration(
            serde_json::json!({"embedder_id": "laya", "model_version": "v1"}),
            &calibration,
        );
        test_bundle(&dir, manifest, b"stub", Some(calibration));
        write_wordlevel_tokenizer(&dir);
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let p = std::sync::Arc::new(
            LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir))
                .expect("bundle with tokenizer loads"),
        );
        let new = payload("alpha beta", "fact", None);
        let cand = payload("alpha gamma", "fact", None);
        let candidates = vec![result("c1", 0.0, &cand)];

        let config = crate::config::DeduplicationConfig {
            confidence_threshold: 0.0,
            ..Default::default()
        };
        let checker = crate::judgment::DeduplicationChecker::new_with_provider(config, p.clone());
        let verdicts = checker
            .check_duplicates(&new, &candidates)
            .await
            .expect("checker records a verdict for the bundle tokenizer");
        assert_eq!(verdicts.len(), 1);
        assert_eq!(verdicts[0].existing_memory_id, "c1");

        // This is exactly how the server recording site resolves features:
        // through the checker's active-provider accessor.
        let pair_tokenizer = checker.pair_feature_tokenizer();
        let recorded = compute_pair_features(&new, &candidates[0], pair_tokenizer.as_deref());

        // Scoring path confidence equals sigmoid(2 * recorded.unigram_jaccard),
        // so its features are the recorded features.
        let from_recorded_conf = temperature_scaled_sigmoid(2.0 * recorded[1], 1.0);
        assert!(
            (verdicts[0].confidence - from_recorded_conf).abs() < 1e-5,
            "scoring confidence {} must match recorded features {} (conf {})",
            verdicts[0].confidence,
            recorded[1],
            from_recorded_conf
        );
        let direct = p
            .judge_duplicates(&new, &candidates)
            .await
            .expect("direct scoring path");
        assert_eq!(direct.len(), 1);
        assert!(
            (direct[0].confidence - verdicts[0].confidence).abs() < 1e-6,
            "checker and direct scoring paths must agree"
        );

        // The tokenizer branch maps unknown words to <unk>, so it cannot
        // coincide with whitespace hashing here.
        let fallback = compute_pair_features(&new, &candidates[0], None);
        assert_ne!(
            recorded[1], fallback[1],
            "tokenizer-present unigram_jaccard must differ from the fallback"
        );
        let fallback_conf = temperature_scaled_sigmoid(2.0 * fallback[1], 1.0);
        assert!(
            (verdicts[0].confidence - fallback_conf).abs() > 1e-3,
            "scoring must not have used the whitespace fallback"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Fresh checkout has only the tracked bundle files (manifest, model,
    /// registry); tokenizer.json is a local artifact. The shipped stub bundle
    /// must still load, and it must stay tokenizer-less rather than inventing a
    /// degenerate tokenizer.
    #[tokio::test]
    async fn shipped_stub_bundle_loads_without_tokenizer_on_fresh_checkout() {
        let dir = std::env::temp_dir().join(format!("ns-laya-shipped-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("artifacts/laya-bundle");
        for name in ["manifest.json", "model.onnx", "registry.json"] {
            std::fs::copy(src.join(name), dir.join(name)).unwrap();
        }
        assert!(
            !dir.join("tokenizer.json").exists(),
            "fixture must mirror a fresh checkout"
        );
        let p = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &LayaTrustAnchor::default(),
        )
        .expect("shipped stub bundle must load without a tokenizer");
        assert!(p.is_stub_model());
        assert!(p.pair_feature_tokenizer().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn load_rejects_corrupt_tokenizer_json() {
        let dir = std::env::temp_dir().join(format!("ns-laya-bad-tok-{}", uuid::Uuid::new_v4()));
        test_bundle(
            &dir,
            serde_json::json!({"embedder_id": "laya", "model_version": "v1"}),
            b"stub",
            None,
        );
        std::fs::write(dir.join("tokenizer.json"), b"{not a tokenizer").unwrap();
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &fixture_anchor(&dir),
        )
        .err()
        .expect("corrupt tokenizer.json must fail provider load");
        let msg = format!("{err}");
        assert!(
            msg.contains("tokenizer.json") && msg.contains("failed to parse"),
            "error must name the tokenizer parse failure, got {msg}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn load_rejects_unreadable_tokenizer_json() {
        let dir = std::env::temp_dir().join(format!("ns-laya-unread-tok-{}", uuid::Uuid::new_v4()));
        test_bundle(
            &dir,
            serde_json::json!({"embedder_id": "laya", "model_version": "v1"}),
            b"stub",
            None,
        );
        std::fs::remove_file(dir.join("tokenizer.json")).unwrap();
        std::fs::create_dir(dir.join("tokenizer.json")).unwrap();
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &fixture_anchor(&dir),
        )
        .err()
        .expect("unreadable tokenizer.json must fail provider load");
        let msg = format!("{err}");
        assert!(
            msg.contains("tokenizer.json"),
            "error must name the unreadable tokenizer, got {msg}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stub_bundle_loads_without_tokenizer_json() {
        let dir = std::env::temp_dir().join(format!("ns-laya-no-tok-{}", uuid::Uuid::new_v4()));
        test_bundle(
            &dir,
            serde_json::json!({"embedder_id": "laya", "model_version": "v1"}),
            b"stub",
            None,
        );
        std::fs::remove_file(dir.join("tokenizer.json")).unwrap();
        let p = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &fixture_anchor(&dir),
        )
        .expect("a stub bundle may omit tokenizer.json");
        assert!(p.is_stub_model());
        assert!(
            p.pair_feature_tokenizer().is_none(),
            "an absent tokenizer must stay absent, not be synthesized"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn nonstub_bundle_rejects_absent_tokenizer_json() {
        let dir =
            std::env::temp_dir().join(format!("ns-laya-no-tok-real-{}", uuid::Uuid::new_v4()));
        let model = crate::laya::build_calibrated_linear_onnx(&[1.0; 6], 0.0);
        test_bundle(
            &dir,
            serde_json::json!({"embedder_id": "laya", "model_version": "v1"}),
            &model,
            None,
        );
        std::fs::remove_file(dir.join("tokenizer.json")).unwrap();
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &fixture_anchor(&dir),
        )
        .err()
        .expect("absent tokenizer.json must fail a non-stub provider load");
        let msg = format!("{err}");
        assert!(
            msg.contains("tokenizer.json") && msg.to_lowercase().contains("missing"),
            "error must name missing tokenizer, got {msg}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The schema and feature names live in the neutral `crate::laya` contract
    /// imported by both serving and training; no duplicate declaration exists
    /// to drift, and the production calibration loader enforces the names.
    #[test]
    fn pair_feature_schema_names_come_from_the_neutral_contract() {
        assert_eq!(
            LAYA_PAIR_FEATURE_SCHEMA_V1,
            crate::laya::LAYA_PAIR_FEATURE_SCHEMA_V1
        );
        assert_eq!(LAYA_PAIR_FEATURE_SCHEMA_V1, "laya_pair_v1");
        assert_eq!(
            LAYA_PAIR_FEATURE_NAMES,
            crate::laya::LAYA_PAIR_FEATURE_NAMES
        );
        assert_eq!(
            LAYA_PAIR_FEATURE_NAMES,
            [
                "vector_similarity",
                "unigram_jaccard",
                "char_trigram_jaccard",
                "token_containment",
                "length_ratio",
                "structural_match",
            ]
        );
    }

    #[tokio::test]
    async fn judge_duplicates_uses_linear_calibration_for_stub_bundle() {
        let dir = std::env::temp_dir().join(format!("ns-laya-judge-cal-{}", uuid::Uuid::new_v4()));
        let calibration = serde_json::json!({
            "weights": [2.0, 2.0, 1.0, 1.0, 0.5, 0.5],
            "bias": -1.0,
            "temperature": 1.0,
            "feature_schema": "laya_pair_v1",
            "feature_names": LAYA_PAIR_FEATURE_NAMES
        });
        test_bundle(
            &dir,
            manifest_with_calibration(
                serde_json::json!({"embedder_id": "laya", "model_version": "v1"}),
                &calibration,
            ),
            b"stub",
            Some(calibration),
        );
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let p = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir)).unwrap();
        let new = payload("alpha beta gamma delta", "fact", None);
        let near = payload("alpha beta gamma delta", "fact", None);
        let far = payload("completely unrelated words here", "fact", None);
        let judgments = p
            .judge_duplicates(
                &new,
                &[result("near", 0.0, &near), result("far", 1.0, &far)],
            )
            .await
            .unwrap();
        assert_eq!(judgments.len(), 2);
        assert!(
            judgments[0].confidence > judgments[1].confidence,
            "near duplicate must score higher: {:?}",
            judgments
        );
        for j in &judgments {
            let reason = j.reason.as_deref().unwrap_or_default();
            assert!(reason.contains("laya-linear-calibrated"), "{reason}");
            assert!(reason.contains("schema=laya_pair_v1"), "{reason}");
            assert!(reason.contains("stub_model=true"), "{reason}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn judge_duplicates_supports_legacy_2_feature_onnx_input() {
        let dir =
            std::env::temp_dir().join(format!("ns-laya-judge-legacy-{}", uuid::Uuid::new_v4()));
        // Weight the SECOND slot so a wrong feature order cannot pass: the
        // legacy graph must receive [unigram_jaccard, vector_similarity].
        let model = crate::laya::build_legacy_two_feature_onnx([0.0, 1.0], 0.0);
        test_bundle(
            &dir,
            serde_json::json!({"embedder_id": "laya", "model_version": "legacy"}),
            &model,
            None,
        );
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let p = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir))
            .expect("legacy 2-feature bundle loads");
        assert!(!p.is_stub_model());
        let new = payload("alpha beta", "fact", None);
        let cand = payload("alpha beta", "fact", None);
        let judgments = p
            .judge_duplicates(&new, &[result("c1", 0.5, &cand)])
            .await
            .unwrap();
        let reason = judgments[0].reason.as_deref().unwrap_or_default();
        assert!(reason.contains("laya-onnx-model-logit"), "{reason}");
        // Width-2 input is [unigram_jaccard, vector_similarity] = [1.0, 0.5];
        // logit = 0.0*1.0 + 1.0*0.5 = 0.5. A swapped feed would give 1.0.
        let expected = 1.0 / (1.0 + (-0.5f32).exp());
        assert!(
            (judgments[0].confidence - expected).abs() < 1e-5,
            "expected {expected}, got {}",
            judgments[0].confidence
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A session whose declared width is unsupported must fail the judge
    /// closed: no normalization to the default width, no silent fallback to
    /// calibration. load() rejects such a bundle, so inject the session to
    /// exercise the judge-level defense-in-depth guard.
    #[tokio::test]
    async fn judge_duplicates_refuses_an_unsupported_model_width() {
        let dir =
            std::env::temp_dir().join(format!("ns-laya-judge-width-{}", uuid::Uuid::new_v4()));
        let model = crate::laya::build_calibrated_linear_onnx(&[1.0, 0.0, 0.0, 0.0, 0.0, 0.0], 0.0);
        test_bundle(
            &dir,
            serde_json::json!({"embedder_id": "laya", "model_version": "width"}),
            &model,
            None,
        );
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let mut p = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir))
            .expect("6-feature bundle loads");
        let bad_model = crate::laya::build_linear_onnx(&[1.0, 2.0, 3.0], 0.0);
        let env = crate::embed::shared_ort_environment().unwrap();
        let mut builder = Session::builder(env).unwrap();
        let bad_session = builder.commit_from_memory(&bad_model).unwrap();
        p.inference_session = Some(std::sync::Arc::new(std::sync::Mutex::new(bad_session)));
        let new = payload("alpha beta", "fact", None);
        let cand = payload("alpha beta", "fact", None);
        let err = p
            .judge_duplicates(&new, &[result("c1", 0.5, &cand)])
            .await
            .expect_err("width-3 session must be refused at the judge");
        let message = format!("{err}");
        assert!(
            message.contains("unsupported") && message.contains("input width 3"),
            "judge must name the unsupported width, got {message}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn judge_duplicates_supports_6_feature_onnx_input() {
        let dir = std::env::temp_dir().join(format!("ns-laya-judge-six-{}", uuid::Uuid::new_v4()));
        let model = crate::laya::build_calibrated_linear_onnx(&[1.0, 0.0, 0.0, 0.0, 0.0, 0.0], 0.0);
        test_bundle(
            &dir,
            serde_json::json!({"embedder_id": "laya", "model_version": "six"}),
            &model,
            None,
        );
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let p = LayaOnnxProvider::load(&dir, sem, &fixture_anchor(&dir))
            .expect("6-feature bundle loads");
        let new = payload("alpha beta", "fact", None);
        let cand = payload("alpha beta", "fact", None);
        let judgments = p
            .judge_duplicates(&new, &[result("c1", 0.25, &cand)])
            .await
            .unwrap();
        let reason = judgments[0].reason.as_deref().unwrap_or_default();
        assert!(reason.contains("laya-onnx-model-logit"), "{reason}");
        // vector_similarity = 1 - 0.25; logit = 1.0 * that.
        let expected = 1.0 / (1.0 + (-0.75f32).exp());
        assert!(
            (judgments[0].confidence - expected).abs() < 1e-5,
            "expected {expected}, got {}",
            judgments[0].confidence
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Convenience type for a version string identifying a Laya model.
pub type ModelVersion = String;

/// A collection of learning paths (train JSONL, eval JSONL, model directories).
#[derive(Clone)]
pub struct LearningPaths {
    pub root: PathBuf,
}

impl LearningPaths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn root_dir(&self) -> PathBuf {
        self.root.clone()
    }
    /// Dataset partition written by `build_dedup_dataset` and consumed by
    /// the builtin training path (`<root>/dataset/train.jsonl`).
    pub fn train_jsonl(&self) -> PathBuf {
        self.root.join("dataset").join("train.jsonl")
    }

    /// Held-out evaluation pairs written by `build_dedup_dataset`
    /// (`<root>/dataset/eval.jsonl`).
    pub fn proxy_eval_jsonl(&self) -> PathBuf {
        self.root.join("dataset").join("eval.jsonl")
    }

    pub fn base_model_dir(&self) -> PathBuf {
        self.root.join("models")
    }

    /// The model cache directory used by `LearningRuntimeManager::runtime`
    /// and the builtin training path (`<root>/.cache/laya`).
    pub fn model_cache_dir(&self) -> PathBuf {
        self.root.join(".cache").join("laya")
    }

    /// The directory the builtin training path actually writes candidate
    /// artifacts into (`<root>/.cache/laya/candidates/<version>`).
    /// Reject traversal/absolute components so the path cannot escape
    /// `model_cache/candidates`.
    pub fn candidate_dir(&self, version: &ModelVersion) -> Result<PathBuf> {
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
                "candidate_dir refused: version '{trimmed}' is not a safe single path component"
            ));
        }
        Ok(self.model_cache_dir().join("candidates").join(trimmed))
    }
}

/// Local training runtime state: pinned Python executable, `laya-train`
/// executable path, and model cache directory.
#[derive(Clone)]
pub struct LocalTrainingRuntime {
    pub python: PathBuf,
    pub laya_train: PathBuf,
    pub model_cache: PathBuf,
}

/// Local runtime state consumed by `learn status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeState {
    Ready,
    /// Usable scoring path without an opened ONNX session (explicit linear
    /// calibration or a recognized stub): it can score, but no neural graph
    /// was probed, so it is not Ready and not healthy.
    Degraded,
    Provisioning,
    Unavailable,
}

/// Local training runtime readiness with an explicit degraded reason.
/// Unlike the blind "directory exists ⇒ Ready" probe, this reflects whether a
/// real model artifact or trainer binary is present on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayaReadiness {
    Ready,
    Degraded { reason: String },
}

/// Manages the local Laya training/runtime environment: provisioning a pinned
/// Python runtime, `laya-train`, and the selected base checkpoint; starting
/// and querying the runtime in the background without blocking daemon startup.
pub struct LearningRuntimeManager {
    paths: LearningPaths,
}

/// Test-only probe counter keyed by artifact path: proves the readiness probe
/// is cached for an unchanged artifact without relying on wall-clock timing.
#[cfg(test)]
static ENSURE_READY_PROBE_COUNTS: std::sync::Mutex<
    std::collections::BTreeMap<std::path::PathBuf, usize>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

#[cfg(test)]
fn record_ensure_ready_probe(path: &Path) {
    let mut counts = ENSURE_READY_PROBE_COUNTS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *counts.entry(path.to_path_buf()).or_default() += 1;
}

#[cfg(test)]
fn ensure_ready_probe_count(path: &Path) -> usize {
    let counts = ENSURE_READY_PROBE_COUNTS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    counts.get(path).copied().unwrap_or(0)
}

/// Declared shape of the session's first input.
///
/// Distinguishes a dynamic/symbolic tensor dimension (usable by inference via
/// its default width) from a missing or non-tensor shape (not a usable Laya
/// pair-feature input and must not be reported Ready). Rank and element type
/// travel with it: a rank-3 or integer graph is as unusable as a wrong width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DeclaredInputShape {
    /// Tensor rank, when a tensor shape is declared.
    rank: Option<usize>,
    /// Last-dimension width classification.
    width: DeclaredInputWidth,
    /// Declared element type, when the input is a tensor.
    element_type: Option<TensorElementType>,
}

impl DeclaredInputShape {
    const MISSING: Self = Self {
        rank: None,
        width: DeclaredInputWidth::Missing,
        element_type: None,
    };
}

/// Declared input width classification for the session's first input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeclaredInputWidth {
    /// Tensor-shaped input whose last dimension is dynamic/unknown.
    Symbolic,
    /// Tensor-shaped input with a concrete last dimension.
    Concrete(usize),
    /// No usable tensor shape (non-tensor input, missing shape, empty/rank-0).
    Missing,
}

/// A model artifact is usable only when it declares exactly one rank-2 f32
/// tensor input of a supported Laya feature width: "some valid ONNX graph" is
/// not enough. A symbolic/unknown dimension is accepted (inference defaults to
/// width 6); a concrete unsupported width (e.g. 3), a rank other than
/// `[batch, features]`, a non-f32 element type, or a missing/non-tensor shape
/// must fail rather than be normalized/defaulted and misreported as Ready.
fn validate_laya_model_shape(
    input_count: usize,
    declared: DeclaredInputShape,
) -> Result<(), String> {
    if input_count != 1 {
        return Err(format!(
            "expected exactly one model input, found {input_count}"
        ));
    }
    let Some(rank) = declared.rank else {
        return Err(
            "model input is missing a usable tensor shape (non-tensor, empty, or rank-0)"
                .to_string(),
        );
    };
    if rank != 2 {
        return Err(format!(
            "model input must be rank 2 [batch, features], found rank {rank}"
        ));
    }
    if declared.element_type != Some(TensorElementType::Float32) {
        return Err(format!(
            "model input element type {:?} is not f32",
            declared.element_type
        ));
    }
    match declared.width {
        DeclaredInputWidth::Symbolic => Ok(()),
        DeclaredInputWidth::Concrete(width) if width == 2 || width == 6 => Ok(()),
        DeclaredInputWidth::Concrete(width) => Err(format!(
            "input width {width} is not a supported Laya feature width (2 or 6)"
        )),
        DeclaredInputWidth::Missing => Err(
            "model input is missing a usable tensor shape (non-tensor, empty, or rank-0)"
                .to_string(),
        ),
    }
}

/// Declared shape of the session's first input, including shapes and element
/// types the inference path cannot use. Symbolic dynamic dims are reported as
/// `Symbolic`; missing/non-tensor/empty shapes as `Missing`.
fn laya_declared_input_shape(session: &Session) -> DeclaredInputShape {
    let Some(input) = session.inputs().first() else {
        return DeclaredInputShape::MISSING;
    };
    let element_type = input.dtype().tensor_type();
    let Some(shape) = input.dtype().tensor_shape() else {
        return DeclaredInputShape {
            rank: None,
            width: DeclaredInputWidth::Missing,
            element_type,
        };
    };
    let width = match shape.last().copied() {
        None => DeclaredInputWidth::Missing,
        Some(last) if last < 0 => DeclaredInputWidth::Symbolic,
        Some(last) => match usize::try_from(last) {
            Ok(width) => DeclaredInputWidth::Concrete(width),
            Err(_) => DeclaredInputWidth::Missing,
        },
    };
    DeclaredInputShape {
        rank: Some(shape.len()),
        width,
        element_type,
    }
}

/// One in-flight probe for an artifact, shared by concurrent callers so a
/// burst of readiness checks opens one ORT session instead of one per caller.
struct InflightProbe {
    identity: String,
    /// `None` until the leader publishes its outcome; waiters subscribe and
    /// take that outcome instead of repeating the load.
    result: tokio::sync::watch::Sender<Option<Result<(), String>>>,
}

impl InflightProbe {
    fn new(identity: String) -> Self {
        let (result, _) = tokio::sync::watch::channel(None);
        Self { identity, result }
    }
}

/// Last ONNX artifact probe, keyed by path and content identity (SHA-256 of
/// the bytes already read). Opening a full ORT session is the expensive part
/// of a readiness check; an unchanged artifact must not pay it again, while a
/// replaced artifact changes its identity and is probed afresh. Only successful
/// probes are cached: a transient load failure must not become a permanent
/// verdict until the artifact content actually changes.
#[derive(Default)]
struct ArtifactProbeCache {
    /// Successfully probed artifacts, with the content identity validated.
    validated: std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, String>>,
    /// Probes currently running, keyed by path, so concurrent callers join
    /// rather than start a second load.
    inflight: std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, Arc<InflightProbe>>>,
}

impl ArtifactProbeCache {
    async fn probe<F, Fut>(&self, path: &Path, identity: String, probe: F) -> Result<(), String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(), String>>,
    {
        let mut probe = Some(probe);
        loop {
            enum Role {
                Cached,
                Leader(Arc<InflightProbe>),
                Waiter(Arc<InflightProbe>, bool),
            }
            let role = {
                let validated = self.validated.lock().unwrap_or_else(|e| e.into_inner());
                if validated.get(path).is_some_and(|id| id == &identity) {
                    Role::Cached
                } else {
                    drop(validated);
                    let mut inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
                    match inflight.get(path).cloned() {
                        Some(existing) => {
                            Role::Waiter(existing.clone(), existing.identity == identity)
                        }
                        None => {
                            let flight = Arc::new(InflightProbe::new(identity.clone()));
                            inflight.insert(path.to_path_buf(), flight.clone());
                            Role::Leader(flight)
                        }
                    }
                }
            };
            match role {
                Role::Cached => return Ok(()),
                Role::Leader(flight) => {
                    let result = probe
                        .take()
                        .expect("the leader runs the probe exactly once")(
                    )
                    .await;
                    flight.result.send_replace(Some(result.clone()));
                    {
                        let mut inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
                        if inflight
                            .get(path)
                            .is_some_and(|current| Arc::ptr_eq(current, &flight))
                        {
                            inflight.remove(path);
                        }
                    }
                    if result.is_ok() {
                        self.validated
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(path.to_path_buf(), identity);
                    }
                    return result;
                }
                Role::Waiter(flight, same_identity) => {
                    // The leader always publishes a result; a waiter then
                    // takes it instead of repeating the load. A failure is
                    // returned to the waiters but never cached, so the next
                    // call retries.
                    let mut receiver = flight.result.subscribe();
                    let outcome = loop {
                        let current = receiver.borrow().clone();
                        if current.is_some() {
                            break current;
                        }
                        if receiver.changed().await.is_err() {
                            break None;
                        }
                    };
                    if same_identity {
                        if let Some(outcome) = outcome {
                            return outcome;
                        }
                    }
                }
            }
        }
    }
}

/// Process-wide because readiness is asked from short-lived managers.
static ARTIFACT_PROBE_CACHE: std::sync::OnceLock<ArtifactProbeCache> = std::sync::OnceLock::new();

fn artifact_probe_cache() -> &'static ArtifactProbeCache {
    ARTIFACT_PROBE_CACHE.get_or_init(ArtifactProbeCache::default)
}

impl LearningRuntimeManager {
    pub fn new(paths: LearningPaths) -> Self {
        Self { paths }
    }

    /// Ensure the runtime is ready. Fail-closed: a real (non-stub) model
    /// artifact in the model cache, or a present `laya-train` binary, is
    /// `Ready`. A compact stub `model.onnx` is always `Degraded` - even when a
    /// trainer binary could eventually replace it - because a stub must never
    /// be mistaken for a usable neural deduper.
    pub async fn ensure_ready(&self) -> LayaReadiness {
        let runtime = match self.runtime() {
            Ok(r) => r,
            Err(e) => {
                return LayaReadiness::Degraded {
                    reason: format!("runtime unavailable: {}", e),
                }
            }
        };
        let tokenizer_path = runtime.model_cache.join("tokenizer.json");
        let tokenizer_bytes = match std::fs::metadata(&tokenizer_path) {
            Ok(meta) if meta.len() > MAX_TOKENIZER_BYTES => {
                return LayaReadiness::Degraded {
                    reason: format!(
                        "tokenizer artifact exceeds size cap at {} ({} > {} bytes)",
                        tokenizer_path.display(),
                        meta.len(),
                        MAX_TOKENIZER_BYTES
                    ),
                }
            }
            Ok(_) => match std::fs::read(&tokenizer_path) {
                Ok(bytes) => bytes,
                Err(e) => {
                    return LayaReadiness::Degraded {
                        reason: format!(
                            "cannot read tokenizer artifact {}: {}",
                            tokenizer_path.display(),
                            e
                        ),
                    }
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return LayaReadiness::Degraded {
                    reason: format!("tokenizer artifact missing: {}", tokenizer_path.display()),
                }
            }
            Err(e) => {
                return LayaReadiness::Degraded {
                    reason: format!(
                        "cannot read tokenizer artifact {}: {}",
                        tokenizer_path.display(),
                        e
                    ),
                }
            }
        };
        if let Err(e) = parse_bundle_tokenizer(&tokenizer_path, &tokenizer_bytes) {
            return LayaReadiness::Degraded {
                reason: format!(
                    "tokenizer.json validation failed at {}: {e}",
                    tokenizer_path.display()
                ),
            };
        }
        let model_artifact = runtime.model_cache.join("model.onnx");
        if model_artifact.exists() {
            match std::fs::metadata(&model_artifact) {
                Ok(meta) if meta.len() > MAX_MODEL_BYTES => {
                    return LayaReadiness::Degraded {
                        reason: format!(
                            "model.onnx exceeds size cap at {} ({} > {} bytes)",
                            model_artifact.display(),
                            meta.len(),
                            MAX_MODEL_BYTES
                        ),
                    };
                }
                Ok(_) => {}
                Err(e) => {
                    return LayaReadiness::Degraded {
                        reason: format!(
                            "cannot stat model artifact {}: {e}",
                            model_artifact.display()
                        ),
                    };
                }
            }
            match std::fs::read(&model_artifact) {
                Ok(bytes) => {
                    let stub = is_stub_onnx_bytes(&bytes);
                    if stub {
                        // Stub model is acceptable only when a real external trainer exists.
                        if runtime.laya_train.exists() {
                            // trainer can replace it; still degraded until replaced/validated by training flow
                            return LayaReadiness::Degraded {
                                reason: format!(
                                    "model.onnx is a compact validation stub or not loadable as a valid Laya ONNX graph and laya-train binary is present but model has not been promoted: {}",
                                    model_artifact.display()
                                ),
                            };
                        }
                        return LayaReadiness::Degraded {
                            reason: "model.onnx is a compact validation stub or not loadable as a valid Laya ONNX graph and laya-train binary is not installed".to_string(),
                        };
                    }
                    // Non-stub bytes still prove nothing: readiness must rest
                    // on semantic validity, so actually open the artifact with
                    // ORT. The probe is cached per artifact+tokenizer content
                    // identity: a full session load is the cost, not the stat.
                    let identity = {
                        use sha2::{Digest, Sha256};
                        let mut hasher = Sha256::new();
                        hasher.update(&bytes);
                        hasher.update(b"\0tokenizer:");
                        hasher.update(&tokenizer_bytes);
                        hex::encode(hasher.finalize())
                    };
                    let probe_bytes = bytes;
                    let probe = artifact_probe_cache()
                        .probe(&model_artifact, identity, || {
                            #[cfg(test)]
                            let artifact = model_artifact.clone();
                            async move {
                                match tokio::task::spawn_blocking(move || {
                                    #[cfg(test)]
                                    record_ensure_ready_probe(&artifact);
                                    let env = crate::embed::shared_ort_environment()
                                        .map_err(|e| e.to_string())?;
                                    let mut builder =
                                        Session::builder(env).map_err(|e| e.to_string())?;
                                    // Load exactly the bytes whose identity was
                                    // hashed: reopening the path here would let
                                    // a replacement between read and probe be
                                    // validated under the old identity.
                                    let session =
                                        builder.commit_from_memory(&probe_bytes).map_err(|e| {
                                            format!("not loadable as an ONNX graph: {e}")
                                        })?;
                                    validate_laya_model_shape(
                                        session.inputs().len(),
                                        laya_declared_input_shape(&session),
                                    )
                                    .map_err(|e| {
                                        format!("declared input shape is unsupported: {e}")
                                    })
                                })
                                .await
                                {
                                    Ok(result) => result,
                                    Err(e) => {
                                        Err(format!("model.onnx validation task failed: {e}"))
                                    }
                                }
                            }
                        })
                        .await;
                    match probe {
                        Ok(()) => LayaReadiness::Ready,
                        Err(e) => LayaReadiness::Degraded {
                            reason: format!(
                                "model.onnx at {} failed validation: {}",
                                model_artifact.display(),
                                e
                            ),
                        },
                    }
                }
                Err(e) => LayaReadiness::Degraded {
                    reason: format!(
                        "cannot read model artifact {}: {}",
                        model_artifact.display(),
                        e
                    ),
                },
            }
        } else if runtime.laya_train.exists() {
            LayaReadiness::Ready
        } else {
            LayaReadiness::Degraded {
                reason: format!(
                    "no model artifact at {} and no laya-train binary at {}",
                    model_artifact.display(),
                    runtime.laya_train.display()
                ),
            }
        }
    }

    /// Return the local training runtime configuration.
    pub fn runtime(&self) -> Result<LocalTrainingRuntime> {
        let python = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|p| p.join("python")))
            .unwrap_or_else(|| PathBuf::from("python"));
        let root = self.paths.root_dir();
        Ok(LocalTrainingRuntime {
            python,
            laya_train: root.join("laya-train"),
            model_cache: self.paths.model_cache_dir(),
        })
    }
}

#[cfg(test)]
mod ensure_ready_tests {
    use super::*;
    use LayaReadiness::{Degraded, Ready};

    fn shape(
        rank: Option<usize>,
        width: DeclaredInputWidth,
        element_type: Option<TensorElementType>,
    ) -> DeclaredInputShape {
        DeclaredInputShape {
            rank,
            width,
            element_type,
        }
    }

    fn f32_shape(rank: usize, width: DeclaredInputWidth) -> DeclaredInputShape {
        shape(Some(rank), width, Some(TensorElementType::Float32))
    }

    #[test]
    fn validate_laya_model_shape_requires_one_supported_input() {
        assert!(
            validate_laya_model_shape(1, f32_shape(2, DeclaredInputWidth::Concrete(2))).is_ok()
        );
        assert!(
            validate_laya_model_shape(1, f32_shape(2, DeclaredInputWidth::Concrete(6))).is_ok()
        );
        let err = validate_laya_model_shape(2, f32_shape(2, DeclaredInputWidth::Concrete(6)))
            .unwrap_err();
        assert!(err.contains("exactly one model input"), "{err}");
        let err = validate_laya_model_shape(1, f32_shape(2, DeclaredInputWidth::Concrete(3)))
            .unwrap_err();
        assert!(err.contains("input width 3"), "{err}");
        // A symbolic/dynamic width is inferred at 6; readiness must not
        // reject a graph it can actually run.
        assert!(validate_laya_model_shape(1, f32_shape(2, DeclaredInputWidth::Symbolic)).is_ok());
        // Missing/non-tensor shape is not a usable Laya input.
        let err =
            validate_laya_model_shape(1, f32_shape(2, DeclaredInputWidth::Missing)).unwrap_err();
        assert!(err.contains("missing a usable tensor shape"), "{err}");
    }

    #[test]
    fn validate_laya_model_shape_rejects_rank_and_dtype_mismatches() {
        // Inference feeds a rank-2 [batch, features] f32 tensor; a graph that
        // declares anything else is not runnable and must not report Ready.
        let err = validate_laya_model_shape(1, f32_shape(3, DeclaredInputWidth::Concrete(6)))
            .unwrap_err();
        assert!(err.contains("rank 2"), "{err}");
        assert!(err.contains("found rank 3"), "{err}");
        let err = validate_laya_model_shape(1, f32_shape(1, DeclaredInputWidth::Concrete(6)))
            .unwrap_err();
        assert!(err.contains("found rank 1"), "{err}");
        let err = validate_laya_model_shape(
            1,
            shape(
                Some(2),
                DeclaredInputWidth::Concrete(6),
                Some(TensorElementType::Int64),
            ),
        )
        .unwrap_err();
        assert!(err.contains("is not f32"), "{err}");
        let err =
            validate_laya_model_shape(1, shape(Some(2), DeclaredInputWidth::Concrete(6), None))
                .unwrap_err();
        assert!(err.contains("is not f32"), "{err}");
    }

    #[tokio::test]
    async fn learning_runtime_manager_ensure_ready_degrades_on_empty_cache_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = LearningRuntimeManager::new(LearningPaths::new(tmp.path()));
        let state = mgr.ensure_ready().await;
        assert!(
            matches!(state, Degraded { .. }),
            "empty cache dir must be Degraded, got {:?}",
            state
        );
        if let Degraded { reason } = state {
            assert!(!reason.is_empty(), "degraded must carry a reason");
        }
    }

    #[tokio::test]
    async fn learning_runtime_manager_ensure_ready_degrades_on_stub_model_without_trainer() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            cache.join("tokenizer.json"),
            serde_json::to_vec(&crate::laya::minimal_whitespace_tokenizer_json()).unwrap(),
        )
        .unwrap();
        std::fs::write(cache.join("model.onnx"), b"stub model artifact").unwrap();
        let mgr = LearningRuntimeManager::new(LearningPaths::new(tmp.path()));
        let state = mgr.ensure_ready().await;
        match state {
            Degraded { reason } => assert!(
                reason.contains("compact validation stub"),
                "reason must name the stub, got {reason}"
            ),
            Ready => panic!("stub model.onnx must never report Ready"),
        }
    }

    #[tokio::test]
    async fn learning_runtime_manager_ensure_ready_degrades_on_stub_model_with_trainer_binary_present(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            cache.join("tokenizer.json"),
            serde_json::to_vec(&crate::laya::minimal_whitespace_tokenizer_json()).unwrap(),
        )
        .unwrap();
        std::fs::write(cache.join("model.onnx"), b"stub model artifact").unwrap();
        std::fs::write(tmp.path().join("laya-train"), b"#!/bin/sh\n").unwrap();
        let mgr = LearningRuntimeManager::new(LearningPaths::new(tmp.path()));
        let state = mgr.ensure_ready().await;
        match state {
            Degraded { reason } => assert!(
                reason.contains("laya-train binary is present"),
                "reason must explain the unpromoted stub, got {reason}"
            ),
            Ready => panic!("stub model.onnx must stay Degraded even with a trainer binary"),
        }
    }

    #[tokio::test]
    async fn learning_runtime_manager_ensure_ready_ready_on_loadable_model() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            cache.join("tokenizer.json"),
            serde_json::to_vec(&crate::laya::minimal_whitespace_tokenizer_json()).unwrap(),
        )
        .unwrap();
        let model = crate::laya::build_calibrated_linear_onnx(&[1.0; 6], 0.0);
        std::fs::write(cache.join("model.onnx"), model).unwrap();
        let mgr = LearningRuntimeManager::new(LearningPaths::new(tmp.path()));
        assert_eq!(mgr.ensure_ready().await, Ready);
    }

    /// A valid ONNX with an unsupported declared width is a shape refusal, not
    /// an unloadable graph: the readiness reason must name the check that failed.
    #[tokio::test]
    async fn learning_runtime_manager_ensure_ready_labels_a_width_refusal_as_a_shape_error() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            cache.join("tokenizer.json"),
            serde_json::to_vec(&crate::laya::minimal_whitespace_tokenizer_json()).unwrap(),
        )
        .unwrap();
        let model = crate::laya::build_linear_onnx(&[1.0, 2.0, 3.0], 0.0);
        std::fs::write(cache.join("model.onnx"), model).unwrap();
        let mgr = LearningRuntimeManager::new(LearningPaths::new(tmp.path()));
        match mgr.ensure_ready().await {
            Degraded { reason } => {
                assert!(
                    reason.contains("declared input shape is unsupported"),
                    "a width refusal must name the shape check, got: {reason}"
                );
                assert!(
                    !reason.contains("not loadable as an ONNX graph"),
                    "a loadable graph must not be reported as unloadable, got: {reason}"
                );
            }
            other => panic!("width 3 must degrade, got {other:?}"),
        }
    }

    /// The readiness probe opens a full ORT session; an unchanged artifact must
    /// not pay that cost on every call.
    #[tokio::test]
    async fn learning_runtime_manager_ensure_ready_probes_an_unchanged_artifact_once() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            cache.join("tokenizer.json"),
            serde_json::to_vec(&crate::laya::minimal_whitespace_tokenizer_json()).unwrap(),
        )
        .unwrap();
        let model = crate::laya::build_calibrated_linear_onnx(&[1.0; 6], 0.0);
        let artifact = cache.join("model.onnx");
        std::fs::write(&artifact, model).unwrap();
        let mgr = LearningRuntimeManager::new(LearningPaths::new(tmp.path()));
        assert_eq!(mgr.ensure_ready().await, Ready);
        assert_eq!(mgr.ensure_ready().await, Ready);
        assert_eq!(
            ensure_ready_probe_count(&artifact),
            1,
            "an unchanged model artifact must be probed only once"
        );
    }

    /// Corrupt tokenizer bytes must surface as Degraded readiness rather than
    /// letting serving proceed with the whitespace fallback tokenizer.
    #[tokio::test]
    async fn learning_runtime_manager_ensure_ready_degrades_on_corrupt_tokenizer() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            cache.join("tokenizer.json"),
            serde_json::to_vec(&crate::laya::minimal_whitespace_tokenizer_json()).unwrap(),
        )
        .unwrap();
        let model = crate::laya::build_calibrated_linear_onnx(&[1.0; 6], 0.0);
        std::fs::write(cache.join("model.onnx"), model).unwrap();
        std::fs::write(cache.join("tokenizer.json"), b"{not a tokenizer").unwrap();
        let mgr = LearningRuntimeManager::new(LearningPaths::new(tmp.path()));
        match mgr.ensure_ready().await {
            Degraded { reason } => {
                assert!(
                    reason.contains("tokenizer.json validation failed"),
                    "reason must name the tokenizer validation failure, got {reason}"
                );
                assert!(
                    reason.contains("failed to parse"),
                    "reason must carry the tokenizer parse error, got {reason}"
                );
            }
            Ready => panic!("corrupt tokenizer.json must never report Ready"),
        }
    }

    /// A failed probe is a transient verdict, never cached: the next readiness
    /// check must try again rather than believe the old failure forever.
    #[tokio::test]
    async fn learning_runtime_manager_ensure_ready_retries_an_unloadable_artifact() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            cache.join("tokenizer.json"),
            serde_json::to_vec(&crate::laya::minimal_whitespace_tokenizer_json()).unwrap(),
        )
        .unwrap();
        let artifact = cache.join("model.onnx");
        // Structurally valid graph so it reaches the ORT probe, but its width
        // is unsupported and the probe fails every time.
        let model = crate::laya::build_linear_onnx(&[1.0, 2.0, 3.0], 0.0);
        std::fs::write(&artifact, model).unwrap();
        let mgr = LearningRuntimeManager::new(LearningPaths::new(tmp.path()));
        assert!(matches!(mgr.ensure_ready().await, Degraded { .. }));
        assert!(matches!(mgr.ensure_ready().await, Degraded { .. }));
        assert_eq!(
            ensure_ready_probe_count(&artifact),
            2,
            "a failed probe must not become a permanent verdict"
        );
    }

    /// Concurrent readiness checks of one artifact join the running probe:
    /// one ORT session is opened, not one per caller.
    #[tokio::test]
    async fn artifact_probe_cache_single_flights_concurrent_probes() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = ArtifactProbeCache::default();
        let path = std::path::PathBuf::from("/nonexistent/laya-single-flight.onnx");
        let runs = Arc::new(AtomicUsize::new(0));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let counted = |runs: Arc<AtomicUsize>,
                       in_flight: Arc<AtomicUsize>,
                       max_in_flight: Arc<AtomicUsize>| async move {
            runs.fetch_add(1, Ordering::SeqCst);
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            max_in_flight.fetch_max(now, Ordering::SeqCst);
            // Yield so the second caller runs while this probe is unresolved;
            // on the single-threaded test runtime it must become a waiter.
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
            in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok::<(), String>(())
        };
        let (first, second) = tokio::join!(
            cache.probe(&path, "identity".to_string(), || counted(
                runs.clone(),
                in_flight.clone(),
                max_in_flight.clone()
            )),
            cache.probe(&path, "identity".to_string(), || counted(
                runs.clone(),
                in_flight.clone(),
                max_in_flight.clone()
            )),
        );
        assert_eq!(first, Ok(()));
        assert_eq!(second, Ok(()));
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "concurrent probes of one artifact must share one load"
        );
        assert_eq!(
            max_in_flight.load(Ordering::SeqCst),
            1,
            "the probe must never run concurrently with itself"
        );
    }

    /// A replaced artifact changes its identity, so the cached probe must not
    /// keep reporting the old verdict.
    #[tokio::test]
    async fn learning_runtime_manager_ensure_ready_revalidates_a_replaced_artifact() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            cache.join("tokenizer.json"),
            serde_json::to_vec(&crate::laya::minimal_whitespace_tokenizer_json()).unwrap(),
        )
        .unwrap();
        let model = crate::laya::build_calibrated_linear_onnx(&[1.0; 6], 0.0);
        let artifact = cache.join("model.onnx");
        std::fs::write(&artifact, model).unwrap();
        let mgr = LearningRuntimeManager::new(LearningPaths::new(tmp.path()));
        assert_eq!(mgr.ensure_ready().await, Ready);
        let replaced = crate::laya::build_linear_onnx(&[1.0, 2.0, 3.0], 0.0);
        std::fs::write(&artifact, replaced).unwrap();
        assert!(
            matches!(mgr.ensure_ready().await, Degraded { .. }),
            "a replaced artifact must be probed again, not served from cache"
        );
        assert_eq!(
            ensure_ready_probe_count(&artifact),
            2,
            "the replacement must have run a fresh ORT probe"
        );
    }

    /// Bytes longer than the stub threshold are not evidence of a model.
    /// Readiness must agree with the load surface, which refuses these.
    #[tokio::test]
    async fn learning_runtime_manager_ensure_ready_degrades_on_unloadable_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            cache.join("tokenizer.json"),
            serde_json::to_vec(&crate::laya::minimal_whitespace_tokenizer_json()).unwrap(),
        )
        .unwrap();
        std::fs::write(cache.join("model.onnx"), vec![0xABu8; 512]).unwrap();
        let mgr = LearningRuntimeManager::new(LearningPaths::new(tmp.path()));
        match mgr.ensure_ready().await {
            Degraded { reason } => assert!(
                reason.contains("not loadable"),
                "reason must say the artifact is unloadable, got {reason}"
            ),
            Ready => panic!("512 non-ONNX bytes must never report Ready"),
        }
    }

    /// A real ONNX graph with a concrete but unsupported input width must not
    /// be reported Ready (P1/P2: width validation must reach the serving path).
    #[tokio::test]
    async fn learning_runtime_manager_ensure_ready_degrades_on_unsupported_input_width() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join(".cache").join("laya");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            cache.join("tokenizer.json"),
            serde_json::to_vec(&crate::laya::minimal_whitespace_tokenizer_json()).unwrap(),
        )
        .unwrap();
        let model = crate::laya::build_linear_onnx(&[1.0, 2.0, 3.0], 0.0);
        std::fs::write(cache.join("model.onnx"), model).unwrap();
        let mgr = LearningRuntimeManager::new(LearningPaths::new(tmp.path()));
        match mgr.ensure_ready().await {
            Degraded { reason } => {
                assert!(
                    reason.contains("input width 3"),
                    "reason must name the unsupported width, got {reason}"
                );
                assert!(
                    reason.contains("not a supported Laya feature width"),
                    "reason must explain rejection, got {reason}"
                );
            }
            Ready => panic!("width-3 model must never report Ready"),
        }
    }

    #[tokio::test]
    async fn learning_runtime_manager_ensure_ready_degrades_when_trainer_present_but_tokenizer_missing(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("laya-train"), b"#!/bin/sh\n").unwrap();
        let mgr = LearningRuntimeManager::new(LearningPaths::new(tmp.path()));
        let state = mgr.ensure_ready().await;
        match state {
            Degraded { reason } => assert!(
                reason.contains("tokenizer artifact missing"),
                "missing tokenizer must fail closed even with trainer present, got {reason}"
            ),
            Ready => panic!("missing tokenizer must fail closed, got Ready"),
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(bytes))
    }

    fn write_laya_bundle(
        dir: &Path,
        manifest: serde_json::Value,
        model_bytes: &[u8],
        calibration: Option<&str>,
    ) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("model.onnx"), model_bytes).unwrap();
        if let Some(cal) = calibration {
            std::fs::write(dir.join("calibration.json"), cal).unwrap();
        }
        // Required by load() fail-closed tokenizer contract.
        std::fs::write(
            dir.join("tokenizer.json"),
            serde_json::to_vec(&crate::laya::minimal_whitespace_tokenizer_json()).unwrap(),
        )
        .unwrap();
    }

    fn base_manifest(model_bytes: &[u8]) -> serde_json::Value {
        serde_json::json!({
            "embedder_id": "laya",
            "model_version": "v1",
            "model_sha256": sha256_hex(model_bytes),
        })
    }

    #[test]
    fn load_calibration_rejects_out_of_range_weight() {
        let dir = std::env::temp_dir().join(format!("ns-laya-cal-w-{}", uuid::Uuid::new_v4()));
        let model = b"fake";
        let cal = r#"{"weights":[1001.0,0,0,0,0,0],"bias":0.0,"temperature":1.0,"feature_schema":"laya_pair_v1","feature_names":["vector_similarity","unigram_jaccard","char_trigram_jaccard","token_containment","length_ratio","structural_match"]}"#;
        let mut manifest = base_manifest(model);
        manifest["calibration_sha256"] = serde_json::Value::String(sha256_hex(cal.as_bytes()));
        write_laya_bundle(&dir, manifest, model, Some(cal));
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &fixture_anchor(&dir),
        )
        .err()
        .expect("out-of-range weight must be rejected");
        assert!(format!("{err}").contains("weight[0] out of range"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_calibration_rejects_out_of_range_bias() {
        let dir = std::env::temp_dir().join(format!("ns-laya-cal-b-{}", uuid::Uuid::new_v4()));
        let model = b"fake";
        let cal = r#"{"weights":[0,0,0,0,0,0],"bias":-1001.0,"temperature":1.0,"feature_schema":"laya_pair_v1","feature_names":["vector_similarity","unigram_jaccard","char_trigram_jaccard","token_containment","length_ratio","structural_match"]}"#;
        let mut manifest = base_manifest(model);
        manifest["calibration_sha256"] = serde_json::Value::String(sha256_hex(cal.as_bytes()));
        write_laya_bundle(&dir, manifest, model, Some(cal));
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &fixture_anchor(&dir),
        )
        .err()
        .expect("out-of-range bias must be rejected");
        assert!(format!("{err}").contains("bias out of range"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_calibration_rejects_out_of_range_temperature() {
        let dir = std::env::temp_dir().join(format!("ns-laya-cal-t-{}", uuid::Uuid::new_v4()));
        let model = b"fake";
        let cal = r#"{"weights":[0,0,0,0,0,0],"bias":0.0,"temperature":101.0,"feature_schema":"laya_pair_v1","feature_names":["vector_similarity","unigram_jaccard","char_trigram_jaccard","token_containment","length_ratio","structural_match"]}"#;
        let mut manifest = base_manifest(model);
        manifest["calibration_sha256"] = serde_json::Value::String(sha256_hex(cal.as_bytes()));
        write_laya_bundle(&dir, manifest, model, Some(cal));
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &fixture_anchor(&dir),
        )
        .err()
        .expect("out-of-range temperature must be rejected");
        assert!(
            format!("{err}").contains("temperature out of range"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_rejects_calibration_without_manifest_hash() {
        let dir = std::env::temp_dir().join(format!("ns-laya-cal-nohash-{}", uuid::Uuid::new_v4()));
        let model = b"fake";
        let cal = r#"{"weights":[0,0,0,0,0,0],"bias":0.0,"temperature":1.0,"feature_schema":"laya_pair_v1","feature_names":["vector_similarity","unigram_jaccard","char_trigram_jaccard","token_containment","length_ratio","structural_match"]}"#;
        let manifest = base_manifest(model); // no calibration_sha256
        write_laya_bundle(&dir, manifest, model, Some(cal));
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &fixture_anchor(&dir),
        )
        .err()
        .expect("missing calibration_sha256 must be rejected");
        assert!(
            format!("{err}")
                .contains("Manifest missing or non-string calibration_sha256 for calibration.json"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_rejects_calibration_hash_mismatch() {
        let dir =
            std::env::temp_dir().join(format!("ns-laya-cal-badhash-{}", uuid::Uuid::new_v4()));
        let model = b"fake";
        let cal = r#"{"weights":[0,0,0,0,0,0],"bias":0.0,"temperature":1.0,"feature_schema":"laya_pair_v1","feature_names":["vector_similarity","unigram_jaccard","char_trigram_jaccard","token_containment","length_ratio","structural_match"]}"#;
        let mut manifest = base_manifest(model);
        manifest["calibration_sha256"] = serde_json::Value::String("00".repeat(32));
        write_laya_bundle(&dir, manifest, model, Some(cal));
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &fixture_anchor(&dir),
        )
        .err()
        .expect("bad calibration hash must be rejected");
        assert!(
            format!("{err}").contains("Manifest SHA-256 mismatch for calibration.json"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_rejects_declared_calibration_missing_from_disk() {
        // F-P3-5: a manifest declaring calibration_sha256 with no
        // calibration.json on disk must fail closed, never silently
        // downgrade to an uncalibrated bundle.
        let dir = std::env::temp_dir().join(format!(
            "ns-laya-cal-declared-missing-{}",
            uuid::Uuid::new_v4()
        ));
        let model = b"fake";
        let cal = r#"{"weights":[0,0,0,0,0,0],"bias":0.0,"temperature":1.0,"feature_schema":"laya_pair_v1","feature_names":["vector_similarity","unigram_jaccard","char_trigram_jaccard","token_containment","length_ratio","structural_match"]}"#;
        let mut manifest = base_manifest(model);
        manifest["calibration_sha256"] = serde_json::Value::String(sha256_hex(cal.as_bytes()));
        write_laya_bundle(&dir, manifest, model, None);
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &fixture_anchor(&dir),
        )
        .err()
        .expect("declared-but-missing calibration must be rejected");
        assert!(
            format!("{err}").contains("calibration.json is missing"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_rejects_declared_calibration_missing_from_disk_when_sha_key_is_non_string() {
        // Sourcery #823: a non-string calibration_sha256 key is still a
        // declaration; missing calibration.json must fail closed.
        let dir = std::env::temp_dir().join(format!(
            "ns-laya-cal-declared-missing-nonstr-{}",
            uuid::Uuid::new_v4()
        ));
        let model = b"fake";
        let mut manifest = base_manifest(model);
        manifest["calibration_sha256"] = serde_json::json!(true);
        write_laya_bundle(&dir, manifest, model, None);
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &fixture_anchor(&dir),
        )
        .err()
        .expect(
            "declared-but-missing calibration must be rejected even when sha key is non-string",
        );
        assert!(
            format!("{err}").contains("calibration.json is missing"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_rejects_manifest_calibration_temperature_mismatch() {
        let dir =
            std::env::temp_dir().join(format!("ns-laya-cal-mismatch-{}", uuid::Uuid::new_v4()));
        let model = b"fake";
        let cal = r#"{"weights":[0,0,0,0,0,0],"bias":0.0,"temperature":2.0,"feature_schema":"laya_pair_v1","feature_names":["vector_similarity","unigram_jaccard","char_trigram_jaccard","token_containment","length_ratio","structural_match"]}"#;
        let mut manifest = base_manifest(model);
        manifest["temperature"] = serde_json::json!(1.0);
        manifest["calibration_sha256"] = serde_json::Value::String(sha256_hex(cal.as_bytes()));
        write_laya_bundle(&dir, manifest, model, Some(cal));
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &fixture_anchor(&dir),
        )
        .err()
        .expect("manifest/calibration temperature mismatch must be rejected");
        assert!(
            format!("{err}").contains("Manifest/calibration temperature mismatch"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_accepts_consistent_manifest_and_calibration_temperature() {
        let dir = std::env::temp_dir().join(format!("ns-laya-cal-ok-{}", uuid::Uuid::new_v4()));
        let model = b"fake";
        let cal = r#"{"weights":[0,0,0,0,0,0],"bias":0.0,"temperature":1.5,"feature_schema":"laya_pair_v1","feature_names":["vector_similarity","unigram_jaccard","char_trigram_jaccard","token_containment","length_ratio","structural_match"]}"#;
        let mut manifest = base_manifest(model);
        manifest["temperature"] = serde_json::json!(1.5);
        manifest["calibration_sha256"] = serde_json::Value::String(sha256_hex(cal.as_bytes()));
        write_laya_bundle(&dir, manifest, model, Some(cal));
        let p = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &fixture_anchor(&dir),
        )
        .expect("consistent manifest+calibration temperature should load");
        assert!((p.temperature() - 1.5).abs() < f32::EPSILON);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_accepts_round_tripped_temperature_and_rejects_genuinely_different() {
        // 50.0 has ULP 2^-18 (~3.81e-6), which exceeds f32::EPSILON (~1.19e-7).
        // A lossy decimal round-trip can land one ULP away; that must validate.
        let dir =
            std::env::temp_dir().join(format!("ns-laya-temp-roundtrip-{}", uuid::Uuid::new_v4()));
        let model = b"fake";
        let mut manifest = base_manifest(model);
        let anchor = LayaTrustAnchor {
            model_sha256: sha256_hex(model),
            calibration_sha256: None,
            temperature: 50.0,
            model_version: "v1".to_string(),
            calibration_tier: CalibrationTier::ProxyInternal,
        };
        // One ULP above 50.0_f32.
        let round_tripped = 50.000004_f32;
        assert!(
            (round_tripped - 50.0_f32).abs() > f32::EPSILON,
            "fixture must exercise the old EPSILON failure mode"
        );
        manifest["temperature"] = serde_json::json!(round_tripped);
        write_laya_bundle(&dir, manifest.clone(), model, None);
        let p = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &anchor,
        )
        .expect("semantically equal round-tripped temperature should load");
        assert!((p.temperature() - 50.0).abs() < 1e-4);

        // Genuinely different temperature must still fail closed.
        let dir2 = std::env::temp_dir().join(format!("ns-laya-temp-diff-{}", uuid::Uuid::new_v4()));
        manifest["temperature"] = serde_json::json!(51.0);
        write_laya_bundle(&dir2, manifest, model, None);
        let err = LayaOnnxProvider::load(
            &dir2,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &anchor,
        )
        .err()
        .expect("genuinely different temperature must fail closed");
        assert!(
            format!("{err}").contains("Manifest temperature does not match external trust anchor"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn load_rejects_tampered_manifest_model_sha() {
        let dir = std::env::temp_dir().join(format!("ns-laya-anchor-sha-{}", uuid::Uuid::new_v4()));
        let model = b"fake";
        let mut manifest = base_manifest(model);
        let anchor = LayaTrustAnchor {
            model_sha256: sha256_hex(model),
            calibration_sha256: None,
            temperature: DEFAULT_LAYA_TEMPERATURE,
            model_version: "v1".to_string(),
            calibration_tier: CalibrationTier::ProxyInternal,
        };
        manifest["model_sha256"] = serde_json::Value::String("00".repeat(32));
        write_laya_bundle(&dir, manifest, model, None);
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &anchor,
        )
        .err()
        .expect("manifest model_sha256 tamper must not self-authenticate");
        assert!(
            format!("{err}").contains("Manifest model_sha256 does not match external trust anchor"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_rejects_tampered_manifest_temperature() {
        let dir =
            std::env::temp_dir().join(format!("ns-laya-anchor-temp-{}", uuid::Uuid::new_v4()));
        let model = b"fake";
        let mut manifest = base_manifest(model);
        let anchor = LayaTrustAnchor {
            model_sha256: sha256_hex(model),
            calibration_sha256: None,
            temperature: 1.0,
            model_version: "v1".to_string(),
            calibration_tier: CalibrationTier::ProxyInternal,
        };
        manifest["temperature"] = serde_json::json!(1.5);
        write_laya_bundle(&dir, manifest, model, None);
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &anchor,
        )
        .err()
        .expect("manifest temperature tamper must not override external pin");
        assert!(
            format!("{err}").contains("Manifest temperature does not match external trust anchor"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_rejects_tampered_manifest_calibration_tier() {
        let dir =
            std::env::temp_dir().join(format!("ns-laya-anchor-tier-{}", uuid::Uuid::new_v4()));
        let model = b"fake";
        let mut manifest = base_manifest(model);
        manifest["calibration_tier"] = serde_json::json!("GoldShipped");
        write_laya_bundle(&dir, manifest, model, None);
        let anchor = LayaTrustAnchor {
            model_sha256: sha256_hex(model),
            calibration_sha256: None,
            temperature: DEFAULT_LAYA_TEMPERATURE,
            model_version: "v1".to_string(),
            calibration_tier: CalibrationTier::ProxyInternal,
        };
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &anchor,
        )
        .err()
        .expect("a manifest cannot promote its own calibration tier");
        assert!(
            format!("{err}")
                .contains("Manifest calibration_tier does not match external trust anchor"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_rejects_tampered_manifest_model_version() {
        let dir = std::env::temp_dir().join(format!("ns-laya-anchor-ver-{}", uuid::Uuid::new_v4()));
        let model = b"fake";
        let mut manifest = base_manifest(model);
        manifest["model_version"] = serde_json::json!("candidate-7");
        write_laya_bundle(&dir, manifest, model, None);
        let anchor = LayaTrustAnchor {
            model_sha256: sha256_hex(model),
            calibration_sha256: None,
            temperature: DEFAULT_LAYA_TEMPERATURE,
            model_version: "v1".to_string(),
            calibration_tier: CalibrationTier::ProxyInternal,
        };
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &anchor,
        )
        .err()
        .expect("a manifest cannot promote its own model identity");
        assert!(
            format!("{err}")
                .contains("Manifest model_version does not match external trust anchor"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn anchored_policy_metadata_cannot_flip_may_block() {
        let dir =
            std::env::temp_dir().join(format!("ns-laya-anchor-block-{}", uuid::Uuid::new_v4()));
        let model = crate::laya::build_calibrated_linear_onnx(&[1.0; 6], 0.0);
        let anchor = LayaTrustAnchor {
            model_sha256: sha256_hex(&model),
            calibration_sha256: None,
            temperature: DEFAULT_LAYA_TEMPERATURE,
            model_version: "v1".to_string(),
            calibration_tier: CalibrationTier::ProxyInternal,
        };
        let manifest = serde_json::json!({
            "embedder_id": "laya",
            "model_version": "v1",
            "model_sha256": sha256_hex(&model),
            "calibration_tier": "Uncalibrated"
        });
        write_laya_bundle(&dir, manifest, &model, None);
        let p = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &anchor,
        )
        .expect("policy fields match the external anchor");
        assert_eq!(p.model_version(), "v1");
        assert_eq!(p.calibration_tier(), CalibrationTier::ProxyInternal);
        assert!(!p.may_block(Some("v1"), true));
        assert!(!p.may_block(Some("v2"), true));

        // Manifest-only edits claiming the active/different version and Gold
        // tier cannot flip may_block: load and fetch validation both refuse.
        let tampered = serde_json::json!({
            "embedder_id": "laya",
            "model_version": "v2",
            "model_sha256": sha256_hex(&model),
            "calibration_tier": "GoldShipped"
        });
        write_laya_bundle(&dir, tampered, &model, None);
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &anchor,
        )
        .err()
        .expect("tampered policy metadata must not load");
        assert!(
            format!("{err}").contains("does not match external trust anchor"),
            "{err}"
        );
        assert!(
            LayaOnnxProvider::validate_fetched_bundle(&dir, &anchor).is_err(),
            "fetch validation must reject the same tampered policy metadata"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_rejects_model_bytes_tamper_even_when_manifest_matches_model() {
        let dir =
            std::env::temp_dir().join(format!("ns-laya-anchor-model-{}", uuid::Uuid::new_v4()));
        let original = b"fake";
        let tampered = b"evil";
        let anchor = LayaTrustAnchor {
            model_sha256: sha256_hex(original),
            calibration_sha256: None,
            temperature: DEFAULT_LAYA_TEMPERATURE,
            model_version: "v1".to_string(),
            calibration_tier: CalibrationTier::ProxyInternal,
        };
        let manifest = base_manifest(tampered);
        write_laya_bundle(&dir, manifest, tampered, None);
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &anchor,
        )
        .err()
        .expect("self-consistent tampered manifest+model must fail external anchor");
        assert!(
            format!("{err}").contains("Model SHA-256 mismatch against external trust anchor"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_rejects_unanchored_calibration_self_consistent_with_manifest() {
        let dir = std::env::temp_dir().join(format!("ns-laya-anchor-cal-{}", uuid::Uuid::new_v4()));
        let model = b"fake";
        let cal = r#"{"weights":[0,0,0,0,0,0],"bias":0.0,"temperature":1.0,"feature_schema":"laya_pair_v1","feature_names":["vector_similarity","unigram_jaccard","char_trigram_jaccard","token_containment","length_ratio","structural_match"]}"#;
        let mut manifest = base_manifest(model);
        manifest["calibration_sha256"] = serde_json::Value::String(sha256_hex(cal.as_bytes()));
        write_laya_bundle(&dir, manifest, model, Some(cal));
        let anchor = LayaTrustAnchor {
            model_sha256: sha256_hex(model),
            calibration_sha256: None,
            temperature: 1.0,
            model_version: "v1".to_string(),
            calibration_tier: CalibrationTier::ProxyInternal,
        };
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &anchor,
        )
        .err()
        .expect("calibration must require an external pin, never manifest self-attestation");
        assert!(
            format!("{err}").contains("requires an external calibration_sha256 pin"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_rejects_gold_tier_manifest_missing_model_sha256() {
        let dir = std::env::temp_dir().join(format!("ns-laya-gold-nosha-{}", uuid::Uuid::new_v4()));
        let model = b"fake";
        let manifest = serde_json::json!({
            "embedder_id": "laya",
            "model_version": "v1",
            "calibration_tier": "GoldShipped"
        });
        write_laya_bundle(&dir, manifest, model, None);
        let err = LayaOnnxProvider::load(
            &dir,
            std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            &fixture_anchor(&dir),
        )
        .err()
        .expect("gold tier without model_sha256 must fail closed");
        assert!(
            format!("{err}").contains("missing required model_sha256"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_anchor_defaults_to_shipped_pin_and_validates_overrides() {
        let default_cfg = crate::config::DeduplicationConfig::default();
        let anchor = LayaTrustAnchor::from_config(&default_cfg).unwrap();
        assert_eq!(anchor.model_sha256, DEFAULT_LAYA_MODEL_SHA256);
        assert!(anchor.calibration_sha256.is_none());
        assert_eq!(anchor.temperature, DEFAULT_LAYA_TEMPERATURE);
        assert_eq!(anchor.model_version, DEFAULT_LAYA_MODEL_VERSION);
        assert_eq!(anchor.calibration_tier, DEFAULT_LAYA_CALIBRATION_TIER);

        let mut custom = default_cfg.clone();
        custom.laya_model_version = Some("candidate-7".to_string());
        custom.laya_calibration_tier = Some(CalibrationTier::Gold);
        let custom_anchor = LayaTrustAnchor::from_config(&custom).unwrap();
        assert_eq!(custom_anchor.model_version, "candidate-7");
        assert_eq!(custom_anchor.calibration_tier, CalibrationTier::Gold);

        let mut bad = default_cfg.clone();
        bad.laya_temperature = Some(0.0);
        assert!(LayaTrustAnchor::from_config(&bad).is_err());

        bad = default_cfg;
        bad.laya_model_version = Some("   ".to_string());
        assert!(LayaTrustAnchor::from_config(&bad).is_err());
    }
}
