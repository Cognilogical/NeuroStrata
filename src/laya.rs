//! Shared Laya model contract used by both serving and training: the
//! `laya_pair_v1` feature schema, hand-rolled ONNX graph encoding/validation,
//! and active-manifest lookup. Keeping it outside both modules avoids a
//! judgment↔learning dependency and single-sources the feature names.
use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};

/// Canonical name of the 6-feature pairwise schema. A calibration file that
/// declares any other schema is not interpretable and is refused by the loader.
pub const LAYA_PAIR_FEATURE_SCHEMA_V1: &str = "laya_pair_v1";

/// Feature names in schema order; the trainer writes them into
/// `calibration.json` and the loader rejects any mismatch.
pub const LAYA_PAIR_FEATURE_NAMES: [&str; 6] = [
    "vector_similarity",
    "unigram_jaccard",
    "char_trigram_jaccard",
    "token_containment",
    "length_ratio",
    "structural_match",
];

/// Minimal whitespace WordLevel tokenizer JSON. Non-stub bundles must ship an
/// explicit tokenizer.json; a present-but-corrupt file is always fail-closed
/// (no silent whitespace downgrade), while the shipped stub bundle may omit it.
///
/// This tokenizer is the explicit contract for the whitespace feature path:
/// it is intentionally degenerate as a real WordLevel vocabulary (only
/// `<unk>`), so the loader recognizes this exact built-in artifact and uses
/// the whitespace tokenization path as authoritative for it. That keeps
/// ordinary words distinguishable (matching training/recording) while a real
/// supplied tokenizer remains authoritative over whitespace.
pub fn minimal_whitespace_tokenizer_json() -> serde_json::Value {
    serde_json::json!({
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
            "vocab": {"<unk>": 0},
            "unk_token": "<unk>"
        }
    })
}

/// True when `value` is the built-in minimal whitespace tokenizer emitted by
/// [`minimal_whitespace_tokenizer_json`]. This specific artifact is
/// semantically "whitespace tokenization" and must not be used as a real
/// WordLevel encoder (its only vocab entry is `<unk>`).
pub fn is_minimal_whitespace_tokenizer_json(value: &serde_json::Value) -> bool {
    *value == minimal_whitespace_tokenizer_json()
}

/// The local learning root: env override first, then the per-user data dir.
pub fn default_learning_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("NEUROSTRATA_LEARNING_DIR") {
        if !dir.trim().is_empty() {
            return Path::new(&dir).to_path_buf();
        }
    }
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("neurostrata")
        .join("learning")
}

/// Promoted (active) model version from the default learning root's
/// `active_manifest.json`. Reads the raw field so serving does not depend on
/// training-side types; absent, unreadable, or malformed manifests are None.
pub fn read_active_version() -> Option<String> {
    let root = default_learning_dir();
    let path = root.join("active_manifest.json");
    const MAX_ACTIVE_MANIFEST_BYTES: u64 = 1024 * 1024;
    match std::fs::metadata(&path) {
        Ok(meta) if meta.len() > MAX_ACTIVE_MANIFEST_BYTES => {
            tracing::warn!(
                "refusing to read {} ({} bytes exceeds {} byte cap)",
                path.display(),
                meta.len(),
                MAX_ACTIVE_MANIFEST_BYTES
            );
            return None;
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!("failed to stat {} ({e})", path.display());
            return None;
        }
    }
    let manifest = crate::learning::control::load_manifest(&root);
    manifest
        .active_version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

/// Legacy compact stub graph (128 bytes, `builtin-graph` marker) kept only
/// for stub-detection tests.
#[cfg(test)]
pub fn builtin_onnx_model_bytes() -> Vec<u8> {
    vec![
        0x08, 0x07, 0x3a, 0x7b, 0x0a, 0x1a, 0x0a, 0x05, 0x69, 0x6e, 0x70, 0x75, 0x74, 0x0a, 0x01,
        0x57, 0x12, 0x06, 0x6f, 0x75, 0x74, 0x70, 0x75, 0x74, 0x22, 0x06, 0x4d, 0x61, 0x74, 0x4d,
        0x75, 0x6c, 0x12, 0x0d, 0x62, 0x75, 0x69, 0x6c, 0x74, 0x69, 0x6e, 0x2d, 0x67, 0x72, 0x61,
        0x70, 0x68, 0x2a, 0x1b, 0x08, 0x02, 0x08, 0x02, 0x10, 0x01, 0x22, 0x10, 0x00, 0x00, 0x00,
        0xc0, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0xc0, 0x42, 0x01,
        0x57, 0x5a, 0x17, 0x0a, 0x05, 0x69, 0x6e, 0x70, 0x75, 0x74, 0x12, 0x0e, 0x0a, 0x0c, 0x08,
        0x01, 0x12, 0x08, 0x0a, 0x02, 0x08, 0x01, 0x0a, 0x02, 0x08, 0x02, 0x62, 0x18, 0x0a, 0x06,
        0x6f, 0x75, 0x74, 0x70, 0x75, 0x74, 0x12, 0x0e, 0x0a, 0x0c, 0x08, 0x01, 0x12, 0x08, 0x0a,
        0x02, 0x08, 0x01, 0x0a, 0x02, 0x08, 0x02, 0x42, 0x04, 0x0a, 0x00, 0x10, 0x0d,
    ]
}

// ── Hand-rolled ONNX protobuf encoding ────────────────────────────────────────
//
// The calibrated linear graph is a single `Gemm` node:
//   output[1,1] = input[1,6] * W[6,1] + B[1]
// Encoding protobuf primitives directly keeps the ONNX dependency surface at
// zero (no `prost`/`onnx` crate) while producing a real, ORT-loadable graph.

fn pb_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

fn pb_key(out: &mut Vec<u8>, field: u32, wire: u32) {
    pb_varint(out, ((field << 3) | wire) as u64);
}

fn pb_int(out: &mut Vec<u8>, field: u32, v: i64) {
    pb_key(out, field, 0);
    pb_varint(out, v as u64);
}

fn pb_bytes(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
    pb_key(out, field, 2);
    pb_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn pb_str(out: &mut Vec<u8>, field: u32, s: &str) {
    pb_bytes(out, field, s.as_bytes());
}

fn pb_msg(out: &mut Vec<u8>, field: u32, msg: &[u8]) {
    pb_bytes(out, field, msg);
}

/// TensorProto with float raw_data (field 9), dims packed (field 1).
fn onnx_tensor_proto(name: &str, dims: &[i64], data: &[f32]) -> Vec<u8> {
    let mut t = Vec::new();
    let mut packed_dims = Vec::new();
    for d in dims {
        pb_varint(&mut packed_dims, *d as u64);
    }
    pb_bytes(&mut t, 1, &packed_dims);
    pb_int(&mut t, 2, 1); // TensorProto.DataType.FLOAT
    pb_str(&mut t, 8, name);
    let mut raw = Vec::with_capacity(data.len() * 4);
    for f in data {
        raw.extend_from_slice(&f.to_le_bytes());
    }
    pb_bytes(&mut t, 9, &raw);
    t
}

/// ValueInfoProto for a float tensor with concrete dimensions.
fn onnx_value_info(name: &str, dims: &[i64]) -> Vec<u8> {
    let mut shape = Vec::new();
    for d in dims {
        let mut dim = Vec::new();
        pb_int(&mut dim, 1, *d);
        pb_msg(&mut shape, 1, &dim);
    }
    let mut tensor = Vec::new();
    pb_int(&mut tensor, 1, 1); // TensorProto.DataType.FLOAT
    pb_msg(&mut tensor, 2, &shape);
    let mut ty = Vec::new();
    pb_msg(&mut ty, 1, &tensor);
    let mut vi = Vec::new();
    pb_str(&mut vi, 1, name);
    pb_msg(&mut vi, 2, &ty);
    vi
}

/// Build real ONNX ModelProto bytes for `output = input * W + B`:
/// input `[1,6]` float, output `[1,1]` float, opset 13, IR version 7.
/// Deterministic for the same weights/bias; never the legacy stub matrix.
pub fn build_calibrated_linear_onnx(weights: &[f32; 6], bias: f32) -> Vec<u8> {
    build_linear_onnx(weights, bias)
}

/// Test-only 2-feature legacy graph (`input [1,2]`), used to prove the runtime
/// still accepts pre-schema bundles.
#[cfg(test)]
pub fn build_legacy_two_feature_onnx(weights: [f32; 2], bias: f32) -> Vec<u8> {
    build_linear_onnx(&weights, bias)
}

/// Width-generic linear graph: `output[1,1] = input[1,width] * W[width,1] + B[1]`.
pub(crate) fn build_linear_onnx(weights: &[f32], bias: f32) -> Vec<u8> {
    let width = weights.len() as i64;
    let w_tensor = onnx_tensor_proto("W", &[width, 1], weights);
    let b_tensor = onnx_tensor_proto("B", &[1], &[bias]);
    let input_info = onnx_value_info("input", &[1, width]);
    let output_info = onnx_value_info("output", &[1, 1]);

    let mut node = Vec::new();
    pb_str(&mut node, 1, "input");
    pb_str(&mut node, 1, "W");
    pb_str(&mut node, 1, "B");
    pb_str(&mut node, 2, "output");
    pb_str(&mut node, 3, "gemm");
    pb_str(&mut node, 4, "Gemm");

    let mut graph = Vec::new();
    pb_msg(&mut graph, 1, &node);
    pb_str(&mut graph, 2, LAYA_PAIR_FEATURE_SCHEMA_V1);
    pb_msg(&mut graph, 5, &w_tensor);
    pb_msg(&mut graph, 5, &b_tensor);
    pb_msg(&mut graph, 11, &input_info);
    pb_msg(&mut graph, 12, &output_info);

    let mut opset = Vec::new();
    pb_int(&mut opset, 2, 13);

    let mut model = Vec::new();
    pb_int(&mut model, 1, 7); // ir_version
    pb_str(&mut model, 2, "neurostrata");
    pb_str(&mut model, 3, "1.0.0"); // producer_version
    pb_str(&mut model, 4, "ai.neurostrata"); // domain
    pb_str(
        &mut model,
        6,
        "NeuroStrata calibrated linear pair scorer over the laya_pair_v1 feature schema.",
    );
    pb_msg(&mut model, 8, &opset);
    pb_msg(&mut model, 7, &graph);
    pb_msg(
        &mut model,
        14,
        &onnx_metadata_prop("feature_schema", LAYA_PAIR_FEATURE_SCHEMA_V1),
    );
    pb_msg(
        &mut model,
        14,
        &onnx_metadata_prop("feature_names", &LAYA_PAIR_FEATURE_NAMES.join(",")),
    );
    model
}

/// MetadataPropsEntry `{key: 1, value: 2}` carried by ModelProto field 14.
fn onnx_metadata_prop(key: &str, value: &str) -> Vec<u8> {
    let mut entry = Vec::new();
    pb_str(&mut entry, 1, key);
    pb_str(&mut entry, 2, value);
    entry
}

// ── Structural ONNX graph validation ─────────────────────────────────────────

#[derive(Default)]
struct ProtoFields<'a> {
    varint_fields: Vec<(u32, u64)>,
    len_fields: Vec<(u32, &'a [u8])>,
}

impl<'a> ProtoFields<'a> {
    fn varint(&self, n: u32) -> Option<u64> {
        self.varint_fields
            .iter()
            .find(|(f, _)| *f == n)
            .map(|(_, v)| *v)
    }
    fn count_varint_field(&self, n: u32) -> usize {
        self.varint_fields.iter().filter(|(f, _)| *f == n).count()
    }
    fn first_len_field(&self, n: u32) -> Option<&'a [u8]> {
        self.len_fields
            .iter()
            .find(|(f, _)| *f == n)
            .map(|(_, b)| *b)
    }
    fn count_len_field(&self, n: u32) -> usize {
        self.len_fields.iter().filter(|(f, _)| *f == n).count()
    }
    fn all_len_fields(&self, n: u32) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.len_fields
            .iter()
            .filter(move |(f, _)| *f == n)
            .map(|(_, b)| *b)
    }
}

fn read_varint(buf: &[u8]) -> Option<(u64, &[u8])> {
    let mut val: u64 = 0;
    for i in 0..10 {
        let b = *buf.get(i)?;
        let payload = (b & 0x7f) as u64;
        // 10th byte carries only bit 63 of u64; higher payload bits overflow.
        if i == 9 && (payload & !0x01) != 0 {
            return None;
        }
        val |= payload << (i * 7);
        if b & 0x80 == 0 {
            // Reject non-canonical overlong encodings: a terminal 0x00 after a
            // continuation byte means the value fit in fewer bytes.
            if i > 0 && payload == 0 {
                return None;
            }
            return Some((val, &buf[i + 1..]));
        }
    }
    None
}

fn scan_proto_fields(mut buf: &[u8]) -> std::result::Result<ProtoFields<'_>, String> {
    const MAX_PROTO_FIELDS: usize = 100_000;
    let mut out = ProtoFields::default();
    while !buf.is_empty() {
        if out.varint_fields.len() + out.len_fields.len() >= MAX_PROTO_FIELDS {
            return Err("too many proto fields".to_string());
        }
        let (tag, rest) = read_varint(buf).ok_or_else(|| "truncated tag".to_string())?;
        buf = rest;
        let field = (tag >> 3) as u32;
        let wire = (tag & 7) as u8;
        if field == 0 {
            return Err("invalid field 0".to_string());
        }
        match wire {
            0 => {
                let (value, rest) =
                    read_varint(buf).ok_or_else(|| "truncated varint".to_string())?;
                out.varint_fields.push((field, value));
                buf = rest;
            }
            1 => {
                if buf.len() < 8 {
                    return Err("truncated fixed64".to_string());
                }
                buf = &buf[8..];
            }
            2 => {
                let (len, rest) = read_varint(buf).ok_or_else(|| "truncated length".to_string())?;
                let len = usize::try_from(len).map_err(|_| "length overflow".to_string())?;
                if rest.len() < len {
                    return Err("truncated length-delimited field".to_string());
                }
                out.len_fields.push((field, &rest[..len]));
                buf = &rest[len..];
            }
            5 => {
                if buf.len() < 4 {
                    return Err("truncated fixed32".to_string());
                }
                buf = &buf[4..];
            }
            _ => return Err(format!("unsupported wire type {wire}")),
        }
    }
    Ok(out)
}

fn reject_duplicate_singular(
    fields: &ProtoFields<'_>,
    varint_fields: &[u32],
    len_fields: &[u32],
    context: &str,
) -> Result<()> {
    for &n in varint_fields {
        if fields.count_varint_field(n) > 1 {
            return Err(anyhow!("{context} has duplicate singular field {n}"));
        }
    }
    for &n in len_fields {
        if fields.count_len_field(n) > 1 {
            return Err(anyhow!("{context} has duplicate singular field {n}"));
        }
    }
    Ok(())
}

fn utf8_field<'a>(fields: &ProtoFields<'a>, n: u32, label: &str) -> Result<Option<&'a str>> {
    match fields.first_len_field(n) {
        None => Ok(None),
        Some(bytes) => {
            let text =
                std::str::from_utf8(bytes).map_err(|_| anyhow!("{label} is not valid UTF-8"))?;
            Ok(Some(text))
        }
    }
}

/// Validate ONNX bytes against Laya's structural graph contract.
///
/// Every graph must carry a positive `ir_version`, at least one opset import,
/// a graph with nodes/inputs/outputs, named inputs and outputs, a non-empty
/// `op_type` and at least one output on each node, and matching
/// `feature_schema`/`feature_names` metadata when those entries are present.
/// Duplicate singular protobuf fields are rejected so validation cannot read
/// a different occurrence than protobuf/ORT runtime semantics.
///
/// A single-node compact graph must be a `Gemm` with data/weight/bias inputs,
/// weight and bias initializers, and `feature_schema=laya_pair_v1`. Multi-node
/// exported graphs are checked for protobuf structure only: they use the
/// exporter's op set and need no schema metadata; their input shape is
/// validated when the ORT session loads the model.
///
/// Fail closed: malformed, truncated, empty, or contract-violating graphs are
/// rejected without relying on size thresholds or stub marker substrings.
pub fn validate_laya_onnx_graph_structure(bytes: &[u8]) -> Result<()> {
    let top = scan_proto_fields(bytes).map_err(|e| anyhow!("invalid ONNX protobuf: {e}"))?;
    reject_duplicate_singular(&top, &[1, 5], &[2, 3, 4, 6, 7], "ONNX model")?;
    let ir_version = top
        .varint(1)
        .ok_or_else(|| anyhow!("ONNX model missing ir_version"))?;
    if ir_version == 0 {
        return Err(anyhow!("ONNX model ir_version must be positive"));
    }
    let mut saw_opset = false;
    for opset_bytes in top.all_len_fields(8) {
        let opset = scan_proto_fields(opset_bytes)
            .map_err(|e| anyhow!("invalid ONNX opset_import protobuf: {e}"))?;
        reject_duplicate_singular(&opset, &[2], &[1], "ONNX opset_import")?;
        let version = opset
            .varint(2)
            .ok_or_else(|| anyhow!("ONNX opset_import missing version"))?;
        if version == 0 {
            return Err(anyhow!("ONNX opset_import version must be positive"));
        }
        saw_opset = true;
    }
    if !saw_opset {
        return Err(anyhow!("ONNX model missing opset_import"));
    }

    let graph_bytes = top
        .first_len_field(7)
        .ok_or_else(|| anyhow!("ONNX model missing graph"))?;
    let graph =
        scan_proto_fields(graph_bytes).map_err(|e| anyhow!("invalid ONNX graph protobuf: {e}"))?;
    reject_duplicate_singular(&graph, &[], &[2, 10], "ONNX graph")?;

    // GraphProto.name is optional in the ONNX schema; validate UTF-8 only
    // when present.
    let _ = utf8_field(&graph, 2, "ONNX graph name")?;

    let node_count = graph.count_len_field(1);
    let input_count = graph.count_len_field(11);
    let output_count = graph.count_len_field(12);
    if node_count == 0 || input_count == 0 || output_count == 0 {
        return Err(anyhow!(
            "ONNX graph missing required structure (nodes={node_count}, inputs={input_count}, outputs={output_count})"
        ));
    }

    for value_info_bytes in graph.all_len_fields(11).chain(graph.all_len_fields(12)) {
        let value_info = scan_proto_fields(value_info_bytes)
            .map_err(|e| anyhow!("invalid ONNX value_info protobuf: {e}"))?;
        reject_duplicate_singular(&value_info, &[], &[1, 2, 3], "ONNX value_info")?;
        let name = utf8_field(&value_info, 1, "ONNX graph input/output name")?
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| anyhow!("ONNX graph input/output missing name"))?;
        let _ = name;
    }

    let mut single_node_op: Option<String> = None;
    let mut single_node_input_names: Vec<String> = Vec::new();
    for node_bytes in graph.all_len_fields(1) {
        let node = scan_proto_fields(node_bytes)
            .map_err(|e| anyhow!("invalid ONNX node protobuf: {e}"))?;
        reject_duplicate_singular(&node, &[], &[3, 4, 6, 7], "ONNX node")?;
        let op_type = utf8_field(&node, 4, "ONNX node op_type")?
            .map(str::trim)
            .filter(|op| !op.is_empty())
            .ok_or_else(|| anyhow!("ONNX node missing op_type"))?;
        if node.count_len_field(2) == 0 {
            return Err(anyhow!("ONNX node missing output"));
        }
        if node_count == 1 {
            single_node_op = Some(op_type.to_string());
            single_node_input_names = node
                .all_len_fields(1)
                .map(|b| {
                    std::str::from_utf8(b)
                        .map(str::to_string)
                        .map_err(|_| anyhow!("ONNX node input name is not valid UTF-8"))
                })
                .collect::<Result<Vec<_>>>()?;
        }
    }

    let mut initializer_names: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    for init_bytes in graph.all_len_fields(5) {
        let init = scan_proto_fields(init_bytes)
            .map_err(|e| anyhow!("invalid ONNX initializer protobuf: {e}"))?;
        // TensorProto: dims (1) and float_data (4) are repeated; only
        // data_type (2), name (8) and raw_data (9) are singular.
        reject_duplicate_singular(&init, &[2], &[8, 9], "ONNX initializer")?;
        if let Some(name) = utf8_field(&init, 8, "ONNX initializer name")? {
            let name = name.trim();
            if !name.is_empty() {
                initializer_names.insert(name.to_string());
            }
        }
    }

    let expected_feature_names = LAYA_PAIR_FEATURE_NAMES.join(",");
    let mut feature_schema: Option<String> = None;
    for entry_bytes in top.all_len_fields(14) {
        let entry = scan_proto_fields(entry_bytes)
            .map_err(|e| anyhow!("invalid ONNX metadata_props protobuf: {e}"))?;
        reject_duplicate_singular(&entry, &[], &[1, 2], "ONNX metadata_props entry")?;
        let key = utf8_field(&entry, 1, "ONNX metadata key")?
            .ok_or_else(|| anyhow!("ONNX metadata_props entry missing key"))?;
        let value = utf8_field(&entry, 2, "ONNX metadata value")?
            .ok_or_else(|| anyhow!("ONNX metadata_props entry missing value"))?;
        match key {
            "feature_schema" => {
                if value != LAYA_PAIR_FEATURE_SCHEMA_V1 {
                    return Err(anyhow!(
                        "ONNX metadata feature_schema must be {LAYA_PAIR_FEATURE_SCHEMA_V1}, got {value:?}"
                    ));
                }
                feature_schema = Some(value.to_string());
            }
            "feature_names" if value != expected_feature_names => {
                return Err(anyhow!(
                    "ONNX metadata feature_names must match {expected_feature_names:?}, got {value:?}"
                ));
            }
            _ => {}
        }
    }

    if node_count == 1 {
        let op_type = single_node_op.as_deref().unwrap_or_default();
        if op_type != "Gemm" {
            return Err(anyhow!(
                "single-node ONNX graph op must be Gemm, got {op_type:?}"
            ));
        }
        if single_node_input_names.len() < 3 {
            return Err(anyhow!(
                "single-node Gemm must declare data, weight, and bias inputs"
            ));
        }
        let w_name = single_node_input_names
            .get(1)
            .map(String::as_str)
            .unwrap_or("");
        let b_name = single_node_input_names
            .get(2)
            .map(String::as_str)
            .unwrap_or("");
        if w_name.trim().is_empty() || b_name.trim().is_empty() {
            return Err(anyhow!(
                "single-node Gemm weight/bias input names must be non-empty"
            ));
        }
        if !initializer_names.contains(w_name) || !initializer_names.contains(b_name) {
            return Err(anyhow!(
                "single-node Gemm weight/bias inputs must reference graph initializers by name (weight={w_name:?}, bias={b_name:?})"
            ));
        }
        if feature_schema.is_none() {
            return Err(anyhow!(
                "ONNX model missing metadata_props feature_schema={LAYA_PAIR_FEATURE_SCHEMA_V1}"
            ));
        }
    }
    Ok(())
}

/// Returns true when ONNX bytes are not a structurally valid Laya graph
/// (stub, malformed, truncated, random, or missing the graph contract).
pub fn is_stub_onnx_bytes(bytes: &[u8]) -> bool {
    validate_laya_onnx_graph_structure(bytes).is_err()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model_without_graph_name() -> Vec<u8> {
        let model = build_calibrated_linear_onnx(&[1.0; 6], 0.0);
        let top = scan_proto_fields(&model).expect("valid model");
        let mut out = Vec::new();
        for (field, value) in &top.varint_fields {
            pb_int(&mut out, *field, *value as i64);
        }
        for (field, bytes) in &top.len_fields {
            if *field == 7 {
                let graph = scan_proto_fields(bytes).expect("valid graph");
                let mut graph_without_name = Vec::new();
                for (graph_field, graph_bytes) in &graph.len_fields {
                    if *graph_field == 2 {
                        continue;
                    }
                    pb_bytes(&mut graph_without_name, *graph_field, graph_bytes);
                }
                pb_msg(&mut out, 7, &graph_without_name);
            } else {
                pb_bytes(&mut out, *field, bytes);
            }
        }
        out
    }

    #[test]
    fn validate_accepts_graph_without_optional_name() {
        let bytes = model_without_graph_name();
        validate_laya_onnx_graph_structure(&bytes).expect("GraphProto.name is optional in ONNX");
    }

    fn rebuild_with_graph(model: &[u8], edit: impl FnOnce(&ProtoFields<'_>) -> Vec<u8>) -> Vec<u8> {
        let top = scan_proto_fields(model).expect("valid model");
        let graph_bytes = top.first_len_field(7).expect("model has graph");
        let graph = scan_proto_fields(graph_bytes).expect("valid graph");
        let new_graph = edit(&graph);
        let mut out = Vec::new();
        for (field, value) in &top.varint_fields {
            pb_int(&mut out, *field, *value as i64);
        }
        for (field, bytes) in &top.len_fields {
            if *field == 7 {
                pb_msg(&mut out, 7, &new_graph);
            } else {
                pb_bytes(&mut out, *field, bytes);
            }
        }
        out
    }

    #[test]
    fn validate_rejects_duplicate_singular_fields() {
        let valid = build_calibrated_linear_onnx(&[1.0; 6], 0.0);
        validate_laya_onnx_graph_structure(&valid).expect("baseline model must validate");

        // A second ir_version (7 then 0): first-wins validation would accept.
        let mut duplicate_ir = valid.clone();
        pb_int(&mut duplicate_ir, 1, 0);
        let err = validate_laya_onnx_graph_structure(&duplicate_ir)
            .expect_err("duplicate ir_version must be rejected");
        assert!(
            err.to_string().contains("duplicate singular"),
            "unexpected error: {err}"
        );

        // A second graph field after a compliant first graph: runtime
        // last-wins semantics would execute the other graph.
        let top = scan_proto_fields(&valid).expect("valid model");
        let graph = top.first_len_field(7).expect("model has graph");
        let mut duplicate_graph = valid.clone();
        pb_msg(&mut duplicate_graph, 7, graph);
        let err = validate_laya_onnx_graph_structure(&duplicate_graph)
            .expect_err("duplicate graph field must be rejected");
        assert!(
            err.to_string().contains("duplicate singular"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_rejects_weightless_or_inputless_single_gemm() {
        let valid = build_calibrated_linear_onnx(&[1.0; 6], 0.0);
        let weightless = rebuild_with_graph(&valid, |graph| {
            let mut out = Vec::new();
            for (field, value) in &graph.varint_fields {
                pb_int(&mut out, *field, *value as i64);
            }
            for (field, bytes) in &graph.len_fields {
                if *field != 5 {
                    pb_bytes(&mut out, *field, bytes);
                }
            }
            out
        });
        let err = validate_laya_onnx_graph_structure(&weightless)
            .expect_err("single Gemm without weight/bias initializers is a stub");
        assert!(
            err.to_string().contains("initializers"),
            "unexpected error: {err}"
        );

        let fewer_inputs = rebuild_with_graph(&valid, |graph| {
            let mut out = Vec::new();
            for (field, value) in &graph.varint_fields {
                pb_int(&mut out, *field, *value as i64);
            }
            for (field, bytes) in &graph.len_fields {
                if *field == 1 {
                    let node = scan_proto_fields(bytes).expect("node");
                    let mut node_out = Vec::new();
                    for (nf, nv) in &node.varint_fields {
                        pb_int(&mut node_out, *nf, *nv as i64);
                    }
                    let mut kept_inputs = 0usize;
                    for (nf, nb) in &node.len_fields {
                        if *nf == 1 {
                            if kept_inputs < 2 {
                                pb_bytes(&mut node_out, *nf, nb);
                                kept_inputs += 1;
                            }
                        } else {
                            pb_bytes(&mut node_out, *nf, nb);
                        }
                    }
                    pb_bytes(&mut out, 1, &node_out);
                } else {
                    pb_bytes(&mut out, *field, bytes);
                }
            }
            out
        });
        let err = validate_laya_onnx_graph_structure(&fewer_inputs)
            .expect_err("single Gemm without data/weight/bias inputs is a stub");
        assert!(
            err.to_string().contains("inputs"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_rejects_gemm_with_unrelated_initializer_names() {
        let valid = build_calibrated_linear_onnx(&[1.0; 6], 0.0);
        let unrelated = rebuild_with_graph(&valid, |graph| {
            let mut out = Vec::new();
            for (field, value) in &graph.varint_fields {
                pb_int(&mut out, *field, *value as i64);
            }
            for (field, bytes) in &graph.len_fields {
                if *field == 5 {
                    let init = scan_proto_fields(bytes).expect("init");
                    let mut init_out = Vec::new();
                    for (nf, nb) in &init.len_fields {
                        if *nf == 8 {
                            let name = std::str::from_utf8(nb).unwrap_or("");
                            let replacement = match name {
                                "W" => "not_W",
                                "B" => "not_B",
                                _ => name,
                            };
                            pb_str(&mut init_out, 8, replacement);
                        } else {
                            pb_bytes(&mut init_out, *nf, nb);
                        }
                    }
                    for (nf, nv) in &init.varint_fields {
                        pb_int(&mut init_out, *nf, *nv as i64);
                    }
                    pb_bytes(&mut out, 5, &init_out);
                } else {
                    pb_bytes(&mut out, *field, bytes);
                }
            }
            out
        });
        let err = validate_laya_onnx_graph_structure(&unrelated)
            .expect_err("Gemm with unrelated initializer names must be rejected");
        assert!(
            err.to_string()
                .contains("must reference graph initializers by name"),
            "unexpected error: {err}"
        );

        validate_laya_onnx_graph_structure(&valid).expect("valid Gemm must still pass");
    }

    #[test]
    fn validate_accepts_multi_node_exported_graph_without_schema_metadata() {
        // Multi-node exporters use their own op set and need no
        // feature_schema metadata; the documented contract pins this
        // exception instead of pretending the compact Gemm check applies.
        let mut node1 = Vec::new();
        pb_str(&mut node1, 1, "x");
        pb_str(&mut node1, 1, "w");
        pb_str(&mut node1, 2, "h");
        pb_str(&mut node1, 4, "MatMul");
        let mut node2 = Vec::new();
        pb_str(&mut node2, 1, "h");
        pb_str(&mut node2, 2, "y");
        pb_str(&mut node2, 4, "CustomExportOp");
        let mut graph = Vec::new();
        pb_msg(&mut graph, 1, &node1);
        pb_msg(&mut graph, 1, &node2);
        pb_msg(&mut graph, 11, &onnx_value_info("x", &[1, 6]));
        pb_msg(&mut graph, 12, &onnx_value_info("y", &[1, 1]));
        let mut opset = Vec::new();
        pb_int(&mut opset, 2, 13);
        let mut model = Vec::new();
        pb_int(&mut model, 1, 7);
        pb_msg(&mut model, 8, &opset);
        pb_msg(&mut model, 7, &graph);
        validate_laya_onnx_graph_structure(&model)
            .expect("multi-node exported graph without schema metadata must validate");
    }

    #[test]
    fn validate_accepts_repeated_node_attributes_and_rejects_duplicate_node_domain() {
        let mut node = Vec::new();
        pb_str(&mut node, 1, "x");
        pb_str(&mut node, 2, "h");
        pb_str(&mut node, 4, "Gemm");
        // Attribute (field 5) is repeated: a legitimate node may carry
        // alpha and transB attributes and must still validate.
        let mut alpha = Vec::new();
        pb_str(&mut alpha, 1, "alpha");
        pb_msg(&mut node, 5, &alpha);
        let mut trans_b = Vec::new();
        pb_str(&mut trans_b, 1, "transB");
        pb_msg(&mut node, 5, &trans_b);
        let mut second = Vec::new();
        pb_str(&mut second, 1, "h");
        pb_str(&mut second, 2, "y");
        pb_str(&mut second, 4, "CustomExportOp");

        let graph_with_node = |node: &[u8]| {
            let mut graph = Vec::new();
            pb_msg(&mut graph, 1, node);
            pb_msg(&mut graph, 1, &second);
            pb_msg(&mut graph, 11, &onnx_value_info("x", &[1, 6]));
            pb_msg(&mut graph, 12, &onnx_value_info("y", &[1, 1]));
            let mut opset = Vec::new();
            pb_int(&mut opset, 2, 13);
            let mut model = Vec::new();
            pb_int(&mut model, 1, 7);
            pb_msg(&mut model, 8, &opset);
            pb_msg(&mut model, 7, &graph);
            model
        };
        validate_laya_onnx_graph_structure(&graph_with_node(&node))
            .expect("a node with two repeated attributes must validate");

        let mut duplicate_domain = node.clone();
        pb_str(&mut duplicate_domain, 7, "ai.onnx");
        pb_str(&mut duplicate_domain, 7, "ai.onnx");
        let err = validate_laya_onnx_graph_structure(&graph_with_node(&duplicate_domain))
            .expect_err("duplicate singular node domain must be rejected");
        assert!(
            err.to_string().contains("duplicate singular"),
            "unexpected error: {err}"
        );

        let mut duplicate_doc_string = node.clone();
        pb_str(&mut duplicate_doc_string, 6, "first");
        pb_str(&mut duplicate_doc_string, 6, "second");
        let err = validate_laya_onnx_graph_structure(&graph_with_node(&duplicate_doc_string))
            .expect_err("duplicate singular node doc_string must be rejected");
        assert!(
            err.to_string().contains("duplicate singular"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn read_varint_rejects_non_canonical_overlong_encodings() {
        // value 0 encoded as 0x80 0x00 (overlong)
        assert!(
            read_varint(&[0x80, 0x00]).is_none(),
            "overlong zero must be rejected"
        );
        // value 1 encoded as 0x81 0x00
        assert!(
            read_varint(&[0x81, 0x00]).is_none(),
            "overlong 1 must be rejected"
        );
        // value 127 canonical
        assert_eq!(read_varint(&[0x7f]).unwrap().0, 127);
        // value 128 canonical (0x80 0x01)
        assert_eq!(read_varint(&[0x80, 0x01]).unwrap().0, 128);
        // 10th byte with overflow payload bits must be rejected
        let overflow = [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x02];
        assert!(
            read_varint(&overflow).is_none(),
            "overflow 10th byte must be rejected"
        );
    }

    #[test]
    fn single_node_gemm_rejects_initializer_name_mismatch() {
        // Build a Gemm whose inputs name W/B but initializers are named X/Y.
        let w_tensor = onnx_tensor_proto("X", &[6, 1], &[0.0; 6]);
        let b_tensor = onnx_tensor_proto("Y", &[1], &[0.0]);
        let input_info = onnx_value_info("input", &[1, 6]);
        let output_info = onnx_value_info("output", &[1, 1]);

        let mut node = Vec::new();
        pb_str(&mut node, 1, "input");
        pb_str(&mut node, 1, "W");
        pb_str(&mut node, 1, "B");
        pb_str(&mut node, 2, "output");
        pb_str(&mut node, 3, "gemm");
        pb_str(&mut node, 4, "Gemm");

        let mut graph = Vec::new();
        pb_msg(&mut graph, 1, &node);
        pb_msg(&mut graph, 5, &w_tensor);
        pb_msg(&mut graph, 5, &b_tensor);
        pb_msg(&mut graph, 11, &input_info);
        pb_msg(&mut graph, 12, &output_info);

        let mut opset = Vec::new();
        pb_int(&mut opset, 2, 13);
        let mut model = Vec::new();
        pb_int(&mut model, 1, 7);
        pb_msg(&mut model, 8, &opset);
        pb_msg(&mut model, 7, &graph);
        pb_msg(
            &mut model,
            14,
            &onnx_metadata_prop("feature_schema", LAYA_PAIR_FEATURE_SCHEMA_V1),
        );
        pb_msg(
            &mut model,
            14,
            &onnx_metadata_prop("feature_names", &LAYA_PAIR_FEATURE_NAMES.join(",")),
        );

        let err = validate_laya_onnx_graph_structure(&model)
            .expect_err("Gemm with unlinked initializer names must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("reference graph initializers by name"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn validator_rejects_missing_op_type_missing_output_and_bad_metadata() {
        let graph_with_node = |node: &[u8]| {
            let mut graph = Vec::new();
            pb_msg(&mut graph, 1, node);
            pb_msg(&mut graph, 11, &onnx_value_info("input", &[1, 6]));
            pb_msg(&mut graph, 12, &onnx_value_info("output", &[1, 6]));
            let mut opset = Vec::new();
            pb_int(&mut opset, 2, 13);
            let mut model = Vec::new();
            pb_int(&mut model, 1, 7);
            pb_msg(&mut model, 8, &opset);
            pb_msg(&mut model, 7, &graph);
            model
        };
        // missing op_type
        let mut node = Vec::new();
        pb_str(&mut node, 1, "input");
        pb_str(&mut node, 2, "output");
        let err = validate_laya_onnx_graph_structure(&graph_with_node(&node))
            .expect_err("missing op_type must reject");
        assert!(err.to_string().contains("missing op_type"), "{err}");

        // missing output
        let mut node = Vec::new();
        pb_str(&mut node, 1, "input");
        pb_str(&mut node, 4, "Identity");
        let err = validate_laya_onnx_graph_structure(&graph_with_node(&node))
            .expect_err("missing output must reject");
        assert!(err.to_string().contains("missing output"), "{err}");

        // Gemm missing metadata schema
        let w = onnx_tensor_proto("W", &[6, 1], &[0.0; 6]);
        let b = onnx_tensor_proto("B", &[1], &[0.0]);
        let mut node = Vec::new();
        pb_str(&mut node, 1, "input");
        pb_str(&mut node, 1, "W");
        pb_str(&mut node, 1, "B");
        pb_str(&mut node, 2, "output");
        pb_str(&mut node, 4, "Gemm");
        let mut graph = Vec::new();
        pb_msg(&mut graph, 1, &node);
        pb_msg(&mut graph, 5, &w);
        pb_msg(&mut graph, 5, &b);
        pb_msg(&mut graph, 11, &onnx_value_info("input", &[1, 6]));
        pb_msg(&mut graph, 12, &onnx_value_info("output", &[1, 1]));
        let mut opset = Vec::new();
        pb_int(&mut opset, 2, 13);
        let mut model = Vec::new();
        pb_int(&mut model, 1, 7);
        pb_msg(&mut model, 8, &opset);
        pb_msg(&mut model, 7, &graph);
        let err = validate_laya_onnx_graph_structure(&model)
            .expect_err("missing feature_schema metadata must reject");
        assert!(err.to_string().contains("feature_schema"), "{err}");
    }
}
