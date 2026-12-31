//! The Golden Rule re-read just before the shared session file is saved.
//!
//! Hooks and the OpenCode prefix read their rules from
//! `.NeuroStrata/active_session.json` (rule 361a8ae3). When every namespace's
//! read works the rechecked rows are written. When one fails, the rule fields
//! come from the file: its lines as written, less the rules of a namespace
//! whose read worked that the read does not return as public Golden Rules.
//! Collected rules are not added and rule lines are not rewritten; the
//! closing notice may be re-rendered in its count-only form.

use super::{golden_rule_candidates_public, golden_rule_line, golden_rules_among_public};
use super::{golden_rules_ids_notice, golden_rules_short_notice};
use crate::traits::{SearchResult, VectorStore};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::sync::Arc;

/// A collected Golden Rule and the namespace its row was read from, so a
/// re-read checks the row in that namespace alone: a same-id row elsewhere
/// never stands in for it, and a pinned rule is never ambiguous.
#[derive(Clone, Debug)]
pub(crate) struct GoldenRule {
    pub(crate) namespace: String,
    pub(crate) rule: SearchResult,
}

/// Session-file key: one `{"namespace", "id", "type", "line"}` entry per
/// rule the file's `golden_rules` list was written from, in order. `type` is
/// the rule's memory type as stored, so its line's opening
/// `[<type>] <id>: ` is known exactly whatever the type holds. `line` is the
/// index of the rule's whole line in `golden_rules`, or `null` for a rule
/// only named in the closing notice. The rule text lives in `golden_rules`
/// alone, so the file carries it once.
pub(super) const GOLDEN_RULE_SOURCES_KEY: &str = "golden_rule_sources";

/// The most rules a session file lists in [`GOLDEN_RULE_SOURCES_KEY`]. With
/// more pinned rules the key is left out, so the file stays far below the
/// plugin's 1 MiB read limit; the file then does not say which rules it
/// holds, and a failed re-read leaves its rule fields as they are.
pub(super) const MAX_GOLDEN_RULE_SOURCES: usize = 1024;

/// The most bytes the serialized [`GOLDEN_RULE_SOURCES_KEY`] list may take
/// (long qualified ids), with the same effect as
/// [`MAX_GOLDEN_RULE_SOURCES`] when it is over.
pub(super) const MAX_GOLDEN_RULE_SOURCES_BYTES: usize = 256 * 1024;

/// The most bytes a daemon write of the session file (indented, as written)
/// may take with [`GOLDEN_RULE_SOURCES_KEY`] in it: half the 1 MiB the plugin
/// reads (`WORKING_SET_MAX_ACTIVE_SESSION_BYTES`). A write whose file would
/// be longer leaves the key out; the file then does not say which rules it
/// holds.
pub(super) const SESSION_FILE_DAEMON_MAX_BYTES: usize = 512 * 1024;

/// The session file as the daemon writes it (indented), for a refresh and
/// for clearing a finished task alike: past [`SESSION_FILE_DAEMON_MAX_BYTES`]
/// the optional [`GOLDEN_RULE_SOURCES_KEY`] is left out.
pub(super) fn serialize_session_file(
    active: &mut Map<String, Value>,
) -> serde_json::Result<String> {
    let serialized = serde_json::to_string_pretty(active)?;
    if serialized.len() > SESSION_FILE_DAEMON_MAX_BYTES
        && active.remove(GOLDEN_RULE_SOURCES_KEY).is_some()
    {
        return serde_json::to_string_pretty(active);
    }
    Ok(serialized)
}

/// What the re-read found, resolved against the session file under its lock
/// by [`RereadRules::resolve`].
#[derive(Default)]
pub(crate) struct RereadRules {
    /// The namespace the session file belongs to.
    namespace: String,
    /// Rows as re-read now, from the namespaces whose read succeeded.
    reread: Vec<GoldenRule>,
    /// The namespaces whose read failed.
    failed: Vec<String>,
}

/// What a write puts in the session file's rule fields.
pub(super) enum RuleFields {
    /// Every read worked: render these rules and write their sources.
    Fresh(Vec<GoldenRule>),
    /// A read failed: these `golden_rules` lines and sources, from the file.
    Kept {
        lines: Vec<Value>,
        sources: Vec<Value>,
    },
    /// A read failed and the file does not say which rules it holds: its rule
    /// fields stay as they are (absent when there was no readable file).
    AsTheFileHas,
}

impl RereadRules {
    /// The rules could not be collected at all: every rule the file holds is
    /// kept, as when each namespace's re-read fails.
    pub(super) fn unread(namespace: &str) -> Self {
        RereadRules {
            namespace: namespace.to_string(),
            reread: Vec::new(),
            failed: vec![namespace.to_string(), "global".to_string()],
        }
    }

    /// The rule fields to write, given the session file as it is now.
    pub(super) fn resolve(&self, existing: Option<&Map<String, Value>>) -> RuleFields {
        let (global_rows, proj_rows): (Vec<GoldenRule>, Vec<GoldenRule>) = self
            .reread
            .iter()
            .cloned()
            .partition(|g| g.namespace == "global");
        let global_rows: Vec<SearchResult> = global_rows.into_iter().map(|g| g.rule).collect();
        let proj_rows: Vec<SearchResult> = proj_rows.into_iter().map(|g| g.rule).collect();
        if self.failed.is_empty() {
            return RuleFields::Fresh(golden_rules_among_public(
                &self.namespace,
                global_rows,
                proj_rows,
            ));
        }
        let Some(written) = existing.and_then(|file| written_rules(file, &self.namespace)) else {
            return RuleFields::AsTheFileHas;
        };
        // The one qualify test, without the duplicate drop: a kept line is
        // never dropped for a twin the file did not show.
        let public: HashSet<(String, String)> =
            golden_rule_candidates_public(&self.namespace, global_rows, proj_rows)
                .into_iter()
                .map(|g| (g.namespace, g.rule.id))
                .collect();
        // A source of a namespace whose read worked is kept only when it is
        // among the public rows re-read for this refresh's collection: one
        // that is not was restricted, retired, deleted or no longer
        // qualifies, or is not in this collection (a rule another refresh
        // added since is dropped until the next refresh). A source of a
        // failed namespace stays as written.
        let keep = |s: &WrittenSource| {
            self.failed.contains(&s.namespace)
                || public.contains(&(s.namespace.clone(), s.id.clone()))
        };
        written.kept(keep)
    }
}

/// One [`GOLDEN_RULE_SOURCES_KEY`] entry.
struct WrittenSource {
    namespace: String,
    id: String,
    memory_type: String,
    line: Option<usize>,
}

/// A session file's `golden_rules` list and the sources it was written from.
struct WrittenRules {
    lines: Vec<String>,
    sources: Vec<WrittenSource>,
    /// The index of the closing notice, the one line no source claims.
    notice: Option<usize>,
}

impl WrittenRules {
    /// The lines and sources of the rules `keep` accepts, the lines as
    /// written. The notice stays as written while it names as many rules as
    /// before; otherwise it becomes the count-only form, never longer than
    /// the one it replaces, or goes when no left-out rule remains.
    fn kept(self, keep: impl Fn(&WrittenSource) -> bool) -> RuleFields {
        let named_before = self.sources.iter().filter(|s| s.line.is_none()).count();
        let mut lines: Vec<Value> = Vec::new();
        let mut sources: Vec<Value> = Vec::new();
        let mut kept: Vec<(WrittenSource, Option<usize>)> = Vec::new();
        for source in self.sources {
            if keep(&source) {
                kept.push((source, None));
            }
        }
        let mut claimed: Vec<(usize, usize)> = kept
            .iter()
            .enumerate()
            .filter_map(|(k, (s, _))| s.line.map(|line| (line, k)))
            .collect();
        claimed.sort_unstable();
        for (line, k) in claimed {
            kept[k].1 = Some(lines.len());
            lines.push(json!(self.lines[line]));
        }
        let named_after = kept.iter().filter(|(s, _)| s.line.is_none()).count();
        if let Some(notice) = self.notice {
            if named_after == named_before {
                lines.push(json!(self.lines[notice]));
            } else if named_after > 0 {
                lines.push(json!(golden_rules_short_notice(named_after)));
            }
        }
        for (source, line) in kept {
            sources.push(json!({
                "namespace": source.namespace,
                "id": source.id,
                "type": source.memory_type,
                "line": line,
            }));
        }
        RuleFields::Kept { lines, sources }
    }
}

/// Fit kept rule fields beside a handoff note into `room` bytes (each line
/// charged its newline): whole rule lines move from the end into the
/// count-only notice, their sources set to `line: null`, until the total
/// fits. A line is never cut (rule daae1465), and lines that fit stay as
/// written. When not even the notice fits, the list is left empty and this
/// returns `false`: the sources then name rules left out with no notice, a
/// shape a reader does not trust, so the caller leaves the sources out.
#[must_use]
pub(super) fn fit_kept_lines(lines: &mut Vec<Value>, sources: &mut [Value], room: usize) -> bool {
    let size = |lines: &[Value]| -> usize {
        lines
            .iter()
            .map(|line| line.as_str().map_or(0, str::len) + 1)
            .sum()
    };
    if size(lines) <= room {
        return true;
    }
    let mut rule_lines = sources.iter().filter(|s| !s["line"].is_null()).count();
    loop {
        let named = sources.iter().filter(|s| s["line"].is_null()).count();
        let notice = (named > 0).then(|| golden_rules_short_notice(named));
        let total = size(&lines[..rule_lines]) + notice.as_ref().map_or(0, |n| n.len() + 1);
        if total <= room {
            lines.truncate(rule_lines);
            lines.extend(notice.map(Value::from));
            return true;
        }
        if rule_lines == 0 {
            lines.clear();
            return false;
        }
        rule_lines -= 1;
        for source in sources.iter_mut() {
            if source["line"].as_u64() == Some(rule_lines as u64) {
                source["line"] = Value::Null;
            }
        }
    }
}

/// Whether `line` is the closing notice exactly as rendered for the rules
/// `named` left out, in order: the count-only form, or the count with the
/// first ids, ", ..." marking any not listed.
fn is_rendered_notice(line: &str, named: &[&str]) -> bool {
    let n = named.len();
    if n == 0 {
        return false;
    }
    if line == golden_rules_short_notice(n) {
        return true;
    }
    // Every id listed, compared whole first: an id that itself ends in
    // ", ..." must not read as a cut list.
    if line == golden_rules_ids_notice(n, &named.join(", ")) {
        return true;
    }
    // The ids form, checked in one pass: the frame is rendered once around a
    // marker, then the listed ids are matched against `named` in order.
    const MARK: &str = "\u{0}";
    let frame = golden_rules_ids_notice(n, MARK);
    let Some((head, tail)) = frame.split_once(MARK) else {
        return false;
    };
    let Some(listed) = line
        .strip_prefix(head)
        .and_then(|rest| rest.strip_suffix(tail))
    else {
        return false;
    };
    let (mut rest, truncated) = match listed.strip_suffix(", ...") {
        Some(listed) => (listed, true),
        None => (listed, false),
    };
    for (k, id) in named.iter().enumerate() {
        let sep = if k == 0 { "" } else { ", " };
        let Some(after) = rest.strip_prefix(sep).and_then(|r| r.strip_prefix(id)) else {
            return false;
        };
        rest = after;
        if rest.is_empty() {
            // `k + 1` ids listed: all of them, or fewer with ", ...".
            return truncated == (k + 1 < n);
        }
    }
    false
}

/// The rules a session file says its `golden_rules` list holds. `None` when
/// it does not say: the key or the list is missing or malformed; an entry has
/// a field other than `namespace`, `id`, `type` and `line` or lacks one, a
/// blank namespace or id, a `type` that is not a string,
/// names a namespace other than `global` and
/// `namespace` (no read would ever recheck it), names an id twice (in any namespaces), or claims
/// a line that does
/// not exist, another entry's line, or a line that does not open with
/// `[<type>] <id>: ` from its own entry; or the
/// lines no entry claims are not exactly a closing notice, rendered for the
/// count and ids of the rules left out, when a rule is left out, and none
/// when no rule is.
fn written_rules(file: &Map<String, Value>, namespace: &str) -> Option<WrittenRules> {
    let lines: Vec<String> = file
        .get("golden_rules")?
        .as_array()?
        .iter()
        .map(|line| line.as_str().map(str::to_string))
        .collect::<Option<_>>()?;
    let raw = file.get(GOLDEN_RULE_SOURCES_KEY)?;
    if !sources_within_bounds(raw) {
        return None;
    }
    let listed = raw.as_array()?;
    let sources: Vec<WrittenSource> = listed
        .iter()
        .map(|entry| {
            // Exactly `namespace`, `id`, `type` and `line`: an entry with any
            // other field was not written by this build.
            if entry.as_object()?.len() != 4 {
                return None;
            }
            let text = |key: &str| {
                entry
                    .get(key)?
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
            };
            let line = match entry.get("line")? {
                Value::Null => None,
                v => Some(usize::try_from(v.as_u64()?).ok()?),
            };
            Some(WrittenSource {
                namespace: text("namespace").filter(|ns| ns == "global" || ns == namespace)?,
                id: text("id")?,
                // Stored as given, so any string, even an empty one.
                memory_type: entry.get("type")?.as_str()?.to_string(),
                line,
            })
        })
        .collect::<Option<_>>()?;
    // The writer keeps one rule per id across namespaces, so an id named
    // twice, in any namespaces, was not written by it.
    let mut ids: HashSet<&str> = HashSet::new();
    let mut claimed = vec![false; lines.len()];
    for s in &sources {
        if !ids.insert(&s.id) {
            return None;
        }
        if let Some(line) = s.line {
            // `golden_rule_line`'s shape: `[<memory type>] <id>: <text>`.
            let opening = format!("[{}] {}: ", s.memory_type, s.id);
            let is_its_line = lines.get(line)?.starts_with(&opening);
            if !is_its_line || std::mem::replace(&mut claimed[line], true) {
                return None;
            }
        }
    }
    let unclaimed: Vec<usize> = (0..lines.len()).filter(|&i| !claimed[i]).collect();
    let named: Vec<&str> = sources
        .iter()
        .filter(|s| s.line.is_none())
        .map(|s| s.id.as_str())
        .collect();
    let notice = match unclaimed.as_slice() {
        [] if named.is_empty() => None,
        [last] if *last + 1 == lines.len() && is_rendered_notice(&lines[*last], &named) => {
            Some(*last)
        }
        _ => return None,
    };
    Some(WrittenRules {
        lines,
        sources,
        notice,
    })
}

/// Whether a session file says which rules its `golden_rules` list holds.
#[cfg(test)]
pub(super) fn says_which_rules(file: &Map<String, Value>, namespace: &str) -> bool {
    written_rules(file, namespace).is_some()
}

/// The [`GOLDEN_RULE_SOURCES_KEY`] value for `rules`, written as `lines`:
/// the whole-rule lines are the rules' renderings in list order, some left
/// out, so each rule's line is found walking forward.
/// `None` when the list would be over [`MAX_GOLDEN_RULE_SOURCES`] entries
/// or [`MAX_GOLDEN_RULE_SOURCES_BYTES`] bytes, or when it names rules left
/// out while no notice line follows the rules (the notice did not fit): a
/// reader does not trust that shape, so the key is then left out.
pub(super) fn sources_value(rules: &[GoldenRule], lines: &[String]) -> Option<Value> {
    if rules.len() > MAX_GOLDEN_RULE_SOURCES {
        return None;
    }
    let value = sources_list(rules, lines);
    let entries = value.as_array().map_or(&[][..], Vec::as_slice);
    let shown = entries.iter().filter(|s| !s["line"].is_null()).count();
    let left_out = shown < entries.len();
    if left_out && lines.len() == shown {
        return None;
    }
    sources_within_bounds(&value).then_some(value)
}

/// Whether a [`GOLDEN_RULE_SOURCES_KEY`] value is within
/// [`MAX_GOLDEN_RULE_SOURCES`] entries and [`MAX_GOLDEN_RULE_SOURCES_BYTES`]
/// bytes, the one check the writer and the reader share.
pub(super) fn sources_within_bounds(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|list| list.len() <= MAX_GOLDEN_RULE_SOURCES)
        && serde_json::to_vec(value).is_ok_and(|b| b.len() <= MAX_GOLDEN_RULE_SOURCES_BYTES)
}

fn sources_list(rules: &[GoldenRule], lines: &[String]) -> Value {
    let mut next = 0usize;
    json!(
        rules
            .iter()
            .map(|g| {
                let r = &g.rule;
                let whole = golden_rule_line(
                    &r.payload.memory_type,
                    &r.id,
                    &r.payload.content.replace('\n', " "),
                );
                let line = (lines.get(next) == Some(&whole)).then(|| {
                    next += 1;
                    next - 1
                });
                json!({
                    "namespace": g.namespace,
                    "id": r.id,
                    "type": r.payload.memory_type,
                    "line": line,
                })
            })
            .collect::<Vec<_>>()
    )
}

/// Re-read the collected Golden Rule rows, each in its own namespace, just
/// before the shared session file is saved.
pub(super) async fn reread_public_golden_rules(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    collected: &[GoldenRule],
) -> RereadRules {
    let mut out = RereadRules {
        namespace: namespace.to_string(),
        ..RereadRules::default()
    };
    let mut namespaces: Vec<&str> = Vec::new();
    for g in collected {
        if !namespaces.contains(&g.namespace.as_str()) {
            namespaces.push(&g.namespace);
        }
    }
    for ns in namespaces {
        let scores: std::collections::HashMap<&str, f32> = collected
            .iter()
            .filter(|g| g.namespace == ns)
            .map(|g| (g.rule.id.as_str(), g.rule.score))
            .collect();
        // Ids in collection order, so the re-read keeps the rules' rank order.
        let ids: Vec<String> = collected
            .iter()
            .filter(|g| g.namespace == ns)
            .map(|g| g.rule.id.clone())
            .collect();
        match store.get_many(&[ns], &ids).await {
            Ok(rows) => {
                for (id, payload) in rows {
                    let score = scores.get(id.as_str()).copied().unwrap_or(0.0);
                    out.reread.push(GoldenRule {
                        namespace: ns.to_string(),
                        rule: SearchResult {
                            id,
                            score,
                            payload,
                            evidence: None,
                        },
                    });
                }
            }
            Err(err) => {
                tracing::warn!(
                    namespace = %ns,
                    error = %err,
                    "could not re-verify Golden Rules; keeping the rules the session file holds for this namespace"
                );
                out.failed.push(ns.to_string());
            }
        }
    }
    out
}
