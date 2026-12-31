//! The read check a task reply or its saved copy holds every row to, and the
//! same check applied to the rows a hit's evidence paths name.

use crate::traits::{MemoryPayload, SearchResult, VectorStore};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

/// Visibility a row/hit must satisfy before a task reply or its saved copy quotes
/// or derives from it: search hits, related edges, conceptual bridges and
/// `task_decisions` all pass this one check. Caller-facing replies/blocks check
/// the caller's read access, while
/// saved/shared copies admit only unrestricted rows (`admin` bypasses
/// `can_read_memory`, so it must not be used to decide what a stored copy may
/// contain).
#[derive(Clone, Copy)]
pub(super) enum RuleHitVisibility<'a> {
    Principal(&'a str),
    Public,
}

pub(super) fn rule_hit_is_visible(
    visibility: RuleHitVisibility<'_>,
    payload: &MemoryPayload,
) -> bool {
    match visibility {
        RuleHitVisibility::Principal(principal) => {
            crate::rebac::can_read_memory(principal, &payload.user_id, &payload.metadata)
        }
        RuleHitVisibility::Public => !crate::rebac::is_restricted(&payload.metadata),
    }
}

/// Drops each evidence path that names a row `visibility` does not admit. The
/// task search runs as `admin`, so a readable hit can arrive through a
/// restricted row, and its path would name that row's id. Every graph node is
/// a memory row (file and code nodes are structural rows), and a path can
/// cross into a namespace this read does not cover, so an id other than the
/// hit's own that is not found in the task's namespace or `global` drops its
/// path, and a failed read drops every path that names any row, the hit's own
/// id included.
pub(super) async fn drop_unreadable_evidence(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    visibility: RuleHitVisibility<'_>,
    hits: &mut [SearchResult],
) {
    // The hit's own id is read too: a path may name another row with that
    // id (a custom store can hold one in `global` as well).
    let named = |hit: &SearchResult| -> Vec<String> {
        let edges = hit.evidence.iter().flatten().flat_map(|ev| &ev.path);
        edges
            .flat_map(|edge| [edge.source.clone(), edge.target.clone()])
            .collect()
    };
    let ids: Vec<String> = hits
        .iter()
        .flat_map(named)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if ids.is_empty() {
        return;
    }
    let namespaces: Vec<&str> = if namespace == "global" {
        vec![namespace]
    } else {
        vec![namespace, "global"]
    };
    // An id may name a row here and another in `global` (a custom store can
    // hold both): every row with it must be admitted, so a readable copy never
    // lets a restricted one through.
    let admitted: Option<HashMap<String, bool>> = match store.get_many(&namespaces, &ids).await {
        Ok(rows) => Some(rows),
        Err(err) => {
            tracing::warn!(
                namespace,
                hits = hits.len(),
                error = %err,
                "evidence visibility lookup failed; dropping every path that names a row"
            );
            None
        }
    }
    .map(|rows| {
        let mut admitted: HashMap<String, bool> = HashMap::new();
        for (id, payload) in rows {
            let visible = rule_hit_is_visible(visibility, &payload);
            *admitted.entry(id).or_insert(true) &= visible;
        }
        admitted
    });
    for hit in hits.iter_mut() {
        let own = hit.id.clone();
        let Some(evidence) = hit.evidence.as_mut() else {
            continue;
        };
        evidence.retain(|ev| {
            ev.path.iter().all(|edge| {
                [&edge.source, &edge.target]
                    .into_iter()
                    .all(|id| match &admitted {
                        // The hit itself passed the caller's check, so its own id
                        // stays unless a row with it was read and refused.
                        Some(m) if *id == own => m.get(id).copied().unwrap_or(true),
                        Some(m) => m.get(id).copied().unwrap_or(false),
                        // A failed lookup proves nothing, not even about the
                        // hit's own id (a restricted twin may share it).
                        None => false,
                    })
            })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::{EvidenceEdge, EvidenceKind, SearchEvidence};
    use serde_json::{json, Value};

    fn payload(content: &str, metadata: Value) -> MemoryPayload {
        MemoryPayload {
            content: content.to_string(),
            user_id: "kenton".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata,
        }
    }

    fn hit_via(id: &str, via: &str) -> SearchResult {
        let path = |source: &str| SearchEvidence {
            kind: EvidenceKind::OneHop,
            path: vec![EvidenceEdge {
                source: source.to_string(),
                relation: "RELATES_TO".to_string(),
                target: id.to_string(),
            }],
            explanation: format!("reached from {source}"),
            derivation: Vec::new(),
        };
        SearchResult {
            id: id.to_string(),
            score: 1.0,
            payload: payload("readable rule", json!({})),
            evidence: Some(vec![
                SearchEvidence {
                    kind: EvidenceKind::DirectMatch,
                    path: Vec::new(),
                    explanation: "direct".to_string(),
                    derivation: Vec::new(),
                },
                path(via),
                path("public-seed"),
            ]),
        }
    }

    /// A path through an alice-only row is shown to alice, and dropped for
    /// bob and for the saved copy; the direct match and the path through a
    /// public row stay for everyone.
    #[tokio::test]
    async fn evidence_naming_a_restricted_row_is_dropped_for_non_readers() {
        let dir = std::env::temp_dir().join(format!("ns-hitvis-{}", uuid::Uuid::new_v4()));
        let store: Arc<dyn VectorStore> = Arc::new(
            crate::store::ladybug::LadybugStore::for_testing(&dir, 4).expect("open temp database"),
        );
        store.init("VisNs").await.expect("init");
        for (id, metadata) in [
            ("restricted-seed", json!({"visible_to": ["alice"]})),
            ("public-seed", json!({})),
        ] {
            store
                .upsert("VisNs", id, vec![0.5f32; 4], payload(id, metadata))
                .await
                .expect("upsert");
        }
        let cases = [
            ("bob", RuleHitVisibility::Principal("bob"), false),
            ("public", RuleHitVisibility::Public, false),
            ("alice", RuleHitVisibility::Principal("alice"), true),
        ];
        for (label, visibility, sees_restricted) in cases {
            let mut hits = vec![hit_via("readable-rule", "restricted-seed")];
            drop_unreadable_evidence(&store, "VisNs", visibility, &mut hits).await;
            let text = serde_json::to_string(&hits[0].evidence).expect("serialize");
            assert_eq!(
                text.contains("restricted-seed"),
                sees_restricted,
                "{label}: {text}"
            );
            assert!(text.contains("public-seed"), "{label}: {text}");
            assert!(text.contains("direct"), "{label}: {text}");
        }
    }

    /// A path through a restricted row in another namespace is dropped for
    /// every reader, alice included: that row cannot be read from here, so the
    /// check fails closed. A path through a public `global` row stays.
    #[tokio::test]
    async fn evidence_naming_a_row_in_another_namespace_is_dropped() {
        let dir = std::env::temp_dir().join(format!("ns-hitvis-{}", uuid::Uuid::new_v4()));
        let store: Arc<dyn VectorStore> = Arc::new(
            crate::store::ladybug::LadybugStore::for_testing(&dir, 4).expect("open temp database"),
        );
        for (namespace, id, metadata) in [
            (
                "OtherNs",
                "foreign-restricted",
                json!({"visible_to": ["alice"]}),
            ),
            ("global", "public-seed", json!({})),
        ] {
            store.init(namespace).await.expect("init");
            store
                .upsert(namespace, id, vec![0.5f32; 4], payload(id, metadata))
                .await
                .expect("upsert");
        }
        store.init("VisNs").await.expect("init");
        let cases = [
            ("bob", RuleHitVisibility::Principal("bob")),
            ("public", RuleHitVisibility::Public),
            ("alice", RuleHitVisibility::Principal("alice")),
        ];
        for (label, visibility) in cases {
            let mut hits = vec![hit_via("readable-rule", "foreign-restricted")];
            drop_unreadable_evidence(&store, "VisNs", visibility, &mut hits).await;
            let text = serde_json::to_string(&hits[0].evidence).expect("serialize");
            assert!(!text.contains("foreign-restricted"), "{label}: {text}");
            assert!(text.contains("public-seed"), "{label}: {text}");
            assert!(text.contains("direct"), "{label}: {text}");
        }
    }

    /// An id with a restricted row here and a public row in `global` (which a
    /// custom store can hold) keeps its path only for a reader of both: the
    /// public row, read last, does not overwrite the restricted row's answer.
    #[tokio::test]
    async fn a_public_global_twin_does_not_admit_a_restricted_row() {
        let store: Arc<dyn VectorStore> = Arc::new(crate::guard::testkit::MockStore::new());
        for (namespace, metadata) in [
            ("VisNs", json!({"visible_to": ["alice"]})),
            ("global", json!({})),
        ] {
            store
                .upsert(
                    namespace,
                    "twin",
                    vec![0.5f32; 4],
                    payload("twin", metadata),
                )
                .await
                .expect("upsert");
        }
        let cases = [
            ("bob", RuleHitVisibility::Principal("bob"), false),
            ("public", RuleHitVisibility::Public, false),
            ("alice", RuleHitVisibility::Principal("alice"), true),
        ];
        for (label, visibility, keeps) in cases {
            let mut hits = vec![hit_via("readable-rule", "twin")];
            drop_unreadable_evidence(&store, "VisNs", visibility, &mut hits).await;
            let text = serde_json::to_string(&hits[0].evidence).expect("serialize");
            assert_eq!(text.contains("twin"), keeps, "{label}: {text}");
            // The hit's own id gets the same check: a path from the twin to
            // itself is kept only for a reader of both rows.
            let mut own = vec![hit_via("twin", "twin")];
            drop_unreadable_evidence(&store, "VisNs", visibility, &mut own).await;
            let paths = own[0].evidence.as_ref().expect("evidence");
            let through_twin = paths
                .iter()
                .any(|ev| ev.path.iter().any(|e| e.source == "twin"));
            assert_eq!(through_twin, keeps, "{label}, own id: {paths:?}");
            assert!(paths.iter().any(|ev| ev.explanation == "direct"), "{label}");
        }
    }

    /// A failed lookup keeps no path at all, not even one that names only the
    /// hit's own id: a restricted row elsewhere may share that id. An id that
    /// the lookup finds nowhere is not admitted either, when it names
    /// another row.
    #[tokio::test]
    async fn a_failed_lookup_or_another_missing_id_keeps_no_path() {
        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        mock.init("VisNs").await.expect("init");
        let store: Arc<dyn VectorStore> = mock.clone();
        mock.set_get_many_fails_for(Some(&["VisNs", "global"]));
        // The failure is logged, not dropped silently.
        let logs = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let sink = logs.clone();
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || LogSink(sink.clone()))
            .finish();
        let guard = tracing::subscriber::set_default(sub);
        let mut logged = vec![hit_via("twin", "twin")];
        drop_unreadable_evidence(
            &store,
            "VisNs",
            RuleHitVisibility::Principal("bob"),
            &mut logged,
        )
        .await;
        drop(guard);
        let text = String::from_utf8_lossy(&logs.lock().expect("log lock")).to_string();
        let line = text
            .lines()
            .find(|l| l.contains("evidence visibility lookup failed"))
            .unwrap_or_else(|| panic!("no warning logged: {text}"));
        assert!(
            line.contains(" WARN ") && line.contains("VisNs"),
            "not a warning naming the namespace: {line}"
        );
        for (label, visibility) in [
            ("bob", RuleHitVisibility::Principal("bob")),
            ("public", RuleHitVisibility::Public),
        ] {
            let mut own = vec![hit_via("twin", "twin")];
            drop_unreadable_evidence(&store, "VisNs", visibility, &mut own).await;
            let paths = own[0].evidence.as_ref().expect("evidence");
            assert!(
                paths.iter().all(|ev| ev.path.is_empty()),
                "{label}: failed lookup kept a path: {paths:?}"
            );
            assert!(paths.iter().any(|ev| ev.explanation == "direct"), "{label}");
        }

        mock.set_get_many_fails_for(None);
        let mut missing = vec![hit_via("readable-rule", "never-stored")];
        drop_unreadable_evidence(
            &store,
            "VisNs",
            RuleHitVisibility::Principal("bob"),
            &mut missing,
        )
        .await;
        let text = serde_json::to_string(&missing[0].evidence).expect("serialize");
        assert!(!text.contains("never-stored"), "missing id kept: {text}");
    }

    struct LogSink(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for LogSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log lock").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A lookup that runs but finds no row with the hit's own id keeps the
    /// path: the hit itself already passed the caller's check.
    #[tokio::test]
    async fn an_own_id_found_nowhere_keeps_its_path() {
        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        mock.init("VisNs").await.expect("init");
        let store: Arc<dyn VectorStore> = mock.clone();
        let mut ghost = vec![hit_via("ghost", "ghost")];
        drop_unreadable_evidence(
            &store,
            "VisNs",
            RuleHitVisibility::Principal("bob"),
            &mut ghost,
        )
        .await;
        let text = serde_json::to_string(&ghost[0].evidence).expect("serialize");
        assert!(
            text.contains("reached from ghost"),
            "own id dropped: {text}"
        );
    }
}
