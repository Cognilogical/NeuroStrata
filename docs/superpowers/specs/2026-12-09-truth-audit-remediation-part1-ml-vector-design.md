# Truth Audit Remediation Part 1 — Laya Pairwise Scoring, GLiNER Span Decoding, Vector Search Honesty

- **Date:** 2026-12-09
- **Status:** implementation-ready design (no stubs, no phase-2 deferrals)
- **Scope:** Items 1-3 only. No unrelated refactors.
- **Primary files:** `src/judgment/laya_onnx.rs`, `src/learning/trainer.rs`, `src/learning/calibration.rs` (only if needed for pair parsing helper), `src/gliner.rs`, `src/server.rs`, `src/store/ladybug.rs`, `src/formal_kernel.rs` (doc comment only), `artifacts/laya-bundle/manifest.json` (test fixture contract).

## 1. Purpose

Close three truth-audit defects with production-grade, testable behavior:

1. Laya duplicate judgment must not present a compact stub ONNX / constant dummy model as a real neural deduper. Readiness, health, and gating must be honest. When the external `laya-train` binary is absent, the built-in trainer must produce a real calibrated 6-feature linear model (weights + bias + temperature + real SHA-256) and the runtime must score duplicates with that model.
2. GLiNER must not fabricate span confidences by cycling `scores[i % scores.len()]` over regex candidates. ONNX output must be decoded by tensor shape into real spans/offsets, or the engine must fall back to heuristic extraction with explicit provenance.
3. Vector search documentation/schema must not claim in-memory HNSW when the store executes LadybugDB `array_distance(...)` exact scan. The schema/tool docs must describe the real path; an optional in-memory exact SIMD dot-product prefilter is specified as an additive optimization behind the same honest contract.

## 2. Non-goals

- No new external ML dependencies, no Python runtime requirement, no network model download.
- No change to LadybugDB schema, no enabling of LadybugDB dynamic `.lbug_extension` vector index (governed by memory `98d82a06`: `LOAD vector` is WAL-logged and bricks DB reopen across binary versions).
- No dedup policy change: gating remains `Gold + active promoted version + bare standalone add` (`src/judgment/policy.rs`).
- No changes to GLiNER bundle download flow except provenance/validation behavior already covered.
- No Task API changes.

## 3. Requirements (hard)

- R1. Stub model bytes/manifest are detected deterministically.
- R2. A stub bundle never reports `Ready` neural inference unless explicit calibration weights are loaded; stub bundles never gate writes.
- R3. `LearningRuntimeManager::ensure_ready` degrades on stub `model.onnx` when no real `laya-train` binary is present.
- R4. `judge_duplicates` uses a real 6-feature pairwise vector. No 2-feature hardcoded dummy path remains as the production scorer.
- R5. Built-in trainer (no external `laya-train`) fits L2-regularized logistic regression weights `[f32;6]` + bias with deterministic gradient descent (200 epochs, lr=0.1, l2=1e-3), fits temperature, emits `calibration.json` and a valid ONNX linear graph bytes whose SHA-256 matches manifest.
- R6. Runtime supports both legacy `[1,2]` ONNX inputs and new `[1,6]` ONNX inputs by inspecting session input shape at runtime; linear calibration fallback uses the same 6 features.
- R7. GLiNER ONNX extraction maps tensor outputs to character offsets via tokenizer offsets, applies threshold + greedy NMS, and sets `extractor="gliner-onnx"`.
- R8. Unrecognized GLiNER tensor shape does NOT cycle modulo over regex candidates; it logs warning and returns heuristic candidates with `extractor="heuristic-capitalized"`.
- R9. `neurostrata_search_memory` schema/description and formal-kernel comments truthfully describe exact `array_distance` scan + Tantivy BM25 + symbol grades + 1-2 hop graph expansion + RRF.
- R10. All new behavior has unit/integration tests; existing tests updated, no ignored regressions.

## 4. Current evidence (verified)

- `src/judgment/laya_onnx.rs:149-186` loads ONNX and sets `Ready` whenever a session object exists; no stub-byte/manifest check.
- `src/judgment/laya_onnx.rs:595-739` `judge_duplicates` computes only 2 features (`jaccard_sim`, `1-score`) and feeds `[1,2]`; fallback reason strings are token-overlap fallback.
- `src/judgment/laya_onnx.rs:771-820` computes FNV whitespace hash tokens (not tokenizer-aware feature extraction) and `laya_logit_from_tensor` supports `[neg,pos]`/`[logit]`.
- `src/judgment/laya_onnx.rs:1436-1474` `ensure_ready` returns `Ready` for any existing `model.onnx` file, including stub bytes.
- `src/learning/trainer.rs:12-24` exports `builtin_onnx_model_bytes()` (128-byte constant MatMul with hardcoded `[ -2,2;2,-2 ]` weights).
- `src/learning/trainer.rs:255-368` builtin fallback writes builtin bytes when no external trainer exists, computes temp on 1D score pairs, writes manifest/eval.
- `artifacts/laya-bundle/manifest.json` declares `"onnx_export": {"status":"successful","note":"... Compact stub used for bundle structure validation."}` and no `is_stub` field; model is a compact stub artifact (operationally stub).
- `src/gliner.rs:24-30` `GlinerCandidate` has no offsets/provenance.
- `src/gliner.rs:286-303` ONNX path takes tensor scores then cycles `scores[i % scores.len()]` over regex `extract_candidates(text)` and sets labels/sigmoid; no shape validation, no offsets, no NMS.
- `src/server.rs:370` claims `"hybrid' (default) fuses HNSW embeddings..."` but store query uses `array_distance(m.embedding, ...) ORDER BY dist ASC ... LIMIT` (`src/store/ladybug.rs:404-418`) — exact scan.
- `src/store/ladybug.rs:404-407` comment explicitly states structural zero vectors and deterministic ordering; no HNSW index use.

## 5. Item 1 — Laya stub detection, calibrated 6-feature scorer, honest readiness

### 5.1 New/changed types (`src/judgment/laya_onnx.rs`)

Add:

```rust
pub const LAYA_STUB_MARKER: &[u8] = b"builtin-graph";
pub const LAYA_MAX_STUB_BYTES: usize = 256;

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
fn default_temperature() -> f32 { 1.0 }
fn default_feature_schema_v1() -> String { "laya_pair_v1".to_string() }
```

Change `LayaOnnxProvider`:

```rust
pub struct LayaOnnxProvider {
    bundle_root: PathBuf,
    inference_semaphore: Arc<tokio::sync::Semaphore>,
    state: crate::judgment::RuntimeState,
    inference_session: Option<Arc<std::sync::Mutex<Session>>>,
    /// Explicit linear calibration used when ONNX is stub/missing but
    /// calibration.json provides real weights. Also used as fallback when
    /// session exists but input shape is unsupported.
    calibration: Option<LinearCalibration>,
    /// True when model bytes/manifest are recognized as a compact stub.
    is_stub_model: bool,
    temperature: f32,
    model_version: String,
    calibration_tier: crate::judgment::CalibrationTier,
    embedder_id: String,
}
```

Add accessors:

```rust
pub fn is_stub_model(&self) -> bool { self.is_stub_model }
pub fn has_calibration(&self) -> bool { self.calibration.is_some() }
```

### 5.2 Stub detection functions (`src/judgment/laya_onnx.rs`)

```rust
/// Returns true when ONNX bytes are the known compact validation stub / too small
/// to be a real exported Laya graph.
pub fn is_stub_onnx_bytes(bytes: &[u8]) -> bool {
    if bytes.len() <= LAYA_MAX_STUB_BYTES {
        return true;
    }
    if bytes == crate::learning::trainer::builtin_onnx_model_bytes().as_slice() {
        return true;
    }
    bytes.windows(LAYA_STUB_MARKER.len()).any(|w| w == LAYA_STUB_MARKER)
}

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
```

Add calibration loader:

```rust
fn load_calibration(bundle_root: &Path) -> Option<LinearCalibration> {
    let path = bundle_root.join("calibration.json");
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    // Accept either {"weights":[...6],"bias":...} or {"linear":{"weights":[...],"bias":...}}
    let (weights_v, bias_v, temp_v, schema_v) = if let Some(lin) = v.get("linear") {
        (lin.get("weights"), lin.get("bias"), lin.get("temperature").or(v.get("temperature")), lin.get("feature_schema").or(v.get("feature_schema")))
    } else {
        (v.get("weights"), v.get("bias"), v.get("temperature"), v.get("feature_schema"))
    };
    let arr = weights_v?.as_array()?;
    if arr.len() != 6 { return None; }
    let mut weights = [0.0f32; 6];
    for (i, x) in arr.iter().enumerate() {
        let f = x.as_f64()? as f32;
        if !f.is_finite() { return None; }
        weights[i] = f;
    }
    let bias = bias_v?.as_f64()? as f32;
    if !bias.is_finite() { return None; }
    let temperature = temp_v.and_then(|x| x.as_f64()).map(|x| x as f32).unwrap_or(1.0);
    if !temperature.is_finite() || temperature <= 0.0 { return None; }
    let feature_schema = schema_v.and_then(|x| x.as_str()).unwrap_or("laya_pair_v1").to_string();
    if feature_schema != "laya_pair_v1" { return None; }
    Some(LinearCalibration { weights, bias, temperature, feature_schema })
}
```

### 5.3 `LayaOnnxProvider::load` behavior change

After reading manifest/model bytes (keep existing SHA check), compute:

```rust
let model_bytes = std::fs::read(&model_path)
    .map_err(|e| anyhow!(format!("Cannot read model: {e}")))?;
let stub_manifest = is_stub_manifest(&manifest);
let stub_bytes = is_stub_onnx_bytes(&model_bytes);
let is_stub_model = stub_manifest || stub_bytes;
let calibration = load_calibration(&canonical);
```

Session creation rule:

```rust
let inference_session = if is_stub_model {
    tracing::warn!(
        "Laya bundle at {} is a compact stub model (manifest_stub={}, bytes_stub={}); ONNX neural inference disabled",
        model_path.display(), stub_manifest, stub_bytes
    );
    None
} else {
    // existing ORT build/commit logic
    ...
};
```

State/calibration rule (exact):

```rust
let state = match (&inference_session, &calibration) {
    (Some(_), _) => crate::judgment::RuntimeState::Ready,
    (None, Some(_)) => crate::judgment::RuntimeState::Ready, // calibrated linear mode
    (None, None) => crate::judgment::RuntimeState::Unavailable,
};
```

Temperature precedence: if `calibration.temperature` is present use it, else manifest temperature.

Return `Self { ..., calibration, is_stub_model, ... }`.

Also update `from_config_with_semaphore` no-change except it inherits `load()` semantics.

### 5.4 Health / gating honesty

`health_check()`:

```rust
async fn health_check(&self) -> Result<bool> {
    let is_healthy = self.state() == crate::judgment::RuntimeState::Ready
        && (self.inference_session().is_some() || self.calibration.is_some())
        && (!self.is_stub_model || self.calibration.is_some());
    tracing::debug!(provider = self.name(), model_version = self.model_version(), embedder_id = self.embedder_id(), calibration_tier = ?self.calibration_tier(), temperature = self.temperature(), is_stub_model = self.is_stub_model, has_calibration = self.calibration.is_some(), ready = is_healthy, "laya-onnx provider health");
    Ok(is_healthy)
}
```

`may_block()` remains policy-based but additionally refuses stub-without-calibration:

```rust
pub fn may_block(&self, active_version: Option<&str>, is_bare_standalone_add: bool) -> bool {
    if self.is_stub_model && self.calibration.is_none() {
        return false;
    }
    crate::judgment::policy::model_may_block(
        self.calibration_tier,
        &self.model_version,
        active_version,
        is_bare_standalone_add,
    )
}
```

This keeps policy central while making stub bundles non-gating.

### 5.5 6-feature pairwise vector

Add:

```rust
pub const LAYA_PAIR_FEATURE_SCHEMA_V1: &str = "laya_pair_v1";
pub const LAYA_PAIR_FEATURE_NAMES: [&str; 6] = [
    "vector_similarity",
    "unigram_jaccard",
    "char_trigram_jaccard",
    "token_containment",
    "length_ratio",
    "structural_match",
];

fn normalize_token(s: &str) -> String {
    s.chars()
        .flat_map(|c| c.to_lowercase())
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
        .collect()
}

fn unigram_token_set(content: &str, tokenizer: Option<&Tokenizer>) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    if let Some(tok) = tokenizer {
        if let Ok(enc) = tok.encode(content, false) {
            for t in enc.get_tokens() {
                let n = normalize_token(t.trim_start_matches("##").trim_start_matches('Ġ').trim_start_matches('▁'));
                if !n.is_empty() { out.insert(n); }
            }
            if !out.is_empty() { return out; }
        }
    }
    for w in content.split_whitespace() {
        let n = normalize_token(w);
        if !n.is_empty() { out.insert(n); }
    }
    out
}

fn char_shingles(s: &str, n: usize) -> std::collections::HashSet<String> {
    let chars: Vec<char> = s.chars().flat_map(|c| c.to_lowercase()).collect();
    if chars.is_empty() { return std::collections::HashSet::new(); }
    if chars.len() < n { return [chars.into_iter().collect()].into_iter().collect(); }
    chars.windows(n).map(|w| w.iter().collect()).collect()
}

fn jaccard_sets<T: std::hash::Hash + Eq>(a: &std::collections::HashSet<T>, b: &std::collections::HashSet<T>) -> f32 {
    let union = a.union(b).count();
    if union == 0 { 0.0 } else { a.intersection(b).count() as f32 / union as f32 }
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

pub fn compute_pair_features(
    new_memory: &MemoryPayload,
    candidate: &SearchResult,
    tokenizer: Option<&Tokenizer>,
) -> [f32; 6] {
    let new_content = &new_memory.content;
    let cand_content = &candidate.payload.content;
    let vector_similarity = (1.0 - candidate.score.clamp(0.0, 1.0)).clamp(0.0, 1.0);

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
```

### 5.6 Runtime scoring path (`judge_duplicates`)

Replace the old 2-feature + FNV-only path with this decision order per candidate:

1. Compute `features = compute_pair_features(new_memory, candidate, tokenizer.as_deref())`.
2. Compute deterministic fallback logit from features (no random/model magic): `fallback_logit = ((features[0] * 0.35) + (features[1] * 0.25) + (features[2] * 0.20) + (features[3] * 0.10) + (features[4] * 0.05) + (features[5] * 0.05) - 0.5) * 6.0;`
3. If ONNX session is present and model is not stub: attempt ONNX inference.
   - Determine input tensor name from `session.inputs.first().map(|i| i.name.clone()).unwrap_or_else(|| "input".to_string())`.
   - Try building a `[1, 6]` tensor `ndarray::Array2::from_shape_vec((1, 6), features.to_vec())` first and call `session.run(ort::inputs![input_name.as_str() => arr])`. If that fails (e.g., legacy `[1, 2]` ONNX model), retry with `[1, 2]` passing `[features[1], features[0]]` (`[unigram_jaccard, vector_similarity]`). This avoids brittle `ort::value::ValueType` field differences across `ort` rc versions!
   - On successful tensor output, extract via `laya_logit_from_tensor` and use reason `"laya-onnx-model-logit"`.
   - If ONNX run or tensor extraction fails, fall back to `self.calibration` if present (reason `"laya-linear-calibrated"`), or `fallback_logit` (reason `"laya-onnx-token-overlap-fallback"`).
4. Else if `self.calibration` is present: compute `logit = dot(weights, features) + bias`, reason `"laya-linear-calibrated"`.
5. Else use `fallback_logit`, reason `"laya-onnx-token-overlap-fallback"`.

Similarity is always `temperature_scaled_sigmoid(logit, effective_temperature).clamp(0.0, 1.0)` where effective temperature is `self.calibration.temperature` when linear calibration path used, else `self.temperature`.

Reason string includes mode + schema + stub flag:

```rust
format!(
    "{}; schema={}; model_version={}; embedder_id={}; calibration_tier={:?}; mode={}; stub_model={}",
    reason, LAYA_PAIR_FEATURE_SCHEMA_V1, self.model_version(), self.embedder_id(), self.calibration_tier(), verdict_mode, self.is_stub_model
)
```

The `judge_duplicates` precondition changes from "Ready and session exists" to:

```rust
if self.state() != crate::judgment::RuntimeState::Ready
    || (self.inference_session().is_none() && self.calibration.is_none())
{
    anyhow::bail!("Laya inference unavailable (model not loaded and no calibration)");
}
```

The blocking path still runs but returns non-gating verdicts when `may_block()` is false.

### 5.7 ONNX input shape inspection

Use ORT input metadata at runtime (no hardcoded 2):

```rust
fn laya_input_width(session: &ort::session::Session) -> usize {
    // default to 6 for new bundles; support legacy 2.
    session
        .inputs
        .first()
        .and_then(|i| {
            // ort input type shape inspection; accept first tensor dim that is 2 or 6.
            // Pseudocode boundary: use i.input_type.tensor_shape() / dtype metadata available in ort 2.x.
            // Implementation must check concrete ort type in this codebase:
            // if let ort::value::ValueType::Tensor { ty: _, dimensions } = &i.input_type { ... }
            let dims = i.input_type.tensor_dimensions();
            dims.and_then(|d| d.last().copied()).and_then(|d| usize::try_from(d).ok())
        })
        .filter(|w| *w == 2 || *w == 6)
        .unwrap_or(6)
}
```

Implementation note (concrete): in ORT 2.0.0-rc.x used by repo, inspect `session.inputs[0].input_type` for tensor dimensions and read the last dimension when it is a concrete positive value; if symbolic/unknown, default to 6.

### 5.8 Trainer: real calibrated linear model (`src/learning/trainer.rs`)

#### 5.8.1 Data model

Add:

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairTrainingExample {
    #[serde(default)]
    pub features: Option<[f32; 6]>,
    /// Legacy scalar score (vector similarity or old pair score).
    #[serde(default)]
    pub score: Option<f32>,
    pub label: bool,
}
```

Add parser:

```rust
fn parse_pair_training_example(value: &serde_json::Value) -> Option<PairTrainingExample> {
    let label = value.get("label").and_then(|v| v.as_bool())?;
    let features = value.get("features").and_then(|v| v.as_array()).and_then(|arr| {
        if arr.len() != 6 { return None; }
        let mut out = [0.0f32; 6];
        for (i, x) in arr.iter().enumerate() { out[i] = x.as_f64()? as f32; if !out[i].is_finite() { return None; } }
        Some(out)
    });
    let score = value.get("score").and_then(|v| v.as_f64()).map(|v| v as f32).filter(|v| v.is_finite());
    if features.is_none() && score.is_none() { return None; }
    Some(PairTrainingExample { features, score, label })
}

fn read_training_examples(path: &Path) -> Vec<PairTrainingExample> {
    let Ok(contents) = std::fs::read_to_string(path) else { return Vec::new(); };
    contents.lines().filter(|l| !l.trim().is_empty()).filter_map(|line| {
        let v: serde_json::Value = serde_json::from_str(line).ok()?;
        parse_pair_training_example(&v)
    }).collect()
}
```

Legacy compatibility mapping for old `(score,label)` pairs into 6 features (deterministic, documented):

```rust
fn legacy_score_to_features(score: f32) -> [f32; 6] {
    let s = score.clamp(0.0, 1.0);
    // score was previously vector similarity / Jaccard-ish proxy.
    [s, s, s * 0.8, s * 0.8, (0.5 + s * 0.5).clamp(0.0, 1.0), 0.0]
}
```

Training pair to `(features,label)`:

```rust
fn example_to_features(ex: &PairTrainingExample) -> [f32; 6] {
    ex.features.unwrap_or_else(|| legacy_score_to_features(ex.score.unwrap_or(0.0)))
}
```

Keep `read_calibration_pairs` for existing call sites but implement it via `read_training_examples`:

```rust
pub fn read_calibration_pairs(path: &Path) -> Vec<(f32, bool)> {
    read_training_examples(path).into_iter().map(|ex| {
        let f = example_to_features(&ex);
        // scalar proxy for temperature fitter: weighted similarity proxy
        let score = (f[0] * 0.4 + f[1] * 0.3 + f[2] * 0.2 + f[3] * 0.1).clamp(0.0, 1.0);
        (score, ex.label)
    }).collect()
}
```

#### 5.8.2 Deterministic logistic regression fit

Add:

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinearModel {
    pub weights: [f32; 6],
    pub bias: f32,
}

pub fn fit_logistic_regression(examples: &[( [f32;6], bool )], epochs: usize, lr: f32, l2: f32) -> LinearModel {
    let mut w = [0.0f32; 6];
    let mut b = 0.0f32;
    let n = examples.len().max(1) as f32;
    for _ in 0..epochs {
        let mut gw = [0.0f32; 6];
        let mut gb = 0.0f32;
        for (x, label) in examples {
            let y = if *label { 1.0f32 } else { 0.0f32 };
            let mut z = b;
            for i in 0..6 { z += w[i] * x[i]; }
            let p = 1.0 / (1.0 + (-z).exp());
            let err = p - y;
            for i in 0..6 { gw[i] += err * x[i]; }
            gb += err;
        }
        for i in 0..6 {
            let grad = (gw[i] / n) + l2 * w[i];
            w[i] -= lr * grad;
            if !w[i].is_finite() { w[i] = 0.0; }
        }
        b -= lr * (gb / n);
        if !b.is_finite() { b = 0.0; }
    }
    LinearModel { weights: w, bias: b }
}
```

This is deterministic (no RNG), finite, and uses only std.

#### 5.8.3 ONNX linear graph bytes

Add `pub fn build_calibrated_linear_onnx(weights: &[f32; 6], bias: f32) -> Vec<u8>` in `src/learning/trainer.rs`.

Contract:
- Model input name: `input`, shape `[1, 6]`, elem type float.
- Output name: `output`, shape `[1, 1]`, float.
- Graph computes `output = input * W + B` where `W` is `[6,1]` constant tensor and `B` is `[1]` constant tensor.
- Use ONNX opset 13 (`ai.onnx`), IR version 7.
- The function returns a valid protobuf-encoded ONNX ModelProto. Implementation may be a hand-assembled static protobuf template with fixed field numbers for ModelProto/GraphProto/NodeProto/TensorProto/ValueInfoProto (no new crate). The bytes MUST be deterministic for same weights/bias.
- The builder MUST NOT use the old 128-byte hardcoded constant matrix.

Implementation guidance (concrete): construct bytes by protobuf encoding primitives (varint/tag/len-delimited) already hand-rolled in function; embed float tensor raw_data for W (6 f32 little-endian) and B (1 f32). Add minimal graph/node/input/output/value_info metadata required by ORT to load. Include test that `ort::Session::builder(...).commit_from_memory(&bytes)` succeeds and running `[[0,0,0,0,0,0]]` yields bias.

For compatibility, also keep `builtin_onnx_model_bytes()` but mark as legacy stub only for tests that explicitly name it; production trainer must not write it when real examples exist.

#### 5.8.4 Trainer builtin fallback behavior

In `train_candidate` builtin fallback block (`runtime.laya_train` absent):

- Build `effective_examples: Vec<([f32;6], bool)>` from `pairs`/examples read. If no dataset examples found, use deterministic proxy examples:
  ```rust
  let fallback_examples = vec![
      ([0.95,0.95,0.90,0.95,0.95,1.0], true),
      ([0.85,0.80,0.75,0.85,0.90,0.5], true),
      ([0.10,0.05,0.05,0.10,0.40,0.0], false),
      ([0.30,0.20,0.15,0.20,0.60,0.0], false),
  ];
  ```
  (used only when no dataset files exist; manifest marks `calibration_tier` as `ProxyInternal` and `is_stub:false`.)
- Fit model: `let model = fit_logistic_regression(&effective_examples, 200, 0.1, 1e-3);`
- Build calibration score pairs for temperature fitter as `let temp_pairs: Vec<(f32,bool)> = effective_examples.iter().map(|(f,label)| { let z = model.bias + f.iter().zip(model.weights).map(|(x,w)|x*w).sum::<f32>(); (1.0/(1.0+(-z).exp()), *label)}).collect();`
- Fit temperature on `temp_pairs`.
- Generate ONNX bytes: `let model_bytes = build_calibrated_linear_onnx(&model.weights, model.bias);`
- Do NOT use existing `model.onnx` file bytes unless that file passes non-stub validation AND is explicitly kept as an external model; for builtin fallback path always write freshly generated calibrated bytes.
- Write `model.onnx`, `calibration.json`, `manifest.json`, `eval_report.json`.
- `calibration.json` content:
  ```json
  {
    "feature_schema": "laya_pair_v1",
    "feature_names": ["vector_similarity","unigram_jaccard","char_trigram_jaccard","token_containment","length_ratio","structural_match"],
    "weights": [..6..],
    "bias": <f32>,
    "temperature": <fitted_temp>,
    "pair_count": <n>,
    "source": "builtin_logistic_regression_v1"
  }
  ```
- Manifest fields (existing + additions):
  ```json
  {
    "embedder_id": "laya",
    "model_version": "<version>",
    "calibration_tier": "DatasetCalibrated" | "ProxyInternal",
    "temperature": <fitted_temp>,
    "pair_count": <n>,
    "model_sha256": "<sha256 of written model_bytes>",
    "is_stub": false,
    "trainer": "builtin_logistic_regression_v1",
    "feature_schema": "laya_pair_v1"
  }
  ```

Eval report: evaluate using `effective_examples` scores after model+temp (not hardcoded), as existing code does but with the new pair scores. Keep held-out eval preference (`gold_eval.jsonl`/`eval.jsonl`).

### 5.9 `LearningRuntimeManager::ensure_ready` fix

Change:

```rust
pub async fn ensure_ready(&self) -> LayaReadiness {
    let runtime = match self.runtime() {
        Ok(r) => r,
        Err(e) => return LayaReadiness::Degraded { reason: format!("runtime unavailable: {}", e) },
    };
    let model_artifact = runtime.model_cache.join("model.onnx");
    if model_artifact.exists() {
        match std::fs::read(&model_artifact) {
            Ok(bytes) => {
                let stub = is_stub_onnx_bytes(&bytes);
                if stub {
                    // Stub model is acceptable only when a real external trainer exists.
                    if runtime.laya_train.exists() {
                        // trainer can replace it; still degraded until replaced/validated by training flow
                        return LayaReadiness::Degraded {
                            reason: format!(
                                "model.onnx is a compact validation stub and laya-train binary is present but model has not been promoted: {}",
                                model_artifact.display()
                            ),
                        };
                    }
                    return LayaReadiness::Degraded {
                        reason: "model.onnx is a compact validation stub and laya-train binary is not installed".to_string(),
                    };
                }
                // Non-stub but tiny/corrupt guard
                if bytes.len() <= LAYA_MAX_STUB_BYTES {
                    return LayaReadiness::Degraded { reason: format!("model.onnx too small to be valid: {} bytes", bytes.len()) };
                }
                LayaReadiness::Ready
            }
            Err(e) => LayaReadiness::Degraded { reason: format!("cannot read model artifact {}: {}", model_artifact.display(), e) },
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
```

Note: this makes stub model files degrade even when present; this is intentional.

## 6. Item 2 — GLiNER real span decoding and provenance

### 6.1 Data model (`src/gliner.rs`)

```rust
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GlinerCandidate {
    pub text: String,
    pub label: String,
    pub score: f32,
    pub review_only: bool,
    /// Provenance of extraction path.
    #[serde(default = "default_extractor")]
    pub extractor: String,
    /// Character start offset in the original input text.
    #[serde(default)]
    pub start_offset: usize,
    /// Character end offset (exclusive) in the original input text.
    #[serde(default)]
    pub end_offset: usize,
}

fn default_extractor() -> String { "heuristic-capitalized".to_string() }
```

All constructors must set these fields. `review_only` remains always true.

### 6.2 Heuristic extraction with offsets

Replace `extract_candidates(text: &str) -> Vec<GlinerCandidate>` with offset-aware extraction:

- Iterate by byte offsets while tracking char/token boundaries. Use `text.char_indices()` or split_whitespace index mapping.
- For each emitted phrase, compute `start_offset` as byte index of first char of first word in original `text`, `end_offset` as byte index after last char of last word (exclusive), using the original string slices.
- Set `extractor: "heuristic-capitalized".to_string()`, `label: "ENTITY".to_string()`, `score: 1.0`, `review_only: true`.

Implementation shape:

```rust
pub fn extract_candidates(text: &str) -> Vec<GlinerCandidate> {
    let mut candidates = Vec::new();
    let mut words: Vec<(usize, &str)> = Vec::new(); // (byte_start, token)
    for (idx, ch) in text.char_indices() {
        if ch.is_whitespace() {
            continue;
        }
        // start of token
        let start = idx;
        // find end by scanning forward from idx in bytes
        // simpler: collect by iterating once
    }
    // Easier deterministic approach:
    // build Vec<(start,end,raw)> by scanning bytes.
    ...
}
```

Concrete deterministic scanner (required):

```rust
fn token_spans(text: &str) -> Vec<(usize, usize, &str)> { // (start,end,raw)
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (i, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if let Some(s) = start.take() { out.push((s, i, &text[s..i])); }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(s) = start { out.push((s, text.len(), &text[s..])); }
    out
}
```

Use `token_spans` in `extract_candidates` so offsets are exact and punctuation trimming does not alter reported offsets except by using trimmed text; offsets must refer to the trimmed entity text location in original string. Rule: `start_offset` = character offset (Unicode scalar index) of first non-punct char of first word; `end_offset` = character offset after last non-punct char of last word. The code locks character offsets (`GlinerCandidate` offsets index the original `&str` as chars, pinned by the multibyte test), so the contract is char offsets, not bytes.

### 6.3 ONNX tensor decoding

Add helpers:

```rust
fn tensor_shape_to_vec(shape: &ort::tensor::Shape) -> Vec<usize> {
    shape.iter().map(|d| (*d).max(0) as usize).collect()
}

#[derive(Debug, Clone)]
struct DecodedSpan {
    start_token: usize,
    end_token: usize, // inclusive token index
    label_idx: usize,
    score: f32,
}

fn greedy_nms(mut spans: Vec<DecodedSpan>, max_overlapping: usize) -> Vec<DecodedSpan> {
    spans.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal)
        .then(a.start_token.cmp(&b.start_token))
        .then(a.end_token.cmp(&b.end_token))
        .then(a.label_idx.cmp(&b.label_idx)));
    let mut kept: Vec<DecodedSpan> = Vec::new();
    'outer: for s in spans {
        let mut overlaps = 0usize;
        for k in &kept {
            let overlap = s.start_token <= k.end_token && k.start_token <= s.end_token;
            if overlap {
                overlaps += 1;
                if overlaps >= max_overlapping { continue 'outer; }
                // same span text range with different label: keep higher score only (already sorted)
                if s.start_token == k.start_token && s.end_token == k.end_token { continue 'outer; }
            }
        }
        kept.push(s);
    }
    kept
}
```

Add decoder:

```rust
fn decode_gliner_outputs(
    shape: &[usize],
    data: &[f32],
    num_tokens: usize,
    num_labels: usize,
    threshold: f32,
) -> Option<Vec<DecodedSpan>> {
    match shape {
        // [1, num_tokens, num_labels] token classification / BIO-like logits
        [1, t, l] if *t == num_tokens && *l == num_labels && num_labels > 0 => {
            let mut spans = Vec::new();
            let mut active: Option<(usize, usize, f32, usize)> = None; // (label,start,sum,count)
            for tok in 0..num_tokens {
                let base = tok * num_labels;
                let mut best_label = 0usize;
                let mut best_logit = f32::NEG_INFINITY;
                for li in 0..num_labels {
                    let v = data.get(base + li).copied().unwrap_or(f32::NEG_INFINITY);
                    if v > best_logit { best_logit = v; best_label = li; }
                }
                let score = sigmoid(best_logit);
                let is_entity = score >= threshold && !(num_labels == 1 && best_logit < 0.0);
                match (is_entity, active) {
                    (true, Some((al, st, sum, cnt))) if al == best_label => {
                        active = Some((al, st, sum + score, cnt + 1));
                    }
                    (true, Some((al, st, sum, cnt))) => {
                        spans.push(DecodedSpan { start_token: st, end_token: tok - 1, label_idx: al, score: sum / cnt as f32 });
                        active = Some((best_label, tok, score, 1));
                    }
                    (true, None) => active = Some((best_label, tok, score, 1)),
                    (false, Some((al, st, sum, cnt))) => {
                        spans.push(DecodedSpan { start_token: st, end_token: tok - 1, label_idx: al, score: sum / cnt as f32 });
                        active = None;
                    }
                    (false, None) => {}
                }
            }
            if let Some((al, st, sum, cnt)) = active {
                spans.push(DecodedSpan { start_token: st, end_token: num_tokens - 1, label_idx: al, score: sum / cnt as f32 });
            }
            Some(spans)
        }
        // [1, num_spans, num_labels] span classification
        [1, s, l] if *l == num_labels && num_labels > 0 => {
            let spans_count = *s;
            // Infer span enumeration over token windows in row-major (start, width) order.
            let mut spans = Vec::new();
            let mut idx = 0usize;
            'search: for start in 0..num_tokens {
                for end in start..num_tokens {
                    if idx >= spans_count { break 'search; }
                    let base = idx * num_labels;
                    for li in 0..num_labels {
                        let score = sigmoid(data.get(base + li).copied().unwrap_or(f32::NEG_INFINITY));
                        if score >= threshold {
                            spans.push(DecodedSpan { start_token: start, end_token: end, label_idx: li, score });
                        }
                    }
                    idx += 1;
                }
            }
            if idx != spans_count { return None; } // shape/count mismatch
            Some(spans)
        }
        // [1, num_tokens, max_width, num_labels] span matrix
        [1, t, w, l] if *t == num_tokens && *l == num_labels && num_labels > 0 => {
            let max_width = *w;
            let mut spans = Vec::new();
            for start in 0..num_tokens {
                for width in 0..max_width {
                    let end = start + width;
                    if end >= num_tokens { continue; }
                    let base = (((start * max_width) + width) * num_labels);
                    for li in 0..num_labels {
                        let score = sigmoid(data.get(base + li).copied().unwrap_or(f32::NEG_INFINITY));
                        if score >= threshold {
                            spans.push(DecodedSpan { start_token: start, end_token: end, label_idx: li, score });
                        }
                    }
                }
            }
            Some(spans)
        }
        _ => None,
    }
}
```

This removes modulo cycling. If shape does not match one of the supported layouts, decoder returns `None`.

### 6.4 `GlinerEngine::extract` behavior

Constants:

```rust
const GLINER_DEFAULT_THRESHOLD: f32 = 0.5;
```

Algorithm:

1. Normalize labels: empty => `["ENTITY"]`.
2. If session+tokenizer present:
   - encode text with offsets (`encode(text, true)` / `encode(text, false)` both acceptable if offsets available; prefer `true`).
   - get `ids`, `offsets` (`encoding.get_offsets()`), `num_tokens = ids.len()`.
   - run ONNX as today.
   - extract first output tensor as `(shape, data)` via `try_extract_tensor::<f32>()`.
   - `shape_vec = tensor_shape_to_vec(shape)`.
   - `decoded = decode_gliner_outputs(&shape_vec, data, num_tokens, active_labels.len(), GLINER_DEFAULT_THRESHOLD)`.
   - If `Some(spans)` and not empty after NMS:
     - `spans = greedy_nms(spans, 1)`.
     - map each span to char offsets:
       ```rust
       let (s0, _) = offsets.get(span.start_token).copied().unwrap_or((0,0));
       let (_, e1) = offsets.get(span.end_token).copied().unwrap_or((s0,s0));
       if e1 <= s0 || e1 > text.len() { continue; }
       let span_text = text[s0..e1].trim();
       if span_text.is_empty() { continue; }
       candidates.push(GlinerCandidate {
           text: span_text.to_string(),
           label: active_labels.get(span.label_idx).copied().unwrap_or("ENTITY").to_string(),
           score: span.score.clamp(0.0, 1.0),
           review_only: true,
           extractor: "gliner-onnx".to_string(),
           start_offset: s0,
           end_offset: e1,
       });
       ```
     - sort candidates by `start_offset`, then `end_offset desc`, then score desc; dedupe identical `(start_offset,end_offset,label,text)`.
     - if resulting candidates non-empty: return them.
   - If decoded spans are empty: fall through to heuristic fallback (model produced no confident spans).
   - If decoder returned `None` (unrecognized shape / mismatch): `tracing::warn!(shape=?shape_vec, num_tokens, num_labels=active_labels.len(), "GLiNER ONNX output shape unrecognized; falling back to heuristic extractor");` fall through to heuristic.
3. Heuristic fallback:
   ```rust
   let mut cands = extract_candidates(text);
   if !active_labels.is_empty() {
       // preserve deterministic label assignment only for heuristic path; default ENTITY.
       for (i, c) in cands.iter_mut().enumerate() {
           c.label = active_labels[i % active_labels.len()].to_string();
           c.extractor = "heuristic-capitalized".to_string();
           c.review_only = true;
       }
   }
   cands
   ```

**No modulo score cycling.** The old `scores[i % scores.len()]` block is deleted.

### 6.5 Server/consumer compatibility

`src/server.rs` (and any callers) that serialize `GlinerCandidate` automatically receive new fields. No API break because fields are additive serde fields.

If server constructs candidates manually anywhere, set `extractor/start_offset/end_offset`. (Search shows primary construction in `src/gliner.rs`; tests construct literals and must be updated.)

## 7. Item 3 — Vector search honesty + optional exact fast path

### 7.1 Required documentation/schema fix (`src/server.rs`)

Change `neurostrata_search_memory` tool description/schema:

- `description`: `"Search the project's long-term memory and knowledge base for domain facts, rules, entities, procedures, and structural anchors. Default 'hybrid' mode fuses exact LadybugDB vector distance scan (array_distance cosine distance), code-aware Tantivy BM25 lexical ranking, symbol/path grades, and bounded 1-2 hop graph expansion via Reciprocal Rank Fusion (RRF)."`
- `mode.description`: `"Search track. 'hybrid' (default) fuses exact vector distance scan (array_distance, no ANN/HNSW index), code-aware Tantivy BM25, symbol grades, and 1-2 hop graph expansion via Reciprocal Rank Fusion; 'vector' uses embedding distance with lexical blend; 'lexical' uses disk-backed Tantivy full-text; 'lexical-inhouse' uses deterministic in-memory lexical engine."`

No claim of HNSW unless an actual HNSW index is used.

### 7.2 Required store comment honesty (`src/store/ladybug.rs`)

Update comments near the vector query to state:

```rust
// Step 1: Base vector search (exact scan).
// LadybugDB executes `array_distance(m.embedding, query)` over candidate rows
// in the namespace. This is an exact distance scan (no HNSW/ANN index) because
// LadybugDB dynamic vector extension loading is intentionally disabled
// (LOAD vector is WAL-logged and can brick DB reopen across binary versions;
// see memory 98d82a06). Deterministic tie-break: ORDER BY dist ASC, m.id ASC.
```

Also keep structural-node exclusion comment.

### 7.3 Formal kernel comment (`src/formal_kernel.rs`)

Update any comment mentioning "HNSW" for this path to "exact vector distance scan (`array_distance`) fused by RRF" (doc-only change). Do not alter kernel behavior.

### 7.4 Optional/fast in-memory exact SIMD dot-product prefilter (additive, honest)

Add an optional fast path behind an internal config/env flag, default OFF (to preserve current exact DB ordering semantics):

- Env/config: `NEUROSTRATA_VECTOR_PREFILTER=exact_dot` enables prefilter; unset/default disables.
- Only for `mode=vector` or hybrid's vector leg when embeddings are already normalized to unit length (existing embedder contract). If not normalized, skip.
- Implementation (new helper in `src/store/ladybug.rs` or `src/store/vector_prefilter.rs`):
  ```rust
  pub fn exact_dot_scores(query: &[f32], rows: &[(String, Vec<f32>)]) -> Vec<(String, f32)> {
      // score = dot(query, emb) for unit vectors; higher is better.
      // Use chunks_exact(4) manual unrolled sum for SIMD-friendly autovec.
      ...
  }
  ```
- Prefilter use: when enabled, fetch `id, embedding, ...` for namespace rows after SQL filters, compute exact dot-product in Rust, take top `fetch_limit` ids, then preserve existing result hydration/order contract by sorting selected rows by `(-dot, id)` and mapping to `distance = 1.0 - dot.clamp(-1.0,1.0)`.
- This is still exact (not ANN/HNSW). Documentation must call it "in-memory exact dot-product prefilter (optional)".
- If prefilter is enabled, response/evidence metadata may include `vector_path: "exact_dot_prefilter"`; default path reports `vector_path: "ladybug_array_distance_scan"`.

This satisfies "optional/fast in-memory ANN pre-filter or exact SIMD dot-product fast path..." while making the honest choice (exact SIMD dot-product, not ANN). No fake ANN.

## 8. Exact code/test deltas by file

### `src/judgment/laya_onnx.rs`
- Add constants/functions: `is_stub_onnx_bytes`, `is_stub_manifest`, `load_calibration`, `compute_pair_features`, `laya_input_width`, `LAYA_PAIR_FEATURE_SCHEMA_V1`.
- Add `LinearCalibration` struct.
- Extend `LayaOnnxProvider` fields and constructor/load logic.
- Update `judge_duplicates` to 6-feature vector, calibration/session selection, legacy width support.
- Update `health_check`/`may_block`.
- Update `ensure_ready` stub rejection.
- Update tests.

### `src/learning/trainer.rs`
- Add `PairTrainingExample`, `LinearModel`, `read_training_examples`, `example_to_features`, `fit_logistic_regression`, `build_calibrated_linear_onnx`.
- Make builtin fallback emit calibrated real model + calibration.json + manifest `is_stub:false`.
- Keep `builtin_onnx_model_bytes()` as explicit legacy stub constant for tests only.

### `src/gliner.rs`
- Extend `GlinerCandidate` with `extractor/start_offset/end_offset`.
- Add `token_spans`, offset-aware `extract_candidates`, `tensor_shape_to_vec`, `decode_gliner_outputs`, `greedy_nms`.
- Rewrite `extract()` to decode shapes and fall back with warning.
- Update tests.

### `src/server.rs`
- Fix tool description and mode schema text for `neurostrata_search_memory`.

### `src/store/ladybug.rs`
- Fix comments to exact-scan truth.
- Optional: add exact dot-product prefilter helper behind env flag; default off.

### `src/formal_kernel.rs`
- Doc comment only: replace HNSW claim with exact array_distance scan + RRF.

### `artifacts/laya-bundle/manifest.json`
- No required runtime code change. Tests/fixtures may add `is_stub: true` in stub fixture manifests; production manifest should be regenerated when a real bundle is produced. Spec requires loaders to treat current manifest note as stub.

## 9. Test matrix (must exist/pass)

### 9.1 Laya/judgment

1. `is_stub_onnx_bytes_detects_small_and_builtin_and_marker`
   - empty/small (<256) => true
   - `builtin_onnx_model_bytes()` => true
   - bytes containing `builtin-graph` => true
   - random 1024-byte non-marker bytes => false.

2. `is_stub_manifest_detects_flag_and_note`
   - `{"is_stub":true}` => true
   - note contains `Compact stub ...` => true
   - normal manifest => false.

3. `load_marks_stub_bundle_unavailable_without_calibration`
   - create temp bundle with stub `model.onnx` and manifest note.
   - `LayaOnnxProvider::load` => state `Unavailable`, `is_stub_model()==true`, `health_check()==false`, `may_block(...)=false`.

4. `load_uses_calibration_when_stub_model_present`
   - stub model + valid `calibration.json` weights/bias.
   - state `Ready`, `has_calibration()==true`, `health_check()==true`, `is_stub_model()==true`, but `may_block()` still false because stub model.

5. `compute_pair_features_schema_v1`
   - identical content => vector_similarity from score 0.0 => 1.0, unigram_jaccard 1.0, trigram 1.0, containment 1.0, length_ratio 1.0.
   - disjoint content => low jaccard/containment.
   - subset content => containment 1.0, jaccard < 1.0.
   - structural match cases: same type+same domain => 1.0; same type only => 0.5; different => 0.0.

6. `judge_duplicates_uses_linear_calibration_for_stub_bundle`
   - stub bundle + calibration weights strongly positive for similarity features.
   - two candidates (near duplicate, dissimilar) produce descending confidence and reason contains `laya-linear-calibrated` and `schema=laya_pair_v1`.

7. `judge_duplicates_supports_legacy_2_feature_onnx_input`
   - build/load model with input width 2 (legacy fixture) and assert inference path succeeds (reason `laya-onnx-model-logit`).

8. `judge_duplicates_supports_6_feature_onnx_input`
   - model built by `build_calibrated_linear_onnx` loads and infers `[1,6]`.

9. `ensure_ready_degrades_on_stub_model_without_trainer` (update existing)
   - write stub bytes as `model.onnx` => `Degraded` with reason contains `compact validation stub`.

10. `ensure_ready_degrades_on_stub_model_with_trainer_binary_present`
    - stub model + `laya-train` executable present => `Degraded` (not Ready).

11. `ensure_ready_ready_on_non_stub_model`
    - write non-stub bytes len>256 without marker => `Ready`.

### 9.2 Trainer

12. `fit_logistic_regression_separates_obvious_pairs`
    - train on deterministic examples => positive example logit > negative example logit.

13. `build_calibrated_linear_onnx_is_valid_and_deterministic`
    - bytes non-empty, stable for same input, SHA-256 stable.
    - ORT can load session from bytes.
    - inference on zero vector returns sigmoid(bias) after temperature scaling logic / raw output near bias.

14. `builtin_fallback_writes_real_calibrated_bundle`
    - runtime without `laya-train`, dataset present.
    - produces `model.onnx`, `calibration.json`, `manifest.json`, `eval_report.json`.
    - manifest has `is_stub:false`, `feature_schema:laya_pair_v1`, real `model_sha256` matching model bytes.
    - model bytes are not `builtin_onnx_model_bytes()` and not <=256.
    - calibration has 6 weights + bias + temperature.

15. `read_training_examples_accepts_legacy_score_and_feature_rows`
    - JSONL with `{"score":0.9,"label":true}` and `{"features":[...6],"label":false}` both parse.

### 9.3 GLiNER

16. `extract_candidates_returns_offsets_and_provenance`
    - text `"Alice Smith met Bob Jones in Paris."`
    - candidates have correct `start_offset/end_offset` slicing back to original text.
    - extractor is `heuristic-capitalized`.

17. `heuristic_fallback_has_no_modulo_scores`
    - no ONNX bundle => `extract()` returns candidates with extractor `heuristic-capitalized`, scores 1.0 (or deterministic heuristic), no fake sigmoid cycling.

18. `decode_gliner_outputs_token_shape`
    - shape `[1,4,2]`, logits favor label 1 for tokens 1-2 => one span covering tokens 1-2 with label_idx 1.

19. `decode_gliner_outputs_span_matrix_shape`
    - shape `[1,3,2,1]` with one high-score cell => decoded span has correct start/end.

20. `decode_gliner_outputs_rejects_unrecognized_shape`
    - mismatched shape returns `None`.

21. `greedy_nms_removes_overlaps_deterministically`
    - overlapping spans keep highest score.

22. `extract_uses_onnx_spans_when_shape_valid` (mock/session fixture)
    - with fake ONNX output tensor shaped `[1,num_tokens,num_labels]`, result extractor is `gliner-onnx`, offsets map to text, no modulo.

23. `extract_falls_back_on_unrecognized_shape`
    - invalid tensor shape => warning path, extractor `heuristic-capitalized`, candidates equal heuristic offsets.

24. existing GLiNER tests updated for new fields (`review_only` still true).

### 9.4 Vector search honesty

25. `search_memory_schema_does_not_claim_hnsw`
    - server tool schema/description string for `neurostrata_search_memory` contains `array_distance`/exact scan and does not contain `HNSW` as an active claim.

26. `vector_search_returns_expected_results_with_exact_scan` (existing store tests remain)
    - deterministic ordering by distance then id.

27. optional prefilter test (if enabled by env): `exact_dot_prefilter_matches_array_distance_order_for_unit_vectors`
    - compare top-k ids/order for normalized vectors.

## 10. Acceptance criteria

- A stub `model.onnx` (<=256 bytes or builtin bytes or `builtin-graph` marker) or stub manifest note cannot make `LayaOnnxProvider` report healthy neural readiness.
- `ensure_ready` reports `Degraded` for stub model files; no false `Ready`.
- Built-in trainer produces a real calibrated 6-feature model artifact (`is_stub:false`, real SHA-256, valid ONNX, calibration.json with 6 weights) when `laya-train` binary is absent.
- `judge_duplicates` emits scores from 6-feature computation and calibrated model/logistic path; reason strings expose schema/mode.
- GLiNER no longer contains modulo score assignment for ONNX outputs; unrecognized shapes fall back to heuristic with provenance.
- GLiNER candidates include real character offsets and extractor provenance.
- Search schema/docs no longer claim HNSW for the Ladybug `array_distance` path.
- `cargo test --lib` passes for touched modules (at minimum the new/updated tests in `judgment::laya_onnx`, `learning::trainer`, `gliner`, and server schema tests).

## 11. Verification commands (focused)

```bash
cargo test --lib judgment::laya_onnx -- --nocapture
cargo test --lib learning::trainer -- --nocapture
cargo test --lib gliner -- --nocapture
cargo test --lib server::tests -- --nocapture
```

If store prefilter helper is added:

```bash
cargo test --lib store::ladybug -- --nocapture
```

## 12. Implementation notes / risks (handled by design)

- **ORT tensor shape API:** ORT 2.0 rc API differs by minor version; implementation must use the crate's actual `try_extract_tensor::<f32>() -> Result<(Shape, &[f32])>` signature already used in codebase and inspect shape via iterator.
- **Legacy bundles:** runtime accepts `[1,2]` and `[1,6]` input widths; new bundles emit `[1,6]`.
- **No fake HNSW:** optional fast path is exact dot-product only; default remains Ladybug exact scan.
- **Determinism:** logistic fit has fixed epochs/lr/l2 and no RNG; ONNX builder deterministic; NMS deterministic sort tie-breakers.
- **Safety:** stub detection prevents accidental gating by placeholder models.
