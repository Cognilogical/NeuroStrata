//! The Golden Rule re-read just before the shared session file is saved.
//!
//! Every hook and the OpenCode prefix read their rules from
//! `.NeuroStrata/active_session.json`, so a failed re-read never writes the
//! file with no rules (rule 361a8ae3). A namespace whose read failed keeps
//! the rules the file already holds for it; a namespace whose read succeeded
//! gets the rechecked rows.

use super::golden_rules_among_public;
use crate::traits::{SearchResult, VectorStore};
use serde_json::{json, Map, Value};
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

/// Session-file key: the `(namespace, id)` of every rule the file's
/// `golden_rules` list was written from, in order, the ones only named in
/// its notice included.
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
    /// it for that namespace: the collection seconds earlier is not trusted
    /// to add one, since a rule restricted since then would leak, and a rule
    /// the collection no longer returned was shown retired, restricted or
    /// deleted by that read. `None` when such a rule exists and the file
    /// cannot be read or names no sources: the file is then left as it is.
    pub(super) fn resolve(&self, existing: Option<&Map<String, Value>>) -> Option<Vec<GoldenRule>> {
        let mut rows = self.reread.clone();
        if !self.unverified.is_empty() {
            let sources = written_sources(existing?)?;
            rows.extend(
                self.unverified
                    .iter()
                    .filter(|g| sources.contains(&(g.namespace.clone(), g.rule.id.clone())))
                    .cloned(),
            );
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

/// The `(namespace, id)` pairs a session file names under
/// [`GOLDEN_RULE_SOURCES_KEY`]; `None` when the key is missing or malformed.
fn written_sources(file: &Map<String, Value>) -> Option<HashSet<(String, String)>> {
    file.get(GOLDEN_RULE_SOURCES_KEY)?
        .as_array()?
        .iter()
        .map(|entry| {
            let ns = entry.get("namespace")?.as_str()?;
            let id = entry.get("id")?.as_str()?;
            Some((ns.to_string(), id.to_string()))
        })
        .collect()
}

/// The [`GOLDEN_RULE_SOURCES_KEY`] value for `rules`.
pub(super) fn sources_value(rules: &[GoldenRule]) -> Value {
    json!(rules
        .iter()
        .map(|g| json!({ "namespace": g.namespace, "id": g.rule.id }))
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
