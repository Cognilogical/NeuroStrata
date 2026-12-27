//! The Golden Rule re-read just before the shared session file is saved.
//!
//! Every hook and the OpenCode prefix read their rules from
//! `.NeuroStrata/active_session.json`, so a failed re-read never writes the
//! file with no rules (rule 361a8ae3). A namespace whose read failed keeps
//! the rules the file already holds for it, in the text the file holds; a
//! namespace whose read succeeded gets the rechecked rows.

use super::{golden_rule_line, golden_rules_among_public};
use crate::traits::{SearchResult, VectorStore};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;

/// A collected Golden Rule and the namespace its row was read from, so a
/// re-read checks the row in that namespace alone: a same-id row elsewhere
/// never stands in for it, and a pinned rule is never ambiguous.
#[derive(Clone, Debug)]
pub(crate) struct GoldenRule {
    pub(crate) namespace: String,
    pub(crate) rule: SearchResult,
}

/// Session-file key: the `namespace`, `id`, `memory_type` and `content` of
/// every rule the file's `golden_rules` list was written from, in order, the
/// ones only named in its notice included. The text is the one re-read when
/// the file was written, so a namespace whose later read fails keeps that
/// text, never a newer one nothing has checked.
pub(super) const GOLDEN_RULE_SOURCES_KEY: &str = "golden_rule_sources";

/// What the re-read found, resolved against the session file under its lock
/// by [`RereadRules::resolve`].
#[derive(Default)]
pub(crate) struct RereadRules {
    /// The namespace the session file belongs to.
    namespace: String,
    /// Rows as re-read now, from the namespaces whose read succeeded.
    reread: Vec<GoldenRule>,
    /// The collected rules of the namespaces whose read failed.
    unverified: Vec<GoldenRule>,
}

impl RereadRules {
    /// The rules to write, given the session file as it is now. A rule of a
    /// namespace whose read failed is kept only when the file already names
    /// it for that namespace, and with the text the file holds for it: the
    /// collection seconds earlier is not trusted to add a rule or change its
    /// text, since a rule restricted since then would leak, and a rule the
    /// collection no longer returned was shown retired, restricted or deleted
    /// by that read. Duplicates are dropped only after this, so a duplicate
    /// whose read failed never hides one whose read worked. `None` when such
    /// a rule exists and the file cannot be read or does not say which rules
    /// it was written from: the file's rule fields then stay as they are.
    pub(super) fn resolve(&self, existing: Option<&Map<String, Value>>) -> Option<Vec<GoldenRule>> {
        let mut rows = self.reread.clone();
        if !self.unverified.is_empty() {
            let written = written_rules(existing?)?;
            rows.extend(self.unverified.iter().filter_map(|g| {
                let (memory_type, content) =
                    written.get(&(g.namespace.clone(), g.rule.id.clone()))?;
                let mut kept = g.clone();
                kept.rule.payload.memory_type = memory_type.clone();
                kept.rule.payload.content = content.clone();
                Some(kept)
            }));
        }
        let (global_rows, proj_rows): (Vec<GoldenRule>, Vec<GoldenRule>) =
            rows.into_iter().partition(|g| g.namespace == "global");
        Some(golden_rules_among_public(
            &self.namespace,
            global_rows.into_iter().map(|g| g.rule).collect(),
            proj_rows.into_iter().map(|g| g.rule).collect(),
        ))
    }
}

/// One [`GOLDEN_RULE_SOURCES_KEY`] entry: namespace, id, memory type, text.
struct WrittenRule {
    namespace: String,
    id: String,
    memory_type: String,
    content: String,
}

/// The `memory_type` and `content` a session file holds for each
/// `(namespace, id)` it names under [`GOLDEN_RULE_SOURCES_KEY`]. `None` when
/// the file does not say which rules its `golden_rules` list was written
/// from: the key or the list is missing or malformed, an entry has a blank
/// namespace or id or names a rule twice, or a whole-rule line of the list is
/// not one of the entries, in order (the left-out notice may close the list).
fn written_rules(file: &Map<String, Value>) -> Option<HashMap<(String, String), (String, String)>> {
    let entries: Vec<WrittenRule> = file
        .get(GOLDEN_RULE_SOURCES_KEY)?
        .as_array()?
        .iter()
        .map(|entry| {
            let text = |key: &str| entry.get(key)?.as_str().map(str::to_string);
            Some(WrittenRule {
                namespace: text("namespace").filter(|s| !s.trim().is_empty())?,
                id: text("id").filter(|s| !s.trim().is_empty())?,
                memory_type: text("memory_type")?,
                content: text("content")?,
            })
        })
        .collect::<Option<_>>()?;
    let lines = file.get("golden_rules")?.as_array()?;
    let mut rest = entries.iter();
    for (i, line) in lines.iter().enumerate() {
        let line = line.as_str()?;
        let rendered = |w: &WrittenRule| {
            golden_rule_line(&w.memory_type, &w.id, &w.content.replace('\n', " "))
        };
        // A rule too long to ever fit is left out between whole rules, so a
        // line may skip entries but never go back to one.
        let matched = rest.by_ref().any(|w| rendered(w) == line);
        if !matched && !(i + 1 == lines.len() && line.starts_with("(+")) {
            return None;
        }
    }
    let mut written = HashMap::new();
    for w in entries {
        if written
            .insert((w.namespace, w.id), (w.memory_type, w.content))
            .is_some()
        {
            return None;
        }
    }
    Some(written)
}

/// The [`GOLDEN_RULE_SOURCES_KEY`] value for `rules`.
pub(super) fn sources_value(rules: &[GoldenRule]) -> Value {
    json!(rules
        .iter()
        .map(|g| json!({
            "namespace": g.namespace,
            "id": g.rule.id,
            "memory_type": g.rule.payload.memory_type,
            "content": g.rule.payload.content,
        }))
        .collect::<Vec<_>>())
}

/// Re-read the collected Golden Rule rows, each in its own namespace, just
/// before the shared session file is saved: a rule restricted, retired or no
/// longer qualifying since it was collected must not be written into it.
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
        let mine: Vec<&GoldenRule> = collected.iter().filter(|g| g.namespace == ns).collect();
        let ids: Vec<String> = mine.iter().map(|g| g.rule.id.clone()).collect();
        match store.get_many(&[ns], &ids).await {
            Ok(rows) => {
                for (id, payload) in rows {
                    let score = mine
                        .iter()
                        .find(|g| g.rule.id == id)
                        .map_or(0.0, |g| g.rule.score);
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
                    "could not re-verify Golden Rules; keeping the ones the session file holds"
                );
                out.unverified.extend(mine.into_iter().cloned());
            }
        }
    }
    out
}
