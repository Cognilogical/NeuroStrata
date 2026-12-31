//! Semantic evaluator over the behavioral rules stored in LadyBugDB.
//!
//! Validates actions against behavioral rules stored as memories in the 'guard' namespace.
//! Each rule is embedded and stored with memory_type="guard_rule". Embedding a rule when
//! it is written keeps it searchable by the general search surfaces; the guard itself
//! reads rules by listing them (see `candidate_rules`), not by vector search.

use crate::guard::models::BehavioralRule;
use crate::store::ladybug::BusyRetry;
use crate::traits::{Embedder, MemoryPayload, SearchResult, TypedListing, VectorStore};
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::sync::Arc;

// There is deliberately no similarity or distance floor here.
//
// Composite Rec #4 (docs/designs/2026-10-24-composite-improvement-recommendations.md)
// asked for a calibrated max-distance cutoff so that a loosely related rule,
// returned only because vector search returns neighbours rather than matches,
// could not turn a validate call into a false rejection. The floor that was
// added for it (`MIN_CONSTRAINT_SIMILARITY`, 0.25) was compared against the
// store's L2 *distance*, so it dropped the closest rules and kept the farthest.
//
// Calibrating a cutoff against a snapshot of a real store, with its real
// embedder and file-edit payloads taken from its git history (measurements in
// PR #106), showed it cannot work as asked: a cutoff in the correct direction
// at 0.75 admitted almost no candidate (0.00 and 0.10 rules per call for the
// two payload forms tried), and rules that govern a file were not closer to
// the payload than other rules. It also protected nothing, because a rule
// fires only when its own `trigger_pattern` occurs in the payload (the other
// half of Rec #4, kept), so a loosely related candidate cannot cause a false
// rejection. This file now lists the candidates instead of ranking them; see
// `candidate_rules`.

/// The memory-type families the guard treats as rules. `guard_rule` is what
/// `add_constraint` writes; `rule` is the vocabulary's generic rule type, so
/// rules seeded through the normal memory surface stay visible to the guard.
const RULE_MEMORY_TYPES: [&str; 2] = ["rule", "guard_rule"];

/// The most rules one evaluation will enforce.
///
/// The listing has no page limit of its own, so this is the guard's stated
/// ceiling: above it the evaluation is refused rather than silently truncated,
/// because enforcing a subset would be a policy hole. 5,000 is far above any
/// namespace measured here (3,000 is the sizing probe) and well below the
/// point where a single validation pass stops being bounded.
pub(crate) const MAX_GUARD_RULES: usize = 5_000;

/// Refuse to enforce more than [`MAX_GUARD_RULES`] rules.
fn enforce_rule_cap(namespace: &str, count: usize) -> Result<()> {
    if count > MAX_GUARD_RULES {
        anyhow::bail!(
            "refusing to enforce '{namespace}': {count} rules exceed the {MAX_GUARD_RULES}-rule cap; retire rules or split the namespace"
        );
    }
    Ok(())
}

/// Convert listed rows to enforceable rules and apply the cap to that set.
///
/// The order matters: the listing returns every `rule`/`guard_rule` row, and
/// most `rule` memories are not guard rules (they lack the guard fields).
/// Capping the raw rows would let ordinary memory growth disable validation.
fn rules_within_cap(namespace: &str, rows: Vec<SearchResult>) -> Result<Vec<BehavioralRule>> {
    let rules = rules_from_rows(rows);
    enforce_rule_cap(namespace, rules.len())?;
    Ok(rules)
}

pub struct SemanticEvaluator {
    store: Arc<dyn VectorStore>,
    embedder: Arc<dyn Embedder>,
    namespace: String,
}

impl SemanticEvaluator {
    pub fn new(store: Arc<dyn VectorStore>, embedder: Arc<dyn Embedder>, namespace: &str) -> Self {
        Self {
            store,
            embedder,
            namespace: namespace.to_string(),
        }
    }

    /// Add a behavioral rule to the guard namespace
    pub async fn add_constraint(&self, rule: BehavioralRule) -> Result<()> {
        let text_to_embed = format!("{} {}", rule.trigger_pattern, rule.constraint_text);
        let vector = self.embedder.embed(&text_to_embed).await?;

        let payload = MemoryPayload {
            content: rule.constraint_text.clone(),
            user_id: "guard".to_string(),
            memory_type: "guard_rule".to_string(),
            agent_name: Some("neurostrata-guard".to_string()),
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({
                "id": rule.id,
                "version": rule.version,
                "rule_class": rule.rule_class,
                "trigger_pattern": rule.trigger_pattern,
                "hit_count": rule.hit_count,
                "status": rule.status,
            }),
        };

        self.store
            .upsert(&self.namespace, &rule.id, vector, payload)
            .await
            .context("Failed to store guard rule")?;

        Ok(())
    }

    /// Every rule the guard could act on, from this namespace and `global`.
    ///
    /// The candidates are the rule rows themselves, not the nearest vector
    /// neighbours of the payload.
    ///
    /// Why: whether a rule fires is decided by its `trigger_pattern` alone
    /// (`GuardValidator::matches_trigger`). How close the rule's text sits to
    /// the payload never reaches a verdict; it only decided whether the rule
    /// was offered to the trigger match at all. Firing can only grow with the
    /// candidate set, so any nearest-neighbour cut (the top few rows, or a
    /// distance floor) can only lose enforcement: a rule outside it did not
    /// fire even when its trigger was in the payload. Nearness is also a poor
    /// ranking here. On a snapshot of a real store, rules that govern a file
    /// were no closer to a payload about that file than other rules
    /// (measurements in PR #106), so a cut did not preferentially keep the
    /// relevant ones.
    ///
    /// Behaviour change: a rule the old cut left out, whose trigger occurs in
    /// the payload, now fires. That is the enforcement the rule asked for, but
    /// a store holding such rules will see rejections it did not see before.
    ///
    /// Cost: one store turn and one scan for both namespaces and both rule
    /// types (on `LadybugStore`, plus a shadow check per type when
    /// generation-scoped rows are listed, as in `list`; another store may
    /// list them one at a time).
    /// The scan reads every row of the table, so its cost grows with the
    /// store's size more than with the number of rules it returns. It
    /// projects no embedding column, unlike the general `search` call this
    /// replaces, which ranks every row in the namespace by distance.
    ///
    /// The guard applies its own row filter (`is_live_rule_row`, then the
    /// guard fields in `rules_from_rows`) instead of passing the store's
    /// row-class flags, as that `search` call did with `include_tasks` and
    /// `include_archived` both true. A change to the general search path's
    /// contract therefore cannot silently change which rules the guard is able
    /// to see. Archived rows are still candidates, as they were before: that
    /// call asked for them.
    ///
    /// A store failure listing this namespace or `global` is an error, so the
    /// validator rejects instead of passing with fewer rules than exist.
    ///
    /// The four rule listings (one per rule type per namespace) are the
    /// enforcement reads. They are one store read (`list_typed_pairs`), so
    /// the guard waits for the store once.
    ///
    /// A read that finds the store turn busy is retried within `retry`, the
    /// caller's window for this one read. Still busy after that
    /// is an error: the validator rejects on it.
    pub async fn candidate_rules_within(&self, retry: BusyRetry) -> Result<Vec<BehavioralRule>> {
        // A rule's expiry is judged at the time the guard started reading,
        // not after a slow or retried read.
        let now = chrono::Utc::now().timestamp();
        let pairs = self.rule_pairs();
        let listed = retry
            .read("guard rule listing", || self.store.list_typed_pairs(&pairs))
            .await;
        self.candidate_rules_from(listed, now)
    }

    /// `candidate_rules_within` with a window of its own.
    pub async fn candidate_rules(&self) -> Result<Vec<BehavioralRule>> {
        self.candidate_rules_within(BusyRetry::start()).await
    }

    /// This namespace, then `global` (once, when they are the same).
    fn rule_namespaces(&self) -> Vec<&str> {
        let own = self.namespace.as_str();
        let mut namespaces = vec![own];
        if own != "global" {
            namespaces.push("global");
        }
        namespaces
    }

    /// The `(namespace, memory_type)` listings a caller must read for
    /// [`Self::candidate_rules_from`]: both rule types in this namespace,
    /// then in `global`.
    pub(crate) fn rule_pairs(&self) -> Vec<(&str, &str)> {
        self.rule_namespaces()
            .into_iter()
            .flat_map(|namespace| RULE_MEMORY_TYPES.map(|memory_type| (namespace, memory_type)))
            .collect()
    }

    /// The enforceable candidates in `listed`, the result of one
    /// `list_typed_pairs` read that covers [`Self::rule_pairs`]; `now`
    /// is when that read started, for rule expiry. Listings of other pairs
    /// are ignored, so a caller can share one read with its own listings.
    ///
    /// A failed read is an error, for `global` too: passing with fewer rules
    /// than exist would drop blocking rules from this evaluation. The
    /// listings are one read, so a failure is the whole read, and the message
    /// names every namespace the read covered. A read that does not cover
    /// every rule listing is an error too.
    pub(crate) fn candidate_rules_from(
        &self,
        listed: Result<Vec<TypedListing>>,
        now: i64,
    ) -> Result<Vec<BehavioralRule>> {
        let own = self.namespace.as_str();
        let mut listed = listed.with_context(|| {
            let namespaces: Vec<String> = self
                .rule_namespaces()
                .iter()
                .map(|n| format!("'{n}'"))
                .collect();
            format!("could not list rule rows in {}", namespaces.join(" and "))
        })?;

        let mut rows: Vec<SearchResult> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        for namespace in self.rule_namespaces() {
            for memory_type in RULE_MEMORY_TYPES {
                let Some(at) = listed
                    .iter()
                    .position(|l| l.namespace == namespace && l.memory_type == memory_type)
                else {
                    anyhow::bail!(
                        "could not list {memory_type} rows in '{namespace}': the read did not cover them"
                    );
                };
                // Take the rows out of the listing instead of copying them.
                for row in std::mem::take(&mut listed[at].rows) {
                    // The replaced `search` call dropped retired, conflicting
                    // and registry rows before returning them, so `rule` rows
                    // keep that behaviour here. `guard_rule` rows were always
                    // taken from a plain listing with no such filter, so a
                    // retired `guard_rule` still fires. That is unchanged and
                    // is a separate decision from this one.
                    if memory_type == "rule" && !is_live_rule_row(&row.payload.metadata, now) {
                        continue;
                    }
                    if seen_ids.insert(row.id.clone()) {
                        rows.push(row);
                    }
                }
            }
        }

        // Count the rules the guard can enforce, not every listed row: a
        // namespace with many generic `rule` memories (or any other row type
        // the listing returns) must not trip the cap when few are enforceable.
        rules_within_cap(own, rows)
    }

    /// Record one firing of a rule: bump its persisted `hit_count` by one.
    ///
    /// `hit_count` is the only record of how often a rule actually fired, and
    /// it was read as a live signal while nothing ever wrote it -- so every
    /// consumer of the field was reading a constant zero.
    ///
    /// The bump reads the row, changes this one field, and writes the row
    /// back with the vector it already had: the rule keeps its embedding and
    /// its identity, and only the counter moves.
    pub async fn increment_hit_count(&self, rule_id: &str) -> Result<()> {
        let (target_ns, _vector, payload) =
            if let Some((v, p)) = self.store.get(&self.namespace, rule_id).await? {
                (self.namespace.as_str(), v, p)
            } else if self.namespace != "global" {
                let Some((v, p)) = self.store.get("global", rule_id).await? else {
                    return Ok(());
                };
                ("global", v, p)
            } else {
                // The rule is gone. There is nothing left to count, and inventing
                // a row for a rule that no longer exists would resurrect it.
                return Ok(());
            };

        if !payload.metadata.is_object() {
            anyhow::bail!("rule {rule_id} carries metadata that is not an object");
        }

        // The increment is one write turn in the store, so two validators
        // firing the same rule serialize instead of overwriting each other's
        // read (the old get/modify/upsert pair lost updates). The resolution
        // above only names the namespace; the counter itself is atomic.
        self.store
            .increment_metadata_counter(target_ns, rule_id, "hit_count")
            .await
            .context("Failed to record the rule hit")?;

        Ok(())
    }
}

/// Whether a `rule` row is live: not retired, not an unresolved mesh conflict
/// and not a registry row. These are the row classes the general search drops
/// before a row can be returned, which the guard's earlier `search` call
/// relied on and a plain listing does not do.
fn is_live_rule_row(metadata: &serde_json::Value, now: i64) -> bool {
    !crate::store::ladybug::is_retired_at(metadata, now)
        && !crate::synaptic_mesh::conflict::is_conflicting_metadata(metadata)
        && !crate::registry::is_registry_row(metadata)
}

/// The metadata fields every guard rule carries; `try_parse_rule_row` needs
/// all of them.
const GUARD_FIELDS: [&str; 6] = [
    "id",
    "version",
    "rule_class",
    "trigger_pattern",
    "hit_count",
    "status",
];

/// Turn listed rows into guard rules, dropping every row that cannot prove it
/// is a rule: wrong memory type, or missing any of the guard fields. A pure
/// pass over the rows so the filtering is testable without a store.
pub(crate) fn rules_from_rows(rows: Vec<SearchResult>) -> Vec<BehavioralRule> {
    rows.into_iter()
        .filter(|result| RULE_MEMORY_TYPES.contains(&result.payload.memory_type.as_str()))
        .filter_map(|result| {
            if let Some(rule) = try_parse_rule_row(&result) {
                return Some(rule);
            }
            // An ordinary `rule` memory carries none of the guard fields. It
            // is not a guard rule, so skipping it is not worth a log line:
            // the guard lists every `rule` row on every evaluation.
            let metadata = &result.payload.metadata;
            if result.payload.memory_type == "rule"
                && !GUARD_FIELDS
                    .iter()
                    .any(|field| metadata.get(field).is_some())
            {
                return None;
            }
            // A `guard_rule` row, or a `rule` row with some guard fields,
            // that does not parse is a corrupt guard rule: the drop is logged
            // so it is visible instead of silently ignored.
            tracing::warn!(
                "guard rule row {} missing required metadata field",
                result.id
            );
            None
        })
        .collect()
}

/// Extract the rule fields from one search row's metadata. `None` means the
/// row is missing at least one required field (`id`, `version`, `rule_class`,
/// `trigger_pattern`, `hit_count`, `status`).
fn try_parse_rule_row(result: &crate::traits::SearchResult) -> Option<BehavioralRule> {
    let metadata = &result.payload.metadata;
    Some(BehavioralRule {
        id: metadata.get("id")?.as_str()?.to_string(),
        version: metadata.get("version")?.as_u64()? as u32,
        rule_class: metadata.get("rule_class")?.as_str()?.to_string(),
        trigger_pattern: metadata.get("trigger_pattern")?.as_str()?.to_string(),
        hit_count: metadata.get("hit_count")?.as_u64()? as u32,
        status: metadata.get("status")?.as_str()?.to_string(),
        constraint_text: result.payload.content.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ladybug::is_store_busy;
    use crate::traits::{MemoryPayload, SearchResult};
    use serde_json::json;

    fn rule_row(id: &str, score: f32, memory_type: &str) -> SearchResult {
        SearchResult {
            id: id.to_string(),
            score,
            payload: MemoryPayload {
                content: "always use podman, never docker".to_string(),
                user_id: "guard".to_string(),
                memory_type: memory_type.to_string(),
                agent_name: Some("neurostrata-guard".to_string()),
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({
                    "id": id,
                    "version": 1,
                    "rule_class": "blocking",
                    "trigger_pattern": "docker",
                    "hit_count": 0,
                    "status": "active",
                }),
            },
            evidence: None,
        }
    }

    #[tokio::test]
    async fn test_guard_rule_storage() {
        use crate::guard::models::BehavioralRule;
        use crate::guard::testkit::{MockStore, StubEmbedder};
        use crate::traits::{Embedder, VectorStore};

        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        let matcher = SemanticEvaluator::new(store, embedder, "guard");

        let rule = BehavioralRule {
            id: "rule-podman".to_string(),
            version: 1,
            rule_class: "blocking".to_string(),
            trigger_pattern: "docker".to_string(),
            constraint_text: "always use podman, never docker".to_string(),
            hit_count: 0,
            status: "active".to_string(),
        };
        matcher
            .add_constraint(rule)
            .await
            .expect("storing a guard rule must succeed");

        let rules = matcher
            .candidate_rules()
            .await
            .expect("listing candidate rules must succeed");

        assert!(
            rules
                .iter()
                .any(|r| r.id == "rule-podman"
                    && r.constraint_text == "always use podman, never docker"),
            "stored guard rule must be a candidate, got: {rules:?}"
        );
    }

    async fn seed(
        store: &Arc<dyn VectorStore>,
        namespace: &str,
        id: &str,
        memory_type: &str,
        metadata: serde_json::Value,
    ) {
        let mut payload = rule_row(id, 0.0, memory_type).payload;
        payload.metadata = metadata;
        store
            .upsert(namespace, id, vec![0.0; 4], payload)
            .await
            .expect("seeding a row must succeed");
    }

    fn guard_fields(id: &str, trigger: &str) -> serde_json::Value {
        json!({
            "id": id, "version": 1, "rule_class": "blocking",
            "trigger_pattern": trigger, "hit_count": 0, "status": "active",
        })
    }

    async fn candidates(store: Arc<dyn VectorStore>, namespace: &str) -> Vec<String> {
        use crate::guard::testkit::StubEmbedder;
        let mut ids: Vec<String> = SemanticEvaluator::new(store, Arc::new(StubEmbedder), namespace)
            .candidate_rules()
            .await
            .expect("listing candidate rules must succeed")
            .into_iter()
            .map(|r| r.id)
            .collect();
        ids.sort();
        ids
    }

    /// The reason candidates are listed rather than ranked: a `rule` row that
    /// carries guard fields must be offered to the trigger match however many
    /// other rules there are and however far its text is from the payload. A
    /// vector cut (top 3, or a distance floor) offered it only by luck.
    #[tokio::test]
    async fn a_rule_row_with_guard_fields_is_a_candidate_among_many_other_rules() {
        use crate::guard::testkit::MockStore;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        for i in 0..40 {
            seed(&store, "guard", &format!("plain-{i}"), "rule", json!({})).await;
        }
        seed(
            &store,
            "guard",
            "seeded-rule",
            "rule",
            guard_fields("seeded-rule", "docker"),
        )
        .await;
        seed(
            &store,
            "guard",
            "listed-guard",
            "guard_rule",
            guard_fields("listed-guard", "rm -rf"),
        )
        .await;

        assert_eq!(
            candidates(store, "guard").await,
            vec!["listed-guard".to_string(), "seeded-rule".to_string()],
            "rows without guard fields are skipped, every row with them is offered"
        );
    }

    /// The discriminator's ambiguous keys: `id`, `version` and `status` also
    /// appear on non-guard payloads, so a `rule` row carrying ONLY one of them
    /// is no proof of a guard rule. It is dropped through the logged
    /// corrupt-rule path, never offered as a candidate, and a complete guard
    /// row remains the only candidate.
    #[tokio::test]
    async fn a_rule_row_with_only_an_ambiguous_guard_key_is_not_a_candidate() {
        use crate::guard::testkit::MockStore;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ambiguous: Vec<(String, serde_json::Value)> = ["id", "version", "status"]
            .iter()
            .enumerate()
            .map(|(i, key)| {
                let value = if *key == "version" {
                    json!(1)
                } else {
                    json!("x")
                };
                (format!("ambiguous-{i}"), json!({ *key: value }))
            })
            .collect();
        for (id, metadata) in &ambiguous {
            seed(&store, "guard", id, "rule", metadata.clone()).await;
        }
        seed(&store, "guard", "plain", "rule", json!({})).await;
        seed(
            &store,
            "guard",
            "full",
            "rule",
            guard_fields("full", "docker"),
        )
        .await;
        // The doc above says the drop is through the logged corrupt-rule
        // path: assert the log, not only the candidate list. The dispatcher
        // guard is thread-local and this test is single-threaded.
        let logs = crate::util::CapturedLogs::default();
        let ids = {
            let _guard = tracing::dispatcher::set_default(&logs.warn_dispatch());
            candidates(store, "guard").await
        };
        assert_eq!(
            ids,
            vec!["full".to_string()],
            "only a complete guard row is a candidate"
        );
        let logs = logs.text();
        for (id, _) in &ambiguous {
            assert!(
                logs.contains(&format!(
                    "guard rule row {id} missing required metadata field"
                )),
                "ambiguous key row {id} must be dropped through the logged path: {logs}"
            );
        }
        assert!(
            !logs.contains("row plain "),
            "an ordinary rule is skipped silently: {logs}"
        );
    }

    /// Rows the replaced `search` call dropped before it could return them
    /// stay out: a retired rule must not start firing because the guard now
    /// lists instead of searching.
    #[tokio::test]
    async fn retired_conflicting_and_registry_rule_rows_are_not_candidates() {
        use crate::guard::testkit::MockStore;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let with = |extra: serde_json::Value| {
            let mut m = guard_fields("x", "docker");
            for (k, v) in extra.as_object().unwrap() {
                m[k] = v.clone();
            }
            m
        };
        seed(&store, "guard", "live", "rule", with(json!({}))).await;
        seed(
            &store,
            "guard",
            "retired",
            "rule",
            with(json!({ "valid_to": 1 })),
        )
        .await;
        seed(
            &store,
            "guard",
            "conflicting",
            "rule",
            with(json!({ "mesh": { "conflict": true } })),
        )
        .await;

        let ids = candidates(store, "guard").await;
        assert_eq!(
            ids,
            vec!["x".to_string()],
            "only the live row's guard id remains: {ids:?}"
        );
    }

    #[tokio::test]
    async fn global_rules_apply_in_every_namespace_without_repeating() {
        use crate::guard::testkit::MockStore;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        seed(
            &store,
            "global",
            "g-rule",
            "rule",
            guard_fields("g-rule", "docker"),
        )
        .await;
        seed(
            &store,
            "global",
            "g-guard",
            "guard_rule",
            guard_fields("g-guard", "rm -rf"),
        )
        .await;
        seed(
            &store,
            "proj",
            "p-rule",
            "rule",
            guard_fields("p-rule", "force"),
        )
        .await;

        assert_eq!(
            candidates(store.clone(), "proj").await,
            vec![
                "g-guard".to_string(),
                "g-rule".to_string(),
                "p-rule".to_string()
            ]
        );
        assert_eq!(
            candidates(store, "global").await,
            vec!["g-guard".to_string(), "g-rule".to_string()],
            "the global namespace is listed once, not twice"
        );
    }

    /// The guard's stated ceiling: at the cap it enforces, above it it
    /// refuses rather than truncating the rule set.
    #[test]
    fn listing_cap_is_honored() {
        assert!(enforce_rule_cap("probe", MAX_GUARD_RULES).is_ok());
        let err =
            enforce_rule_cap("probe", MAX_GUARD_RULES + 1).expect_err("over the cap must refuse");
        let message = err.to_string();
        assert!(message.contains("exceed the"), "{message}");
        assert!(message.contains(&MAX_GUARD_RULES.to_string()), "{message}");
    }

    /// The cap counts parsed guard rules, not listed rows: ordinary `rule`
    /// memories without guard fields must not disable the guard.
    #[test]
    fn listing_cap_counts_parsed_rules_not_rows() {
        // One enforceable rule plus far more generic rows than the cap.
        let mut rows: Vec<SearchResult> = Vec::new();
        let mut generic = rule_row("generic", 0.0, "rule");
        generic.payload.metadata = json!({"note": "not a guard rule"});
        rows.push(rule_row("enforceable", 0.0, "guard_rule"));
        rows.extend(std::iter::repeat_n(generic, MAX_GUARD_RULES + 10));

        let rules =
            rules_within_cap("probe", rows).expect("many non-guard rules must not trip the cap");
        assert_eq!(
            rules.len(),
            1,
            "only the guard-shaped row survives conversion"
        );
    }

    /// Above the cap of actually enforceable rules the guard still refuses.
    #[test]
    fn listing_cap_refuses_above_the_cap_of_parsed_rules() {
        let rows: Vec<SearchResult> = (0..=MAX_GUARD_RULES)
            .map(|i| rule_row(&format!("rule-{i}"), 0.0, "guard_rule"))
            .collect();
        let err = rules_within_cap("probe", rows).expect_err("over the cap must refuse");
        assert!(err.to_string().contains("exceed the"), "{err}");
    }

    /// A store with one blocking guard rule triggered by `docker`.
    async fn store_with_blocking_rule() -> (
        Arc<crate::store::ladybug::LadybugStore>,
        crate::guard::GuardValidator,
        tempfile::TempDir,
    ) {
        use crate::guard::testkit::StubEmbedder;
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Arc::new(
            crate::store::ladybug::LadybugStore::for_testing(dir.path().join("db"), 4)
                .expect("open temp database"),
        );
        store.init("guard").await.expect("init");
        store
            .upsert(
                "guard",
                "rule-docker",
                vec![0.0; 4],
                rule_row("rule-docker", 1.0, "guard_rule").payload,
            )
            .await
            .expect("seed the rule");
        let dyn_store: Arc<dyn VectorStore> = store.clone();
        let validator =
            crate::guard::GuardValidator::new(dyn_store, Arc::new(StubEmbedder), "guard").await;
        (store, validator, dir)
    }

    /// Another caller holds the store turn past the 250 ms read wait while
    /// the guard loads its rules. The listing is retried, and the blocking
    /// rule is still enforced once the turn frees.
    #[tokio::test(flavor = "multi_thread")]
    async fn rule_loading_waits_out_a_briefly_busy_store() {
        use crate::guard::models::ValidateVerdict;
        let (store, validator, _dir) = store_with_blocking_rule().await;

        let held = store.hold_turn_for_tests().await;
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            drop(held);
        });
        let (verdict, fired) = validator
            .validate("bash", "docker run alpine", "", false)
            .await;
        release.await.expect("release task");

        match verdict {
            ValidateVerdict::DeterministicReject { reasons, .. } => assert!(
                reasons.iter().any(|r| r.contains("Action violates rule")),
                "{reasons:?}"
            ),
            other => panic!("the blocking rule must fire after the retry: {other:?}"),
        }
        assert_eq!(fired, vec!["rule-docker".to_string()]);
    }

    /// A store still busy after every try rejects the action with the rule
    /// loading error, and the rule listing tool reports busy: neither passes
    /// with fewer rules than exist.
    #[tokio::test(flavor = "multi_thread")]
    async fn rule_loading_fails_closed_when_the_store_stays_busy() {
        use crate::guard::models::ValidateVerdict;
        let (store, validator, _dir) = store_with_blocking_rule().await;

        let held = store.hold_turn_for_tests().await;
        let (verdict, _) = validator.validate("bash", "echo hi", "", false).await;
        let listed = validator.list_rules().await;
        drop(held);

        match verdict {
            ValidateVerdict::DeterministicReject { reasons, .. } => assert!(
                reasons
                    .iter()
                    .any(|r| r.contains("Semantic evaluation error") && r.contains("busy")),
                "{reasons:?}"
            ),
            other => panic!("a busy store must reject, got {other:?}"),
        }
        let err = listed.expect_err("listing a busy store fails");
        assert!(err.contains("busy"), "{err}");
    }

    /// A mock with one rule triggered by `docker` in `guard`, and an
    /// evaluator for that namespace.
    async fn mock_with_rule() -> (Arc<crate::guard::testkit::MockStore>, SemanticEvaluator) {
        use crate::guard::testkit::{MockStore, StubEmbedder};
        let mock = Arc::new(MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        let fields = guard_fields("seeded-rule", "docker");
        seed(&store, "guard", "seeded-rule", "rule", fields).await;
        let evaluator = SemanticEvaluator::new(store, Arc::new(StubEmbedder), "guard");
        (mock, evaluator)
    }

    /// `candidate_rules_from` judges a `rule` row's expiry at the time it is
    /// given, not at the time it runs. Its callers pass the time their read
    /// started, so a rule that expires during a slow read still counts.
    #[tokio::test]
    async fn rule_expiry_is_judged_at_the_time_given() {
        let (_mock, evaluator) = mock_with_rule().await;
        let expires = chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
            .unwrap()
            .timestamp();
        let mut fields = guard_fields("expiring", "docker");
        fields["valid_to"] = json!("2030-01-01T00:00:00Z");
        let mut row = rule_row("expiring", 0.0, "rule");
        row.payload.metadata = fields;
        let listed = || -> Result<Vec<TypedListing>> {
            Ok(evaluator
                .rule_pairs()
                .into_iter()
                .map(|(namespace, memory_type)| TypedListing {
                    namespace: namespace.to_string(),
                    memory_type: memory_type.to_string(),
                    rows: if namespace == "guard" && memory_type == "rule" {
                        vec![row.clone()]
                    } else {
                        Vec::new()
                    },
                })
                .collect())
        };
        let ids = |rules: Vec<BehavioralRule>| -> Vec<String> {
            rules.into_iter().map(|r| r.id).collect()
        };
        assert_eq!(
            ids(evaluator
                .candidate_rules_from(listed(), expires - 1)
                .unwrap()),
            ["expiring"]
        );
        assert!(
            evaluator
                .candidate_rules_from(listed(), expires + 1)
                .unwrap()
                .is_empty()
        );
    }

    /// A read that does not return every rule listing is an error, not a
    /// pass with fewer rules.
    #[tokio::test]
    async fn a_read_missing_a_rule_listing_fails_closed() {
        let (_mock, evaluator) = mock_with_rule().await;
        let listed = evaluator
            .rule_pairs()
            .into_iter()
            .filter(|&(namespace, _)| namespace != "global")
            .map(|(namespace, memory_type)| TypedListing {
                namespace: namespace.to_string(),
                memory_type: memory_type.to_string(),
                rows: Vec::new(),
            })
            .collect();
        let err = evaluator
            .candidate_rules_from(Ok(listed), 0)
            .expect_err("a missing global listing must not pass");
        assert!(format!("{err:#}").contains("'global'"), "{err:#}");
    }

    /// A failed `global` listing rejects like one of the guard's own
    /// namespace, busy or not: skipping it would drop global blocking rules.
    /// Only a busy one is retried.
    #[tokio::test]
    async fn a_failed_global_rule_listing_fails_closed() {
        use crate::guard::testkit::ListFailure;
        use crate::store::ladybug::BUSY_READ_ATTEMPTS;
        for (failure, tries) in [
            (ListFailure::Busy, BUSY_READ_ATTEMPTS as usize),
            (ListFailure::Other, 1),
        ] {
            let (mock, evaluator) = mock_with_rule().await;
            mock.fail_list("global", "rule", failure, usize::MAX);
            let before = mock.list_calls();
            let retry = BusyRetry::with_window(std::time::Duration::from_secs(3600));

            let err = evaluator
                .candidate_rules_within(retry)
                .await
                .expect_err("a failed global listing must not pass with fewer rules");
            assert!(
                format!("{err:#}")
                    .starts_with("could not list rule rows in 'guard' and 'global': "),
                "{err:#}"
            );
            assert_eq!(is_store_busy(&err), failure == ListFailure::Busy, "{err:#}");
            // The listings are one read, so each try lists both of `guard`
            // and then the failing one of `global`.
            assert_eq!(mock.list_calls() - before, 3 * tries, "{failure:?}");
        }
    }

    /// A busy last listing retries the read: the listings are one read, so
    /// the retry lists them all again and the rules come out whole and in
    /// order.
    #[tokio::test]
    async fn a_busy_last_listing_retries_the_read() {
        use crate::guard::testkit::ListFailure;
        let (mock, evaluator) = mock_with_rule().await;
        let store: Arc<dyn VectorStore> = mock.clone();
        let fields = guard_fields("last-rule", "podman");
        seed(&store, "global", "last-rule", "guard_rule", fields).await;
        mock.fail_list("global", "guard_rule", ListFailure::Busy, 1);
        let before = mock.list_calls();
        let retry = BusyRetry::with_window(std::time::Duration::from_secs(3600));

        let rules = evaluator
            .candidate_rules_within(retry)
            .await
            .expect("the retry lists the last type");
        let ids: Vec<&str> = rules.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["seeded-rule", "last-rule"]);
        assert_eq!(mock.list_calls() - before, 8, "four listings, twice");
    }

    /// Retry budget for a concurrent hit-count write. The store's write-queue
    /// wait is 250 ms, so 16 attempts (15 sleeps of at most 100 ms, about
    /// 1.5 s) cover several queue waits; the wall-clock budget keeps a
    /// pathological sequence from running for minutes even while attempts
    /// remain.
    const HIT_COUNT_RETRY_ATTEMPTS: u32 = 16;
    const HIT_COUNT_RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

    /// Backoff before one retry: linear in the attempt, capped at 100 ms, plus
    /// a per-slot offset so the 25 writers do not retry in lockstep. The cap
    /// covers the slot term too, so every delay stays within 10–100 ms.
    fn hit_count_retry_backoff(attempt: u32, slot: u32) -> std::time::Duration {
        let backoff_ms = (u64::from(attempt) * 10 + u64::from(slot) * 3).min(100);
        std::time::Duration::from_millis(backoff_ms)
    }

    /// The retry decision: only a busy error that is provably pre-dispatch may
    /// be retried, and only while both the attempt and wall-clock budgets hold.
    fn hit_count_retry_delay(
        attempt: u32,
        slot: u32,
        elapsed: std::time::Duration,
        err: &anyhow::Error,
    ) -> Option<std::time::Duration> {
        (attempt < HIT_COUNT_RETRY_ATTEMPTS
            && elapsed < HIT_COUNT_RETRY_BUDGET
            && crate::store::ladybug::is_store_busy_pre_dispatch(err))
        .then(|| hit_count_retry_backoff(attempt, slot))
    }

    /// Concurrent firings of the same rule must not lose increments: the
    /// store's read-modify-write is one write turn, not a separate get and
    /// upsert.
    ///
    /// Contention is retried only when the store reports the busy failure
    /// happened before dispatch (nothing was sent), so this asserts
    /// exactly-once counting, not single-attempt admission: a retry re-runs
    /// the increment only after proving it could not have been applied.
    #[tokio::test]
    async fn concurrent_hit_counts_are_not_lost() {
        use crate::guard::testkit::StubEmbedder;
        use crate::traits::{Embedder, VectorStore};

        let dir = std::env::temp_dir().join(format!("ns-hit-count-{}", uuid::Uuid::new_v4()));
        let store: Arc<dyn VectorStore> = Arc::new(
            crate::store::ladybug::LadybugStore::for_testing(&dir, 4).expect("open temp database"),
        );
        store.init("guard").await.expect("init");
        let payload = MemoryPayload {
            content: "always use podman".to_string(),
            user_id: "guard".to_string(),
            memory_type: "guard_rule".to_string(),
            agent_name: Some("neurostrata-guard".to_string()),
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({
                "id": "rule-concurrent",
                "version": 1,
                "rule_class": "blocking",
                "trigger_pattern": "docker",
                "hit_count": 0,
                "status": "active",
            }),
        };
        store
            .upsert("guard", "rule-concurrent", vec![0.0; 4], payload)
            .await
            .expect("seed the rule");

        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        let evaluator = Arc::new(SemanticEvaluator::new(store.clone(), embedder, "guard"));
        let mut handles = Vec::new();
        for slot in 0..25u32 {
            let evaluator = evaluator.clone();
            handles.push(tokio::spawn(async move {
                // Retry only a busy error that is provably pre-dispatch: nothing was
                // dispatched, so no increment was applied and re-applying this
                // non-idempotent read-modify-write still counts the firing once. A
                // post-dispatch busy error may have landed and is returned, never
                // retried. The per-slot offset keeps the 25 writers from retrying in
                // lockstep; the attempt and wall-clock budgets bound the loop. Any
                // other error still fails loudly.
                let started = tokio::time::Instant::now();
                let mut attempts = 0u32;
                loop {
                    attempts += 1;
                    match evaluator.increment_hit_count("rule-concurrent").await {
                        Ok(()) => return Ok::<(), anyhow::Error>(()),
                        Err(err) => {
                            let Some(delay) =
                                hit_count_retry_delay(attempts, slot, started.elapsed(), &err)
                            else {
                                return Err(err);
                            };
                            tokio::time::sleep(delay).await;
                        }
                    }
                }
            }));
        }
        for handle in handles {
            handle
                .await
                .expect("task joins")
                .expect("increment succeeds");
        }

        let (_, payload) = store
            .get("guard", "rule-concurrent")
            .await
            .expect("read")
            .expect("the rule survives");
        assert_eq!(
            payload.metadata["hit_count"],
            json!(25),
            "every concurrent firing is counted exactly once"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The retry gate is discriminating, not merely "busy": a post-dispatch
    /// busy error is ambiguous for this non-idempotent read-modify-write and
    /// must surface, the attempt and wall-clock budgets must both stop it, and
    /// every backoff must stay inside the stated 10–100 ms range.
    #[test]
    fn hit_count_retry_gate_is_pre_dispatch_and_bounded() {
        use crate::store::ladybug::store_busy_error_for_test;
        use std::time::Duration;

        let pre = store_busy_error_for_test(
            "recording a guard rule hit",
            Duration::from_millis(5),
            false,
        );
        let post =
            store_busy_error_for_test("recording a guard rule hit", Duration::from_millis(5), true);
        let other = anyhow::anyhow!("a real failure");

        assert!(
            hit_count_retry_delay(1, 0, Duration::ZERO, &pre).is_some(),
            "pre-dispatch busy is safe to retry"
        );
        assert!(
            hit_count_retry_delay(1, 0, Duration::ZERO, &post).is_none(),
            "post-dispatch busy may have landed; retrying would overcount"
        );
        assert!(
            hit_count_retry_delay(1, 0, Duration::ZERO, &other).is_none(),
            "a non-busy failure is never retried"
        );
        assert!(
            hit_count_retry_delay(HIT_COUNT_RETRY_ATTEMPTS, 0, Duration::ZERO, &pre).is_none(),
            "the attempt budget is exhausted"
        );
        assert!(
            hit_count_retry_delay(1, 0, HIT_COUNT_RETRY_BUDGET, &pre).is_none(),
            "the wall-clock budget is exhausted"
        );

        let delays: Vec<u64> = (1..=HIT_COUNT_RETRY_ATTEMPTS)
            .flat_map(|attempt| (0..25).map(move |slot| (attempt, slot)))
            .map(|(attempt, slot)| hit_count_retry_backoff(attempt, slot).as_millis() as u64)
            .collect();
        assert_eq!(delays.iter().copied().min(), Some(10));
        assert_eq!(
            delays.iter().copied().max(),
            Some(100),
            "the cap covers the slot offset too"
        );
    }

    /// Sizing probe: 3,000 rules must still be listed and converted well
    /// inside the 750 ms budget the guard-3000 suite names.
    #[tokio::test]
    async fn three_thousand_rules_within_budget() {
        use crate::guard::testkit::StubEmbedder;
        use crate::traits::{Embedder, VectorStore};

        let dir = std::env::temp_dir().join(format!("ns-guard-3000-{}", uuid::Uuid::new_v4()));
        let store: Arc<dyn VectorStore> = Arc::new(
            crate::store::ladybug::LadybugStore::for_testing(&dir, 4).expect("open temp database"),
        );
        store.init("guard").await.expect("init");
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        let evaluator = SemanticEvaluator::new(store.clone(), embedder, "guard");

        for i in 0..3_000u32 {
            let payload = MemoryPayload {
                content: format!("rule {i}: always use podman"),
                user_id: "guard".to_string(),
                memory_type: "guard_rule".to_string(),
                agent_name: Some("neurostrata-guard".to_string()),
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({
                    "id": format!("rule-{i}"),
                    "version": 1,
                    "rule_class": "blocking",
                    "trigger_pattern": "docker",
                    "hit_count": 0,
                    "status": "active",
                }),
            };
            store
                .upsert("guard", &format!("rule-{i}"), vec![0.0; 4], payload)
                .await
                .expect("seed a rule");
        }

        let started = std::time::Instant::now();
        let rules = evaluator.candidate_rules().await.expect("list 3,000 rules");
        let elapsed = started.elapsed();
        assert_eq!(rules.len(), 3_000, "every rule is listed");
        assert!(
            elapsed < std::time::Duration::from_millis(750),
            "3,000-rule listing took {elapsed:?}, budget 750 ms"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stale "no rules" existence probe must not hide a real blocking rule.
    /// The listings are the enforcement reads; a separate probe can observe a
    /// different snapshot than the listing it would skip.
    #[tokio::test]
    async fn stale_negative_existence_probe_must_not_hide_a_blocking_rule() {
        use crate::guard::testkit::{MockStore, StubEmbedder};
        let mock = Arc::new(MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        seed(
            &store,
            "proj",
            "blocking-rule",
            "guard_rule",
            guard_fields("blocking-rule", "docker"),
        )
        .await;
        // Stale negative: the existence probe answers "no" while the rule row exists.
        mock.set_any_metadata_contains_result(Some(Some(false)));
        assert_eq!(
            store
                .any_metadata_contains(&["proj"], &["guard_rule"], "trigger_pattern")
                .await
                .expect("probe must answer"),
            Some(false),
            "the mocked existence probe must answer negatively"
        );

        let rules = SemanticEvaluator::new(store, Arc::new(StubEmbedder), "proj")
            .candidate_rules()
            .await
            .expect("candidate rule listing must succeed");
        let ids: Vec<String> = rules.into_iter().map(|r| r.id).collect();
        assert_eq!(
            ids,
            vec!["blocking-rule".to_string()],
            "a stale negative probe must not suppress an enforceable rule listing"
        );
    }

    /// When no rule row in the namespace or `global` carries guard fields,
    /// listing still happens (the listings are the enforcement reads) and the
    /// result is empty. A real candidate in either namespace is returned.
    #[tokio::test]
    async fn rule_rows_are_listed_and_only_guard_shaped_rows_become_candidates() {
        use crate::guard::testkit::MockStore;
        let mock = Arc::new(MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        for i in 0..40 {
            seed(
                &store,
                "proj",
                &format!("plain-{i}"),
                "rule",
                json!({ "source": "seed" }),
            )
            .await;
        }
        seed(
            &store,
            "proj",
            "a-fact",
            "fact",
            guard_fields("a-fact", "docker"),
        )
        .await;
        seed(
            &store,
            "elsewhere",
            "other-ns",
            "guard_rule",
            guard_fields("other-ns", "docker"),
        )
        .await;
        let mut wordy = rule_row("wordy", 0.0, "rule").payload;
        wordy.content = "explains what a trigger_pattern is".to_string();
        wordy.metadata =
            json!({ "superseded_reason": "a guard rule fires on trigger_pattern alone" });
        store
            .upsert("proj", "wordy", vec![0.0; 4], wordy)
            .await
            .unwrap();

        assert!(
            candidates(store.clone(), "proj").await.is_empty(),
            "rows without guard fields are not candidates"
        );
        assert_eq!(
            mock.list_calls(),
            4,
            "the four rule listings are enforcement reads even when no row qualifies"
        );

        seed(
            &store,
            "global",
            "g-guard",
            "guard_rule",
            guard_fields("g-guard", "rm -rf"),
        )
        .await;
        assert_eq!(
            candidates(store.clone(), "proj").await,
            vec!["g-guard".to_string()]
        );
        assert_eq!(
            mock.list_calls(),
            8,
            "each evaluation reads the four rule listings"
        );
    }

    /// Runs `f` and returns its warnings, so a test can tell a silent skip
    /// from a logged drop.
    fn with_captured_warnings<T>(f: impl FnOnce() -> T) -> (T, String) {
        let logs = crate::util::CapturedLogs::default();
        let out = tracing::dispatcher::with_default(&logs.warn_dispatch(), f);
        (out, logs.text())
    }

    /// Ordinary `rule` memories carry none of the guard fields. They are not
    /// guard rules, so they are skipped without a warning: the guard lists
    /// every `rule` row on every evaluation, and a warning per plain rule
    /// filled the log on every mutating tool call.
    #[test]
    fn plain_rule_rows_are_skipped_without_a_warning() {
        let rows: Vec<SearchResult> = (0..40)
            .map(|i| {
                let mut row = rule_row(&format!("plain-{i}"), 0.0, "rule");
                row.payload.metadata = json!({ "extracted_from": ["task-1"] });
                row
            })
            .collect();

        let (rules, logs) = with_captured_warnings(|| rules_from_rows(rows));

        assert!(
            rules.is_empty(),
            "plain rules are not guard rules: {rules:?}"
        );
        assert!(logs.is_empty(), "plain rules must not warn: {logs}");
    }

    /// A row that looks like a guard rule but is missing a field is corrupt:
    /// it is dropped and the drop is logged. That holds for any `guard_rule`
    /// row, and for a `rule` row that carries some but not all guard fields.
    #[test]
    fn incomplete_guard_rows_warn_and_are_dropped() {
        let mut half_rule = rule_row("half-rule", 0.0, "rule");
        half_rule.payload.metadata =
            json!({ "rule_class": "blocking", "trigger_pattern": "docker" });
        let mut guard_missing = rule_row("guard-missing", 0.0, "guard_rule");
        guard_missing
            .payload
            .metadata
            .as_object_mut()
            .unwrap()
            .remove("hit_count");
        let mut plain = rule_row("plain", 0.0, "rule");
        plain.payload.metadata = json!({});
        let rows = vec![
            half_rule,
            guard_missing,
            plain,
            rule_row("full", 0.0, "guard_rule"),
        ];

        let (rules, logs) = with_captured_warnings(|| rules_from_rows(rows));

        let ids: Vec<&str> = rules.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["full"], "only the complete row parses: {ids:?}");
        assert!(
            logs.contains("guard rule row half-rule missing required metadata field"),
            "{logs}"
        );
        assert!(
            logs.contains("guard rule row guard-missing missing required metadata field"),
            "{logs}"
        );
        assert!(
            !logs.contains("row plain "),
            "plain rule must not warn: {logs}"
        );
        assert_eq!(
            logs.lines().count(),
            2,
            "one warning per corrupt row: {logs}"
        );
    }

    /// Row conversion keeps rule types with complete guard fields and nothing
    /// else, and does not look at the score: there is no distance floor.
    #[test]
    fn rows_convert_by_type_and_fields_not_by_score() {
        let rows = vec![
            rule_row("near", 0.0, "guard_rule"),
            rule_row("far", 9.0, "guard_rule"),
            rule_row("not-a-rule", 0.0, "fact"),
        ];

        let rules = rules_from_rows(rows);

        let ids: Vec<&str> = rules.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["near", "far"], "score never decides: {ids:?}");
        assert_eq!(rules[0].trigger_pattern, "docker");
        assert_eq!(rules[0].status, "active");
    }
}
