//! GLiNER-style entity candidate emitter (review-only, deterministic).
//!
//! Per spec `docs/superpowers/specs/2026-10-28-gliner-review-only-candidates-design.md`.
//! Module path: `src/gliner.rs` (spec line 10). Not in dedup/guard/routing paths.
//!
//! Constraints met:
//! - Core module, no feature gate; GlinerEngine bundle loaded on demand
//! - All candidates `review_only = true`, never auto-promoted
//! - Deterministic extraction with exact character offsets and provenance
//! - Real ONNX span decoding; unrecognized shapes fall back to the heuristic
//! - Local-first ONNX bundle loading with SHA-256 verification

use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;
use ndarray::Array2;
use ort::session::Session;
use ort::value::TensorRef;
use sha2::{Digest, Sha256};
use tokenizers::Tokenizer;

/// Default span-confidence threshold for decoded ONNX outputs.
const GLINER_DEFAULT_THRESHOLD: f32 = 0.5;

fn default_extractor() -> String {
    "heuristic-capitalized".to_string()
}

/// A review-only GLiNER-style entity candidate emitted from text.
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

/// Check if a character is punctuation that terminates a phrase.
fn is_punct(c: char) -> bool {
    matches!(
        c,
        ',' | '.' | ';' | ':' | '!' | '?' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}'
    )
}

/// Strip leading/trailing punctuation from a word.
/// Returns empty string if all punctuation.
fn strip_punct(word: &str) -> String {
    let chars: Vec<char> = word.chars().collect();
    let len = chars.len();
    if len == 0 {
        return String::new();
    }
    // Find first non-punct char
    let mut start = 0;
    while start < len && is_punct(chars[start]) {
        start += 1;
    }
    // Find last non-punct char
    let mut end = len;
    while end > start && is_punct(chars[end - 1]) {
        end -= 1;
    }
    if start >= end {
        String::new()
    } else {
        chars[start..end].iter().collect()
    }
}

/// Whether a raw token ends with punctuation (should end phrase after this word).
fn ends_with_punct(raw: &str) -> bool {
    raw.chars().last().map(is_punct).unwrap_or(false)
}

/// Byte spans `(start, end, raw)` of whitespace-delimited tokens, in order.
/// These are byte coordinates into `text` exactly as passed: nothing here
/// normalizes the input or remaps offsets.
fn token_spans(text: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (i, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if let Some(s) = start.take() {
                out.push((s, i, &text[s..i]));
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(s) = start {
        out.push((s, text.len(), &text[s..]));
    }
    out
}

/// Trimmed span of one raw token: `(start, end, stripped_text)` in original
/// byte coordinates, or `None` when the token is punctuation-only.
fn trimmed_span(raw_start: usize, raw: &str) -> Option<(usize, usize, String)> {
    let stripped = strip_punct(raw);
    if stripped.is_empty() {
        return None;
    }
    let lead: usize = raw
        .chars()
        .take_while(|c| is_punct(*c))
        .map(char::len_utf8)
        .sum();
    let trail: usize = raw
        .chars()
        .rev()
        .take_while(|c| is_punct(*c))
        .map(char::len_utf8)
        .sum();
    Some((raw_start + lead, raw_start + raw.len() - trail, stripped))
}

/// Map every byte position of `text` to its character (Unicode scalar) index.
/// Positions inside a multibyte scalar map to that scalar's index; callers only
/// index char boundaries (tokenizer and `char_indices` offsets are boundaries).
fn char_index_by_byte(text: &str) -> Vec<usize> {
    let mut map = vec![0usize; text.len() + 1];
    let mut chars = 0usize;
    for (byte, ch) in text.char_indices() {
        map[byte] = chars;
        for slot in &mut map[byte + 1..byte + ch.len_utf8()] {
            *slot = chars;
        }
        chars += 1;
    }
    map[text.len()] = chars;
    map
}

/// Extract capitalised entity-candidate phrases from text.
///
/// Multi-word phrases: consecutive capitalised words (first char uppercase)
/// are grouped into a single phrase. Phrase terminates on:
///   - non-capitalised word
///   - punctuation-only token
///   - word ending with punctuation (phrase includes that word, then stops)
///   - end of input
///
/// All candidates are review-only (`review_only = true`) and carry exact
/// character offsets into the original text plus extractor provenance.
/// Contract: offsets index `text` exactly as passed (Unicode scalar indices).
/// A caller whose model pipeline normalizes text before extraction owns the
/// mapping back; this function never sees or undoes that normalization.
pub fn extract_candidates(text: &str) -> Vec<GlinerCandidate> {
    let mut candidates = Vec::new();
    let tokens = token_spans(text);
    let char_index = char_index_by_byte(text);
    let mut i = 0;

    while i < tokens.len() {
        let (raw_start, _, raw) = tokens[i];
        let Some((word_start, word_end, word)) = trimmed_span(raw_start, raw) else {
            i += 1;
            continue;
        };

        // Capitalised if first char is ASCII uppercase.
        let is_cap = word
            .chars()
            .next()
            .map(|c| c.is_ascii_uppercase())
            .unwrap_or(false);
        if !is_cap {
            i += 1;
            continue;
        }

        // Build a multi-word phrase of consecutive capitalised words.
        let mut phrase = word;
        let start_offset = word_start;
        let mut end_offset = word_end;
        let mut j = i + 1;

        // If first word ends with punctuation, phrase ends here.
        if !ends_with_punct(raw) {
            while j < tokens.len() {
                let (next_raw_start, _, next_raw) = tokens[j];

                // Stop if next token is entirely punctuation.
                if next_raw.chars().all(is_punct) {
                    break;
                }

                let Some((_next_start, next_end, next)) = trimmed_span(next_raw_start, next_raw)
                else {
                    j += 1;
                    continue;
                };

                let next_is_cap = next
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_uppercase())
                    .unwrap_or(false);
                if !next_is_cap {
                    break;
                }

                phrase.push(' ');
                phrase.push_str(&next);
                end_offset = next_end;

                // If this word ends with punctuation, include it but end phrase.
                if ends_with_punct(next_raw) {
                    j += 1;
                    break;
                }

                j += 1;
            }
        }

        candidates.push(GlinerCandidate {
            text: phrase,
            label: "ENTITY".to_string(),
            score: 1.0,
            review_only: true,
            extractor: default_extractor(),
            start_offset: char_index[start_offset],
            end_offset: char_index[end_offset],
        });

        i = j;
    }

    candidates
}

/// Verify `bundle_dir/model.onnx` SHA-256 against `expected_model_sha256` (hex).
/// Returns `Ok(true)` if match, `Ok(false)` if mismatch, `Err` on I/O error.
pub fn verify_bundle_sha256(bundle_dir: &Path, expected_model_sha256: &str) -> Result<bool> {
    let model_path = bundle_dir.join("model.onnx");
    let bytes = std::fs::read(&model_path)
        .map_err(|e| anyhow::anyhow!("Cannot read model.onnx in {:?}: {}", bundle_dir, e))?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let actual = hex::encode(hasher.finalize());
    Ok(actual.eq_ignore_ascii_case(expected_model_sha256))
}

/// Convert an ORT tensor shape (deref'd `[i64]`) to concrete `usize` dims.
/// Negative/unknown dims clamp to 0 so decoders can reject them explicitly.
fn tensor_shape_to_vec(shape: &[i64]) -> Vec<usize> {
    shape.iter().map(|d| (*d).max(0) as usize).collect()
}

/// One span decoded from ONNX logits.
#[derive(Debug, Clone, PartialEq)]
struct DecodedSpan {
    start_token: usize,
    /// Inclusive token index.
    end_token: usize,
    label_idx: usize,
    score: f32,
}

/// Deterministic greedy non-maximum suppression over decoded spans.
fn greedy_nms(mut spans: Vec<DecodedSpan>, max_overlapping: usize) -> Vec<DecodedSpan> {
    spans.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.start_token.cmp(&b.start_token))
            .then(a.end_token.cmp(&b.end_token))
            .then(a.label_idx.cmp(&b.label_idx))
    });
    let mut kept: Vec<DecodedSpan> = Vec::new();
    'outer: for s in spans {
        let mut overlaps = 0usize;
        for k in &kept {
            let overlap = s.start_token <= k.end_token && k.start_token <= s.end_token;
            if overlap {
                overlaps += 1;
                if overlaps >= max_overlapping {
                    continue 'outer;
                }
                // Same span text range with different label: keep higher score
                // only (already sorted).
                if s.start_token == k.start_token && s.end_token == k.end_token {
                    continue 'outer;
                }
            }
        }
        kept.push(s);
    }
    kept
}

/// Decode ONNX logits into spans for the layouts GLiNER-style models emit.
/// Returns `None` when the shape is not one of the supported layouts.
fn decode_gliner_outputs(
    shape: &[usize],
    data: &[f32],
    num_tokens: usize,
    num_labels: usize,
    threshold: f32,
) -> Option<Vec<DecodedSpan>> {
    // Zero tokens cannot be a successful decode and `num_labels == 0` has no
    // spans to emit; reject both before any layout match can accept them.
    if num_tokens == 0 || num_labels == 0 {
        return None;
    }
    let triangular_windows = num_tokens
        .checked_add(1)
        .and_then(|n| num_tokens.checked_mul(n))
        .map(|product| product / 2);
    match shape {
        // [1, num_tokens, num_labels] token classification / BIO-like logits
        [1, t, l] if *t == num_tokens && *l == num_labels => {
            let mut spans = Vec::new();
            let mut active: Option<(usize, usize, f32, usize)> = None; // (label, start, sum, count)
            for tok in 0..num_tokens {
                let base = tok * num_labels;
                let mut best_label = 0usize;
                let mut best_logit = f32::NEG_INFINITY;
                for li in 0..num_labels {
                    let v = data.get(base + li).copied().unwrap_or(f32::NEG_INFINITY);
                    if v > best_logit {
                        best_logit = v;
                        best_label = li;
                    }
                }
                let score = sigmoid(best_logit);
                let is_entity = score >= threshold && !(num_labels == 1 && best_logit < 0.0);
                match (is_entity, active) {
                    (true, Some((al, st, sum, cnt))) if al == best_label => {
                        active = Some((al, st, sum + score, cnt + 1));
                    }
                    (true, Some((al, st, sum, cnt))) => {
                        spans.push(DecodedSpan {
                            start_token: st,
                            end_token: tok - 1,
                            label_idx: al,
                            score: sum / cnt as f32,
                        });
                        active = Some((best_label, tok, score, 1));
                    }
                    (true, None) => active = Some((best_label, tok, score, 1)),
                    (false, Some((al, st, sum, cnt))) => {
                        spans.push(DecodedSpan {
                            start_token: st,
                            end_token: tok - 1,
                            label_idx: al,
                            score: sum / cnt as f32,
                        });
                        active = None;
                    }
                    (false, None) => {}
                }
            }
            if let Some((al, st, sum, cnt)) = active {
                spans.push(DecodedSpan {
                    start_token: st,
                    end_token: num_tokens - 1,
                    label_idx: al,
                    score: sum / cnt as f32,
                });
            }
            Some(spans)
        }
        // [1, num_spans, num_labels] span classification. The span dimension
        // is the number of token windows for THIS input, so a tensor from a
        // different input (or a truncated export) is rejected rather than
        // decoded against the wrong windows and stamped with trusted
        // provenance.
        [1, s, l] if *l == num_labels && triangular_windows == Some(*s) => {
            let spans_count = *s;
            // Infer span enumeration over token windows in row-major (start, width) order.
            let mut spans = Vec::new();
            let mut idx = 0usize;
            'search: for start in 0..num_tokens {
                for end in start..num_tokens {
                    if idx >= spans_count {
                        break 'search;
                    }
                    let base = idx * num_labels;
                    for li in 0..num_labels {
                        let score =
                            sigmoid(data.get(base + li).copied().unwrap_or(f32::NEG_INFINITY));
                        if score >= threshold {
                            spans.push(DecodedSpan {
                                start_token: start,
                                end_token: end,
                                label_idx: li,
                                score,
                            });
                        }
                    }
                    idx += 1;
                }
            }
            if idx != spans_count {
                return None; // shape/count mismatch
            }
            Some(spans)
        }
        // [1, num_tokens, max_width, num_labels] span matrix
        [1, t, w, l] if *t == num_tokens && *l == num_labels => {
            let max_width = *w;
            let mut spans = Vec::new();
            for start in 0..num_tokens {
                for width in 0..max_width {
                    let end = start + width;
                    if end >= num_tokens {
                        continue;
                    }
                    let base = ((start * max_width) + width) * num_labels;
                    for li in 0..num_labels {
                        let score =
                            sigmoid(data.get(base + li).copied().unwrap_or(f32::NEG_INFINITY));
                        if score >= threshold {
                            spans.push(DecodedSpan {
                                start_token: start,
                                end_token: end,
                                label_idx: li,
                                score,
                            });
                        }
                    }
                }
            }
            Some(spans)
        }
        _ => None,
    }
}

/// Local-first GLiNER engine wrapping an optional ONNX session + tokenizer.
/// Loads from a bundle directory containing `model.onnx` and `tokenizer.json`.
/// Falls back to deterministic `extract_candidates` when ONNX artifacts absent
/// or the model output shape is unrecognized.
pub struct GlinerEngine {
    session: Option<Mutex<Session>>,
    tokenizer: Option<Tokenizer>,
}

impl GlinerEngine {
    /// Attempt to load engine from `bundle_dir`.
    /// If `model.onnx` + `tokenizer.json` exist, loads them; otherwise keeps them `None`.
    pub fn load(bundle_dir: &Path) -> Result<Self> {
        let model_path = bundle_dir.join("model.onnx");
        let tokenizer_path = bundle_dir.join("tokenizer.json");

        // Enforce provisioned SHA-256 verification on the load path (AH-10):
        // a bundle manifest that carries a non-empty model_sha256 must match
        // the shipped model.onnx before the engine is constructed.
        let manifest_path = bundle_dir.join("manifest.json");
        if manifest_path.exists() {
            let manifest: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&manifest_path)?)?;
            let expected_sha = manifest
                .get("model_sha256")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !expected_sha.trim().is_empty() && model_path.exists() {
                let verified = verify_bundle_sha256(bundle_dir, expected_sha.trim())?;
                if !verified {
                    anyhow::bail!(
                        "GLiNER bundle model.onnx SHA-256 mismatch for {}",
                        bundle_dir.display()
                    );
                }
            }
        }

        let session = if model_path.exists() {
            match crate::embed::shared_ort_environment()
                .and_then(|env| Session::builder(env).map_err(|e| anyhow::anyhow!("{e}")))
            {
                Ok(mut builder) => match builder.commit_from_file(&model_path) {
                    Ok(session) => Some(Mutex::new(session)),
                    Err(e) => {
                        tracing::warn!(
                            "GLiNER ONNX model at {} failed to load: {e}",
                            model_path.display()
                        );
                        None
                    }
                },
                Err(e) => {
                    tracing::warn!(
                        "GLiNER ONNX model at {} failed to load: {e}",
                        model_path.display()
                    );
                    None
                }
            }
        } else {
            None
        };

        let tokenizer = if tokenizer_path.exists() {
            let tok = Tokenizer::from_file(&tokenizer_path);
            if let Err(e) = &tok {
                tracing::warn!(
                    "GLiNER tokenizer at {} failed to load: {e}",
                    tokenizer_path.display()
                );
            }
            tok.ok()
        } else {
            None
        };

        Ok(Self { session, tokenizer })
    }

    /// Extract candidates using ONNX when available, else deterministic fallback.
    /// Always sets `review_only = true` on returned candidates.
    pub fn extract(&self, text: &str, labels: &[&str]) -> Vec<GlinerCandidate> {
        // Spec default: the generic entity label when no labels are supplied.
        let active_labels: &[&str] = if labels.is_empty() {
            &["ENTITY"]
        } else {
            labels
        };

        // Try ONNX path if both session and tokenizer loaded.
        if let (Some(lock), Some(tokenizer)) = (&self.session, &self.tokenizer) {
            if let Ok(mut session) = lock.lock() {
                if let Ok(encoding) = tokenizer.encode(text, true) {
                    let ids: Vec<i64> = encoding.get_ids().iter().map(|&x| x as i64).collect();
                    let offsets = encoding.get_offsets();
                    let num_tokens = ids.len();
                    if !ids.is_empty() {
                        if let Ok(array) = Array2::<i64>::from_shape_vec((1, ids.len()), ids) {
                            if let Ok(input_tensor) = TensorRef::from_array_view(&array) {
                                if let Ok(outputs) = session.run(ort::inputs![input_tensor]) {
                                    let tensor: Option<(Vec<usize>, Vec<f32>)> =
                                        outputs.iter().next().and_then(|(_name, value)| {
                                            let (shape, data) =
                                                value.try_extract_tensor::<f32>().ok()?;
                                            Some((tensor_shape_to_vec(shape), data.to_vec()))
                                        });
                                    if let Some((shape_vec, data)) = tensor {
                                        match decode_gliner_outputs(
                                            &shape_vec,
                                            &data,
                                            num_tokens,
                                            active_labels.len(),
                                            GLINER_DEFAULT_THRESHOLD,
                                        ) {
                                            Some(spans) if !spans.is_empty() => {
                                                let spans = greedy_nms(spans, 1);
                                                let char_index = char_index_by_byte(text);
                                                let mut candidates: Vec<GlinerCandidate> =
                                                    Vec::new();
                                                for span in spans {
                                                    let (s0, _) = offsets
                                                        .get(span.start_token)
                                                        .copied()
                                                        .unwrap_or((0, 0));
                                                    let (_, e1) = offsets
                                                        .get(span.end_token)
                                                        .copied()
                                                        .unwrap_or((s0, s0));
                                                    if e1 <= s0 || e1 > text.len() {
                                                        continue;
                                                    }
                                                    let span_text = text[s0..e1].trim();
                                                    if span_text.is_empty() {
                                                        continue;
                                                    }
                                                    candidates.push(GlinerCandidate {
                                                        text: span_text.to_string(),
                                                        label: active_labels
                                                            .get(span.label_idx)
                                                            .copied()
                                                            .unwrap_or("ENTITY")
                                                            .to_string(),
                                                        score: span.score.clamp(0.0, 1.0),
                                                        review_only: true,
                                                        extractor: "gliner-onnx".to_string(),
                                                        start_offset: char_index[s0],
                                                        end_offset: char_index[e1],
                                                    });
                                                }
                                                candidates.sort_by(|a, b| {
                                                    a.start_offset
                                                        .cmp(&b.start_offset)
                                                        .then(b.end_offset.cmp(&a.end_offset))
                                                        .then(
                                                            b.score
                                                                .partial_cmp(&a.score)
                                                                .unwrap_or(
                                                                    std::cmp::Ordering::Equal,
                                                                ),
                                                        )
                                                });
                                                candidates.dedup_by(|a, b| {
                                                    a.start_offset == b.start_offset
                                                        && a.end_offset == b.end_offset
                                                        && a.label == b.label
                                                        && a.text == b.text
                                                });
                                                if !candidates.is_empty() {
                                                    return candidates;
                                                }
                                            }
                                            Some(_) => {}
                                            None => {
                                                tracing::warn!(shape=?shape_vec, num_tokens, num_labels=active_labels.len(), "GLiNER ONNX output shape unrecognized; falling back to heuristic extractor");
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Fallback: deterministic capitalised-phrase extraction.
        let mut cands = extract_candidates(text);
        if !active_labels.is_empty() {
            for (i, c) in cands.iter_mut().enumerate() {
                c.label = active_labels[i % active_labels.len()].to_string();
                c.extractor = default_extractor();
                c.review_only = true;
            }
        }
        cands
    }
}

/// Sigmoid over a raw model score, bounding confidences to `[0, 1]`.
fn sigmoid(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    1.0 / (1.0 + (-x).exp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn make_temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ns-gliner-{}", name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn extracts_capitalized() {
        let text = "The QUICK Brown FOX jumps over the LAZY dog";
        let c = extract_candidates(text);
        assert!(!c.is_empty());
        assert!(c.iter().all(|x| x.review_only));
        let texts: Vec<String> = c.iter().map(|x| x.text.clone()).collect();
        assert!(texts.iter().any(|t| t.contains("QUICK")));
        assert!(texts.iter().any(|t| t.contains("LAZY")));
    }

    #[test]
    fn empty_for_lowercase() {
        assert!(extract_candidates("the quick brown fox").is_empty());
    }

    #[test]
    fn multi_word_phrases() {
        let c = extract_candidates("New York City is a big place");
        let texts: Vec<String> = c.iter().map(|x| x.text.clone()).collect();
        assert!(texts.iter().any(|t| t == "New York City"));
    }

    #[test]
    fn punctuation_handling() {
        let text = "John Smith, CEO, went to New York, USA. He arrived.";
        let c = extract_candidates(text);
        let texts: Vec<String> = c.iter().map(|x| x.text.clone()).collect();
        assert!(texts.contains(&"John Smith".to_string()));
        assert!(texts.iter().any(|t| t == "CEO"));
        assert!(texts.iter().any(|t| t == "New York"));
        assert!(texts.iter().any(|t| t == "USA"));
        assert!(texts.iter().any(|t| t == "He"));
        assert!(texts.iter().all(|t| !t.ends_with(',')));
        assert!(texts.iter().all(|t| !t.ends_with('.')));
    }

    #[test]
    fn mixed_case() {
        let text = "MixedCase Word this IS NOT extracted";
        let c = extract_candidates(text);
        let texts: Vec<String> = c.iter().map(|x| x.text.clone()).collect();
        assert!(texts.iter().any(|t| t == "MixedCase Word"));
        assert!(texts.iter().any(|t| t == "IS NOT"));
    }

    #[test]
    fn empty_text() {
        assert!(extract_candidates("").is_empty());
    }

    #[test]
    fn single_word_extraction() {
        let c = extract_candidates("API endpoint HTTP");
        let texts: Vec<String> = c.iter().map(|x| x.text.clone()).collect();
        assert!(texts.contains(&"API".to_string()));
        assert!(texts.contains(&"HTTP".to_string()));
    }

    #[test]
    fn single_capitalized_word() {
        let c = extract_candidates("Quick");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].text, "Quick");
    }

    #[test]
    fn phrase_ends_on_punctuation() {
        let text = "New York, USA. Smith & Jones";
        let c = extract_candidates(text);
        let texts: Vec<String> = c.iter().map(|x| x.text.clone()).collect();
        assert!(texts.contains(&"New York".to_string()));
        assert!(texts.iter().any(|t| t == "USA"));
        assert!(texts.iter().any(|t| t == "Smith"));
        assert!(texts.iter().any(|t| t == "Jones"));
        assert!(texts.iter().all(|t| !t.ends_with(',')));
        assert!(texts.iter().all(|t| !t.ends_with('.')));
    }

    /// `start_offset`/`end_offset` are documented as character offsets, so a
    /// multibyte UTF-8 prefix must not shift them like byte offsets would.
    #[test]
    fn gliner_multibyte_utf8_prefix_returns_char_offsets_matching_span_text() {
        let text = "Café résumé — Alice Cooper works at Acme.";
        let cands = extract_candidates(text);
        let alice = cands
            .iter()
            .find(|c| c.text == "Alice Cooper")
            .expect("Alice Cooper extracted");
        assert_eq!(
            text.chars()
                .skip(alice.start_offset)
                .take(alice.end_offset - alice.start_offset)
                .collect::<String>(),
            alice.text,
            "character offsets must slice back to the span text"
        );
        // With the multibyte prefix, byte and char offsets necessarily differ;
        // a byte-offset implementation would land past "Alice Cooper".
        let byte_start = text.find("Alice Cooper").expect("byte start");
        assert_ne!(
            alice.start_offset, byte_start,
            "the multibyte prefix must make char and byte offsets diverge"
        );
        for cand in &cands {
            let sliced: String = text
                .chars()
                .skip(cand.start_offset)
                .take(cand.end_offset - cand.start_offset)
                .collect();
            assert_eq!(sliced, cand.text, "candidate {cand:?}");
        }
    }

    #[test]
    fn extract_candidates_returns_offsets_and_provenance() {
        let text = "Alice Smith met Bob Jones in Paris.";
        let c = extract_candidates(text);
        assert_eq!(c.len(), 3, "expected Alice Smith, Bob Jones, Paris: {c:?}");
        for cand in &c {
            assert_eq!(cand.extractor, "heuristic-capitalized");
            assert!(cand.review_only);
            assert_eq!(cand.score, 1.0);
            assert_eq!(
                &text[cand.start_offset..cand.end_offset],
                cand.text,
                "offsets must slice back to the candidate text"
            );
        }
        let texts: Vec<&str> = c.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(texts, vec!["Alice Smith", "Bob Jones", "Paris"]);
    }

    // New tests for verify_bundle_sha256

    #[test]
    fn verify_bundle_sha256_matching() {
        let dir = make_temp_dir("match");
        let model_path = dir.join("model.onnx");
        let model_content = b"fake onnx model content for testing";
        fs::write(&model_path, model_content).unwrap();

        let mut hasher = Sha256::new();
        hasher.update(model_content);
        let expected = hex::encode(hasher.finalize());

        let result = verify_bundle_sha256(&dir, &expected).unwrap();
        assert!(result);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_bundle_sha256_mismatch() {
        let dir = make_temp_dir("mismatch");
        let model_path = dir.join("model.onnx");
        fs::write(&model_path, b"actual model content").unwrap();

        let wrong_hash = "0000000000000000000000000000000000000000000000000000000000000000";

        let result = verify_bundle_sha256(&dir, wrong_hash).unwrap();
        assert!(!result);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gliner_engine_fallback_extraction() {
        let dir = make_temp_dir("fallback");
        let engine = GlinerEngine::load(&dir).unwrap();

        let text = "New York City is big";
        let cands = engine.extract(text, &["PERSON", "LOCATION"]);

        assert!(!cands.is_empty());
        assert!(cands.iter().all(|c| c.review_only));
        assert!(cands.iter().all(|c| c.extractor == "heuristic-capitalized"));
        let texts: Vec<String> = cands.iter().map(|c| c.text.clone()).collect();
        assert!(texts.iter().any(|t| t == "New York City"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn heuristic_fallback_has_no_modulo_scores() {
        let dir = make_temp_dir("no-modulo");
        let engine = GlinerEngine::load(&dir).unwrap();

        let text = "Alice Smith met Bob Jones in Paris.";
        let cands = engine.extract(text, &["A", "B", "C"]);
        assert!(!cands.is_empty());
        for c in &cands {
            assert_eq!(c.extractor, "heuristic-capitalized");
            assert_eq!(c.score, 1.0, "heuristic scores are deterministic 1.0");
            assert!(c.review_only);
        }
        // No fake sigmoid cycling: every heuristic candidate keeps score 1.0.
        assert!(cands.iter().all(|c| c.score == 1.0));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gliner_engine_empty_labels_defaults_to_entity() {
        let dir = make_temp_dir("default-label");
        let engine = GlinerEngine::load(&dir).unwrap();

        let text = "New York City is big";
        let cands = engine.extract(text, &[]);

        assert!(!cands.is_empty());
        assert!(
            cands.iter().all(|c| c.label == "ENTITY"),
            "empty labels must default to ENTITY"
        );
        assert!(cands.iter().all(|c| c.review_only));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gliner_engine_with_fake_bundle_fallbacks() {
        let dir = make_temp_dir("fakebundle");
        fs::write(dir.join("model.onnx"), b"not a real onnx model").unwrap();
        fs::write(
            dir.join("tokenizer.json"),
            br#"{"model":{"type":"WordLevel","vocab":{"test":1}}}"#,
        )
        .unwrap();

        let engine = GlinerEngine::load(&dir).unwrap();
        let text = "New York City is big";
        let cands = engine.extract(text, &["LOCATION"]);

        assert!(!cands.is_empty());
        assert!(cands.iter().all(|c| c.review_only));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn decode_gliner_outputs_token_shape() {
        // [1,4,2]: tokens 1-2 favor label 1, others confidently background.
        let logits = [
            -5.0f32, -5.0, // token 0
            -5.0, 5.0, // token 1
            -5.0, 5.0, // token 2
            -5.0, -5.0, // token 3
        ];
        let spans = decode_gliner_outputs(&[1, 4, 2], &logits, 4, 2, 0.5).unwrap();
        assert_eq!(spans.len(), 1, "{spans:?}");
        assert_eq!(spans[0].start_token, 1);
        assert_eq!(spans[0].end_token, 2);
        assert_eq!(spans[0].label_idx, 1);
    }

    #[test]
    fn decode_gliner_outputs_span_matrix_shape() {
        // [1,3,2,1]: t=3 tokens, max_width=2, one label. High cell at
        // start=1,width=1 => end token 2.
        let mut logits = vec![-5.0f32; 6];
        logits[(1 * 2) + 1] = 5.0;
        let spans = decode_gliner_outputs(&[1, 3, 2, 1], &logits, 3, 1, 0.5).unwrap();
        assert_eq!(spans.len(), 1, "{spans:?}");
        assert_eq!(spans[0].start_token, 1);
        assert_eq!(spans[0].end_token, 2);
    }

    #[test]
    fn decode_gliner_outputs_rejects_unrecognized_shape() {
        let data = vec![0.0f32; 12];
        assert!(decode_gliner_outputs(&[1, 4, 3], &data, 4, 2, 0.5).is_none());
        assert!(decode_gliner_outputs(&[2, 3], &data, 4, 2, 0.5).is_none());
        // Span-classification shape whose span count exceeds the token windows.
        assert!(decode_gliner_outputs(&[1, 20, 2], &data, 3, 2, 0.5).is_none());
    }

    /// Zero tokens is not a decodable input: `[1, 0, L]` must be rejected
    /// instead of accepted as a successful empty decode.
    #[test]
    fn decode_gliner_outputs_rejects_zero_tokens() {
        assert!(decode_gliner_outputs(&[1, 0, 2], &[], 0, 2, 0.5).is_none());
        assert!(decode_gliner_outputs(&[1, 0, 2, 2], &[], 0, 2, 0.5).is_none());
    }

    /// Zero labels has no spans to emit; every matching layout must return
    /// `None` rather than treating it as a successful empty decode.
    #[test]
    fn decode_gliner_outputs_rejects_zero_labels() {
        assert!(
            decode_gliner_outputs(&[1, 4, 0], &[], 4, 0, 0.5).is_none(),
            "token-classification layout with zero labels must be rejected"
        );
        assert!(
            decode_gliner_outputs(&[1, 4, 1, 0], &[], 4, 0, 0.5).is_none(),
            "span-matrix layout with zero labels must be rejected"
        );
    }

    /// The triangular window count must use checked arithmetic: an overflowing
    /// token count must reject the shape, not panic or wrap into a match.
    #[test]
    fn decode_gliner_outputs_checks_triangular_window_overflow() {
        // Addition overflow (`num_tokens + 1`): wrapping add/mul yields s=0,
        // which matches `[1, 0, 2]` and would return Some(empty).
        assert!(
            decode_gliner_outputs(&[1, 0, 2], &[], usize::MAX, 2, 0.5).is_none(),
            "addition-overflow triangular window must not panic or decode"
        );
        // Multiplication overflow with a non-overflowing `num_tokens + 1`:
        // `(MAX-2) * (MAX-1)` wraps to 6, so wrapping arithmetic yields s=3
        // and matches `[1, 3, 2]` instead of rejecting it.
        assert!(
            decode_gliner_outputs(&[1, 3, 2], &[], usize::MAX - 2, 2, 0.5).is_none(),
            "multiplication-overflow triangular window must not decode"
        );
    }

    #[test]
    fn greedy_nms_removes_overlaps_deterministically() {
        let spans = vec![
            DecodedSpan {
                start_token: 1,
                end_token: 2,
                label_idx: 0,
                score: 0.9,
            },
            DecodedSpan {
                start_token: 1,
                end_token: 2,
                label_idx: 1,
                score: 0.8,
            },
            DecodedSpan {
                start_token: 2,
                end_token: 3,
                label_idx: 0,
                score: 0.7,
            },
            DecodedSpan {
                start_token: 5,
                end_token: 6,
                label_idx: 0,
                score: 0.6,
            },
        ];
        let kept = greedy_nms(spans, 1);
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert_eq!((kept[0].start_token, kept[0].end_token), (1, 2));
        assert_eq!(
            kept[0].label_idx, 0,
            "highest score wins the duplicate range"
        );
        assert_eq!((kept[1].start_token, kept[1].end_token), (5, 6));

        // Idempotent / order-independent: reversed input yields the same kept set.
        let mut reversed = kept.clone();
        reversed.reverse();
        let again = greedy_nms(reversed, 1);
        assert_eq!(again, kept);
    }

    // ── ONNX token-logits fixture ────────────────────────────────────────────
    //
    // Hand-rolled protobuf so the test proves the real session path without a
    // committed binary fixture. Graph:
    //   input_ids[1,seq] int64
    //     -> Cast(float) -> Reshape[1,seq,1]
    //     -> Mul([1,1,labels]) -> Add([1,1,labels]) -> logits[1,seq,labels]
    // where label 0 carries a large negative weight/bias and label 1 carries
    // id-1, so only tokens whose id is >= 2 decode as label 1 entities.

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

    fn tensor_f32(name: &str, dims: &[i64], data: &[f32]) -> Vec<u8> {
        let mut t = Vec::new();
        let mut packed = Vec::new();
        for d in dims {
            pb_varint(&mut packed, *d as u64);
        }
        pb_bytes(&mut t, 1, &packed);
        pb_int(&mut t, 2, 1); // FLOAT
        pb_str(&mut t, 8, name);
        let mut raw = Vec::new();
        for f in data {
            raw.extend_from_slice(&f.to_le_bytes());
        }
        pb_bytes(&mut t, 9, &raw);
        t
    }

    fn tensor_i64(name: &str, dims: &[i64], data: &[i64]) -> Vec<u8> {
        let mut t = Vec::new();
        let mut packed = Vec::new();
        for d in dims {
            pb_varint(&mut packed, *d as u64);
        }
        pb_bytes(&mut t, 1, &packed);
        pb_int(&mut t, 2, 7); // INT64
        pb_str(&mut t, 8, name);
        let mut raw = Vec::new();
        for v in data {
            raw.extend_from_slice(&v.to_le_bytes());
        }
        pb_bytes(&mut t, 9, &raw);
        t
    }

    fn value_info(name: &str, dtype: i64, dims: &[Option<i64>]) -> Vec<u8> {
        let mut shape = Vec::new();
        for d in dims {
            let mut dim = Vec::new();
            match d {
                Some(v) => pb_int(&mut dim, 1, *v),
                None => pb_str(&mut dim, 2, "seq"),
            }
            pb_msg(&mut shape, 1, &dim);
        }
        let mut tensor = Vec::new();
        pb_int(&mut tensor, 1, dtype);
        pb_msg(&mut tensor, 2, &shape);
        let mut ty = Vec::new();
        pb_msg(&mut ty, 1, &tensor);
        let mut vi = Vec::new();
        pb_str(&mut vi, 1, name);
        pb_msg(&mut vi, 2, &ty);
        vi
    }

    fn attr_int(name: &str, v: i64) -> Vec<u8> {
        let mut a = Vec::new();
        pb_str(&mut a, 1, name);
        pb_int(&mut a, 3, v);
        pb_int(&mut a, 20, 2); // AttributeProto.AttributeType.INT
        a
    }

    fn onnx_node(
        op_type: &str,
        inputs: &[&str],
        outputs: &[&str],
        name: &str,
        attrs: &[Vec<u8>],
    ) -> Vec<u8> {
        let mut n = Vec::new();
        for i in inputs {
            pb_str(&mut n, 1, i);
        }
        for o in outputs {
            pb_str(&mut n, 2, o);
        }
        pb_str(&mut n, 3, name);
        pb_str(&mut n, 4, op_type);
        for a in attrs {
            pb_msg(&mut n, 5, a);
        }
        n
    }

    fn build_token_logits_onnx(num_labels: i64) -> Vec<u8> {
        let weights: Vec<f32> = (0..num_labels)
            .map(|l| if l == 0 { -10.0 } else { 1.0 })
            .collect();
        let bias: Vec<f32> = (0..num_labels)
            .map(|l| if l == 0 { -5.0 } else { -1.0 })
            .collect();
        let idx0 = tensor_i64("idx0", &[1], &[0]);
        let idx1 = tensor_i64("idx1", &[1], &[1]);
        let one_dim = tensor_i64("one_dim", &[1], &[1]);
        let w = tensor_f32("label_weights", &[1, 1, num_labels], &weights);
        let b = tensor_f32("label_bias", &[1, 1, num_labels], &bias);

        let nodes = vec![
            onnx_node(
                "Cast",
                &["input_ids"],
                &["ids_f"],
                "cast_ids",
                &[attr_int("to", 1)],
            ),
            onnx_node("Shape", &["input_ids"], &["shape2"], "shape_ids", &[]),
            onnx_node("Gather", &["shape2", "idx0"], &["dim0"], "gather0", &[]),
            onnx_node("Gather", &["shape2", "idx1"], &["dim1"], "gather1", &[]),
            onnx_node(
                "Concat",
                &["dim0", "dim1", "one_dim"],
                &["target"],
                "concat_target",
                &[attr_int("axis", 0)],
            ),
            onnx_node(
                "Reshape",
                &["ids_f", "target"],
                &["ids3"],
                "reshape_ids",
                &[],
            ),
            onnx_node(
                "Mul",
                &["ids3", "label_weights"],
                &["weighted"],
                "mul_weights",
                &[],
            ),
            onnx_node(
                "Add",
                &["weighted", "label_bias"],
                &["logits"],
                "add_bias",
                &[],
            ),
        ];

        let mut graph = Vec::new();
        for n in &nodes {
            pb_msg(&mut graph, 1, n);
        }
        pb_str(&mut graph, 2, "gliner_token_logits");
        for init in [&idx0, &idx1, &one_dim, &w, &b] {
            pb_msg(&mut graph, 5, init);
        }
        pb_msg(
            &mut graph,
            11,
            &value_info("input_ids", 7, &[Some(1), None]),
        );
        pb_msg(
            &mut graph,
            12,
            &value_info("logits", 1, &[Some(1), None, Some(num_labels)]),
        );

        let mut opset = Vec::new();
        pb_int(&mut opset, 2, 13);

        let mut model = Vec::new();
        pb_int(&mut model, 1, 7); // ir_version
        pb_str(&mut model, 2, "neurostrata-test");
        pb_msg(&mut model, 8, &opset);
        pb_msg(&mut model, 7, &graph);
        model
    }

    fn write_tokenizer(dir: &Path) {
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
                "vocab": {
                    "Alice": 0,
                    "met": 0,
                    "Bob": 2,
                    "Jones": 2,
                    "Paris": 0,
                    "<unk>": 0
                },
                "unk_token": "<unk>"
            }
        });
        fs::write(
            dir.join("tokenizer.json"),
            serde_json::to_vec(&tokenizer).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn extract_uses_onnx_spans_when_shape_valid() {
        let dir = make_temp_dir("onnx-spans");
        fs::write(dir.join("model.onnx"), build_token_logits_onnx(2)).unwrap();
        write_tokenizer(&dir);

        let engine = GlinerEngine::load(&dir).expect("bundle loads");
        assert!(engine.session.is_some(), "fixture must load a session");
        assert!(engine.tokenizer.is_some(), "fixture must load a tokenizer");

        let text = "Alice met Bob";
        let cands = engine.extract(text, &["LABEL_A", "LABEL_B"]);
        assert_eq!(cands.len(), 1, "{cands:?}");
        assert_eq!(cands[0].extractor, "gliner-onnx");
        assert_eq!(cands[0].text, "Bob");
        assert_eq!(cands[0].label, "LABEL_B");
        assert_eq!((cands[0].start_offset, cands[0].end_offset), (10, 13));
        assert_eq!(&text[cands[0].start_offset..cands[0].end_offset], "Bob");
        assert!(cands[0].review_only);
        assert!(cands[0].score > 0.7 && cands[0].score < 0.75);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The span arm's row count must equal the triangular window count of the
    /// tokenized input. A shorter tensor used to decode partially because the
    /// enumeration stopped as soon as it hit the supplied row count.
    #[test]
    fn span_arm_requires_triangular_window_count() {
        let num_tokens = 3usize;
        let num_labels = 2usize;
        let expected = num_tokens * (num_tokens + 1) / 2; // 6

        let data = vec![0.0f32; expected * num_labels];
        assert!(
            decode_gliner_outputs(
                &[1, expected, num_labels],
                &data,
                num_tokens,
                num_labels,
                0.5
            )
            .is_some(),
            "a tensor with one row per token window must decode"
        );

        let short = vec![0.0f32; (expected - 1) * num_labels];
        assert!(
            decode_gliner_outputs(
                &[1, expected - 1, num_labels],
                &short,
                num_tokens,
                num_labels,
                0.5
            )
            .is_none(),
            "a truncated span dimension must not decode"
        );

        let long = vec![0.0f32; (expected + 1) * num_labels];
        assert!(
            decode_gliner_outputs(
                &[1, expected + 1, num_labels],
                &long,
                num_tokens,
                num_labels,
                0.5
            )
            .is_none(),
            "an oversized span dimension must not decode"
        );
    }

    #[test]
    fn extract_falls_back_on_unrecognized_shape() {
        let dir = make_temp_dir("onnx-bad-shape");
        // Model emits 3 labels but the caller asks for 2 -> decoder rejects.
        fs::write(dir.join("model.onnx"), build_token_logits_onnx(3)).unwrap();
        write_tokenizer(&dir);

        let engine = GlinerEngine::load(&dir).expect("bundle loads");
        let text = "Alice met Bob";
        let cands = engine.extract(text, &["LABEL_A", "LABEL_B"]);
        assert!(cands.iter().all(|c| c.extractor == "heuristic-capitalized"));
        let heuristic = extract_candidates(text);
        assert_eq!(cands.len(), heuristic.len());
        for (a, b) in cands.iter().zip(heuristic.iter()) {
            assert_eq!(
                (a.start_offset, a.end_offset),
                (b.start_offset, b.end_offset)
            );
            assert_eq!(a.text, b.text);
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
