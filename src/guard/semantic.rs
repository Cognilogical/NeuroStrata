//! Semantic evaluator over the behavioral rules stored in LadyBugDB.
//!
//! Validates actions against behavioral rules stored as memories in the 'guard' namespace.
//! Each rule is embedded and stored with memory_type="guard_rule". Embedding a rule when
//! it is written keeps it searchable by the general search surfaces; the guard itself
//! reads rules by listing them (see `candidate_rules`), not by vector search.

use crate::guard::models::BehavioralRule;
use crate::store::ladybug::{is_store_busy, BusyRetry};
use crate::traits::{Embedder, MemoryPayload, SearchResult, VectorStore};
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

/// A metadata key every guard rule carries (`try_parse_rule_row` requires
/// it), spelled as it appears as a key in any JSON text: quoted, whatever
/// spacing or line breaks follow. A rule row whose metadata text lacks it
/// cannot be a rule. The word inside a string value (a `superseded_reason`
/// that talks about trigger patterns) is stored with escaped quotes, so it
/// does not match and does not turn the skip off for the namespace. No colon:
/// a store that kept spaced or pretty-printed JSON would then answer "no"
/// while a rule exists, and the guard would skip that rule.
const GUARD_RULE_KEY: &str = "\"trigger_pattern\"";

pub struct SemanticEvaluator {
    store: Arc<dyn VectorStore>,
    embedder: Arc<dyn Embedder>,
    namespace: String,
    /// Tests only: skip the existence check, so a test can compare the
    /// checked path with the plain listing on the same store.
    #[cfg(test)]
    list_only: bool,
}

impl SemanticEvaluator {
    pub fn new(store: Arc<dyn VectorStore>, embedder: Arc<dyn Embedder>, namespace: &str) -> Self {
        Self {
            store,
            embedder,
            namespace: namespace.to_string(),
            #[cfg(test)]
            list_only: false,
        }
    }

    /// Tests only: always list, as the guard did before the existence check.
    #[cfg(test)]
    pub(crate) fn listing_every_time(mut self) -> Self {
        self.list_only = true;
        self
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
    /// Cost: one listing per rule type per namespace. It grows with the number
    /// of `rule` and `guard_rule` rows, not with the size of the namespace, and
    /// it projects no embedding column, unlike the general `search` call this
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
    /// Before listing, one existence query asks the store whether any rule
    /// row in these namespaces carries `trigger_pattern` in its metadata. A
    /// row without that key never becomes a rule (`try_parse_rule_row`), so
    /// when the answer is no, the listing would return no candidates and is
    /// skipped. The listings cost one query each per rule type and
    /// namespace (four per call); on a copy of a real store with 831 `rule`
    /// rows and none carrying guard fields they took ~180 ms per guard call
    /// against ~25-30 ms for the existence query. The verdict does not change:
    /// the answer is the same empty list. What the skip also drops is the
    /// per-row "missing required metadata field" warning `rules_from_rows`
    /// logs for each of those rule rows on every call. If the store cannot
    /// answer, or the query fails for a reason other than a busy turn, the
    /// guard lists as before.
    ///
    /// A read that finds the store turn busy is retried within `retry`, the
    /// window the caller shares with its other reads. Still busy after that
    /// is an error: the validator rejects on it.
    pub async fn candidate_rules_within(&self, retry: BusyRetry) -> Result<Vec<BehavioralRule>> {
        let namespaces = self.rule_namespaces();
        #[cfg(test)]
        let probe = !self.list_only;
        #[cfg(not(test))]
        let probe = true;
        if probe {
            match retry
                .read("guard rule check", || {
                    self.store.any_metadata_contains(
                        &namespaces,
                        &RULE_MEMORY_TYPES,
                        GUARD_RULE_KEY,
                    )
                })
                .await
            {
                Ok(Some(false)) => return Ok(Vec::new()),
                Ok(_) => {}
                // A busy turn would make the listings wait out the same
                // holder again, so report it.
                Err(e) if is_store_busy(&e) => return Err(e),
                Err(e) => {
                    tracing::debug!("guard rule existence check failed, listing instead: {e}");
                }
            }
        }
        self.candidate_rules_by_listing(&namespaces, retry).await
    }

    /// `candidate_rules_within`, for a call with no other reads to retry.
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

    /// The listing behind `candidate_rules`, without the existence check.
    async fn candidate_rules_by_listing(
        &self,
        namespaces: &[&str],
        retry: BusyRetry,
    ) -> Result<Vec<BehavioralRule>> {
        let now = chrono::Utc::now().timestamp();
        let own = self.namespace.as_str();

        let mut rows: Vec<SearchResult> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        for &namespace in namespaces {
            for memory_type in RULE_MEMORY_TYPES {
                // Any failure is an error, for `global` too: skipping it would
                // drop that namespace's blocking rules from this evaluation.
                let listed = retry
                    .read("guard rule listing", || {
                        self.store.list(namespace, None, Some(memory_type))
                    })
                    .await
                    .with_context(|| {
                        format!("could not list {memory_type} rows in '{namespace}'")
                    })?;
                for row in listed {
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
        for (i, key) in ["id", "version", "status"].iter().enumerate() {
            let value = if *key == "version" {
                json!(1)
            } else {
                json!("x")
            };
            let mut metadata = serde_json::Map::new();
            metadata.insert((*key).to_string(), value);
            seed(
                &store,
                "guard",
                &format!("ambiguous-{i}"),
                "rule",
                serde_json::Value::Object(metadata),
            )
            .await;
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
        assert_eq!(
            candidates(store, "guard").await,
            vec!["full".to_string()],
            "only a complete guard row is a candidate"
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
            assert!(format!("{err:#}").contains("'global'"), "{err:#}");
            assert_eq!(is_store_busy(&err), failure == ListFailure::Busy, "{err:#}");
            // Two listings of `guard`, then the tries of the failing one.
            assert_eq!(mock.list_calls() - before, 2 + tries, "{failure:?}");
        }
    }

    /// A busy last listing is retried on its own: the listings that finished
    /// before it are not read again.
    #[tokio::test]
    async fn a_busy_last_listing_is_retried_alone() {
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
        assert_eq!(mock.list_calls() - before, 5, "four listings and one retry");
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

    /// The existence check: when no rule row in the namespace or `global`
    /// carries the guard's trigger key, the rule rows are not listed at all.
    /// Rows that look close (the key on a non-rule type, the word in the
    /// content, the key in another namespace) do not turn the listing back on;
    /// one real candidate does.
    #[tokio::test]
    async fn rule_rows_are_listed_only_when_one_carries_the_trigger_key() {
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

        assert!(candidates(store.clone(), "proj").await.is_empty());
        assert_eq!(
            mock.list_calls(),
            0,
            "no rule row carries the key, so nothing is listed"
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
            4,
            "one listing per rule type in proj and global"
        );
    }

    async fn checked_and_listed(store: &Arc<dyn VectorStore>, namespace: &str) -> (String, String) {
        use crate::guard::testkit::StubEmbedder;
        let checked = SemanticEvaluator::new(store.clone(), Arc::new(StubEmbedder), namespace)
            .candidate_rules()
            .await;
        let listed = SemanticEvaluator::new(store.clone(), Arc::new(StubEmbedder), namespace)
            .listing_every_time()
            .candidate_rules()
            .await;
        (format!("{checked:?}"), format!("{listed:?}"))
    }

    /// Old path (list every time) against new path (existence check first) on
    /// a real store, over store states that grow from empty to one with
    /// project and global rules: the candidates, and the verdicts built from
    /// them, are the same at every step. The states where the check answers
    /// "no" are asserted, so the comparison covers the skipped listing.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_existence_check_never_changes_candidates_or_verdicts_on_a_real_store() {
        use crate::guard::testkit::StubEmbedder;
        use crate::guard::validator::GuardValidator;
        let dir = std::env::temp_dir().join(format!("guard-rule-check-{}", uuid::Uuid::new_v4()));
        let store: Arc<dyn VectorStore> =
            Arc::new(crate::store::LadybugStore::for_testing(&dir, 4).expect("open temp database"));
        for ns in ["proj", "global", "other", "elsewhere"] {
            store.init(ns).await.expect("create the schema");
        }

        let payloads = [
            ("bash", "cargo test --release"),
            ("bash", "docker run alpine"),
            ("bash", "rm -rf /tmp/x"),
            ("write", "scripts/helper.py"),
            (
                "edit",
                "{\"old_string\":\"a\",\"new_string\":\"git push --force\"}",
            ),
            ("read", "src/lib.rs"),
        ];
        let probe = |store: Arc<dyn VectorStore>, ns: &'static str| async move {
            let mut namespaces = vec![ns];
            if ns != "global" {
                namespaces.push("global");
            }
            store
                .any_metadata_contains(&namespaces, &RULE_MEMORY_TYPES, GUARD_RULE_KEY)
                .await
                .expect("the check answers")
        };

        type SeedRow<'a> = (&'a str, &'a str, &'a str, serde_json::Value);
        type SeedState<'a> = (&'a str, Vec<SeedRow<'a>>);
        let mut states: Vec<SeedState> = vec![
            ("empty", vec![]),
            (
                "ordinary rows only",
                vec![
                    ("proj", "fact-1", "fact", json!({ "source": "seed" })),
                    ("proj", "plain-rule", "rule", json!({ "source": "seed" })),
                    (
                        "proj",
                        "half-rule",
                        "rule",
                        json!({ "id": "half-rule", "version": 1 }),
                    ),
                    (
                        "proj",
                        "fact-with-fields",
                        "fact",
                        guard_fields("fact-with-fields", "docker"),
                    ),
                    (
                        "elsewhere",
                        "other-ns-rule",
                        "guard_rule",
                        guard_fields("other-ns-rule", "docker"),
                    ),
                    (
                        "global",
                        "global-fact",
                        "decision",
                        json!({ "note": "no rules here" }),
                    ),
                    // The word, even quoted with a colon, inside a string
                    // value: a note about the guard, not a guard rule.
                    (
                        "proj",
                        "talks-about-it",
                        "rule",
                        json!({
                            "superseded_reason": "a guard rule fires on trigger_pattern alone",
                            "note": "the \"trigger_pattern\": key decides",
                        }),
                    ),
                ],
            ),
        ];
        let mut retired = guard_fields("retired-rule", "docker");
        retired["valid_to"] = json!(1);
        let mut nested = json!({ "source": "seed" });
        nested["note"] = json!({ "trigger_pattern": "docker" });
        states.push((
            "retired rule with fields",
            vec![("proj", "retired-rule", "rule", retired)],
        ));
        states.push((
            "key nested, not a rule",
            vec![("proj", "nested-rule", "rule", nested)],
        ));
        states.push((
            "global guard rule",
            vec![(
                "global",
                "g-guard",
                "guard_rule",
                guard_fields("g-guard", "rm -rf"),
            )],
        ));
        states.push((
            "project rule with fields",
            vec![(
                "proj",
                "p-rule",
                "rule",
                guard_fields("p-rule", "docker|.py"),
            )],
        ));

        for (step, (label, rows)) in states.into_iter().enumerate() {
            for (ns, id, memory_type, metadata) in rows {
                seed(&store, ns, id, memory_type, metadata).await;
            }
            if step < 2 {
                assert_eq!(
                    probe(store.clone(), "proj").await,
                    Some(false),
                    "{label}: check says no"
                );
                assert_eq!(
                    probe(store.clone(), "global").await,
                    Some(false),
                    "{label}: check says no"
                );
            } else {
                assert_eq!(
                    probe(store.clone(), "proj").await,
                    Some(true),
                    "{label}: check says yes"
                );
            }
            for ns in ["proj", "global", "other"] {
                let (checked, listed) = checked_and_listed(&store, ns).await;
                assert_eq!(checked, listed, "{label}, {ns}: candidates differ");
                for (action, payload) in payloads {
                    // Each path gets its own validator; a firing rule bumps its
                    // hit_count, which the verdict does not carry.
                    let new = GuardValidator::new(store.clone(), Arc::new(StubEmbedder), ns).await;
                    let old = GuardValidator::new(store.clone(), Arc::new(StubEmbedder), ns)
                        .await
                        .listing_every_time();
                    let new =
                        serde_json::to_string(&new.validate(action, payload, "/tmp", false).await)
                            .unwrap();
                    let old =
                        serde_json::to_string(&old.validate(action, payload, "/tmp", false).await)
                            .unwrap();
                    assert_eq!(
                        new, old,
                        "{label}, {ns}, {action} {payload}: verdicts differ"
                    );
                }
            }
        }
        // Windows refuses to delete files the store still holds open.
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The needle matches the key in every JSON layout a rule row could be
    /// stored in, and never the word inside a string value. A layout it
    /// missed would make the check say "no" while a rule exists.
    #[test]
    fn the_rule_key_is_found_in_any_json_layout_and_not_in_text() {
        let rule = guard_fields("r", "docker");
        for text in [
            serde_json::to_string(&rule).unwrap(),
            serde_json::to_string_pretty(&rule).unwrap(),
            r#"{ "id" : "r", "trigger_pattern" : "docker" }"#.to_string(),
            "{\"trigger_pattern\"\n:\t\"docker\"}".to_string(),
        ] {
            assert!(text.contains(GUARD_RULE_KEY), "key missed in {text}");
        }
        for value in [
            json!({ "note": "the \"trigger_pattern\": key decides" }),
            json!({ "note": "\"trigger_pattern\"" }),
            json!({ "superseded_reason": "fires on trigger_pattern alone" }),
        ] {
            let text = serde_json::to_string(&value).unwrap();
            assert!(!text.contains(GUARD_RULE_KEY), "text matched in {text}");
        }
    }

    /// The same comparison on a copy of a real store, over recorded guard
    /// inputs (JSON lines with `namespace`, `tool` and `payload`), first as the
    /// store is and then with one global guard rule added. Writes to the copy.
    ///
    /// ```text
    /// NEUROSTRATA_GUARD_EQUIV_DB=<copy of ladybug.db> NEUROSTRATA_GUARD_EQUIV_INPUTS=<a.jsonl;b.jsonl> \
    /// NEUROSTRATA_GUARD_EQUIV_DIMS=<the store's embedding width, default 384> \
    ///   cargo test --release --bin neurostrata-mcp -- --ignored --nocapture recorded_guard_inputs
    /// ```
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs NEUROSTRATA_GUARD_EQUIV_DB (a copy of a real store)"]
    async fn recorded_guard_inputs_get_the_same_verdict_on_both_paths() {
        use crate::guard::testkit::StubEmbedder;
        use crate::guard::validator::GuardValidator;
        let (Ok(db), Ok(inputs)) = (
            std::env::var("NEUROSTRATA_GUARD_EQUIV_DB"),
            std::env::var("NEUROSTRATA_GUARD_EQUIV_INPUTS"),
        ) else {
            eprintln!("NEUROSTRATA_GUARD_EQUIV_DB / _INPUTS not set; nothing to compare");
            return;
        };
        let dims: usize = std::env::var("NEUROSTRATA_GUARD_EQUIV_DIMS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(384);
        let store: Arc<dyn VectorStore> =
            Arc::new(crate::store::LadybugStore::new(db.as_str(), dims).expect("open the copy"));
        let mut cases: Vec<(String, String, String)> = Vec::new();
        for file in inputs.split(';').filter(|f| !f.is_empty()) {
            let text = std::fs::read_to_string(file).expect("read the inputs");
            for line in text.lines().filter(|l| !l.trim().is_empty()) {
                let v: serde_json::Value = serde_json::from_str(line).expect("a JSON line");
                cases.push((
                    v["namespace"].as_str().unwrap_or("global").to_string(),
                    v["tool"].as_str().unwrap_or("Bash").to_string(),
                    v["payload"].as_str().unwrap_or("").to_string(),
                ));
            }
        }
        assert!(!cases.is_empty(), "no recorded inputs");

        for phase in ["as recorded", "with a global guard rule"] {
            if phase != "as recorded" {
                let mut payload = rule_row("equiv-global-rule", 0.0, "guard_rule").payload;
                payload.metadata =
                    guard_fields("equiv-global-rule", "git push --force|cargo publish|.py");
                store
                    .init("global")
                    .await
                    .expect("open the global namespace");
                if let Err(e) = store
                    .upsert("global", "equiv-global-rule", vec![0.0; dims], payload)
                    .await
                {
                    panic!("seed a global rule: {e:#}");
                }
            }
            let (mut checked_ms, mut listed_ms, mut rejects) = (0.0, 0.0, 0);
            for (ns, tool, payload) in &cases {
                let checked = GuardValidator::new(store.clone(), Arc::new(StubEmbedder), ns).await;
                let listed = GuardValidator::new(store.clone(), Arc::new(StubEmbedder), ns)
                    .await
                    .listing_every_time();
                let started = std::time::Instant::now();
                let new = checked.validate(tool, payload, "", false).await;
                checked_ms += started.elapsed().as_secs_f64() * 1000.0;
                let started = std::time::Instant::now();
                let old = listed.validate(tool, payload, "", false).await;
                listed_ms += started.elapsed().as_secs_f64() * 1000.0;
                let (new, old) = (
                    serde_json::to_string(&new).unwrap(),
                    serde_json::to_string(&old).unwrap(),
                );
                assert_eq!(new, old, "{phase}: {ns} {tool} verdicts differ");
                if new.contains("DeterministicReject") {
                    rejects += 1;
                }
            }
            eprintln!(
                "COMPARED {} inputs ({phase}): identical; {rejects} rejected; checked {checked_ms:.0} ms total, listed {listed_ms:.0} ms total",
                cases.len()
            );
        }
        // Leave the copy as it was, so a second run starts from the same rules.
        store
            .delete("global", "equiv-global-rule")
            .await
            .expect("remove the seeded rule");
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
