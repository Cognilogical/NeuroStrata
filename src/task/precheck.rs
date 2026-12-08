//! AC4 task_complete pre-check — dirty-target normalization (Task 4).
//! Before gating task to Done (Lock 2), verify 0 resolvable targets remain.

/// Full AC4 pass over one namespace before completion: normalize declared
/// targets in place, then re-classify and enforce the gate (orphaned targets
/// warn and pass; resolvable declared targets block).
pub async fn normalize_and_precheck_namespace(
    store: &dyn crate::traits::VectorStore,
    namespace: &str,
) -> Result<(), String> {
    crate::events::subscribers::post_ingest_normalize::normalize_namespace_targets(
        store, namespace,
    )
    .await
    .inspect_err(|e| {
        tracing::warn!("precheck normalize_namespace_targets failed for '{namespace}': {e}");
    })?;
    let memories = store
        .list(namespace, None, None)
        .await
        .map_err(|e| e.to_string())?;
    let summary = crate::diagnostic::classify::classify_namespace_targets(namespace, &memories);
    match crate::diagnostic::classify::classify_unmatched(
        summary.materialized,
        summary.declared,
        summary.orphaned,
    ) {
        Ok(Some(warning)) => tracing::warn!("{warning}"),
        Ok(None) => {}
        Err(e) => tracing::warn!("task_complete_precheck classify_unmatched blocked: {e}"),
    }
    task_complete_precheck(&summary.declared_targets)
}

pub fn task_complete_precheck(dirty_target_ids: &[String]) -> Result<(), String> {
    if dirty_target_ids.is_empty() {
        Ok(()) // AC4 passes: doctor reports 0 resolvable targets
    } else {
        Err(format!(
            "AC4 blocked: {} resolvable targets dirty before task_complete (must normalize via ThalamicBus post-ingest subscriber)",
            dirty_target_ids.len()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn precheck_empty_ok() {
        assert!(task_complete_precheck(&[]).is_ok());
    }

    #[tokio::test]
    async fn precheck_passes_a_rule_with_a_plain_own_namespace_target() {
        let mock = crate::guard::testkit::MockStore::new();
        let store: &dyn crate::traits::VectorStore = &mock;
        let payload = |user_id: &str, metadata: serde_json::Value| crate::traits::MemoryPayload {
            content: "test row".into(),
            user_id: user_id.into(),
            memory_type: "rule".into(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata,
        };
        store
            .upsert(
                "ns",
                "ns::3::src/hello.rs",
                vec![0.0; 4],
                payload("auto-ingestor", serde_json::json!({})),
            )
            .await
            .unwrap();
        // Post-ingest normalize stores this plain form on purpose.
        store
            .upsert(
                "ns",
                "rule-1",
                vec![0.0; 4],
                payload(
                    "agent",
                    serde_json::json!({ "governs": ["ns::src/hello.rs"] }),
                ),
            )
            .await
            .unwrap();
        assert_eq!(normalize_and_precheck_namespace(store, "ns").await, Ok(()));
    }

    /// Normalization never rewrites an exact-target row, so a target such a
    /// row does not bind must not block completion: nothing could clear it.
    #[tokio::test]
    async fn precheck_passes_an_exact_rows_target_that_normalization_cannot_fix() {
        let mock = crate::guard::testkit::MockStore::new();
        let store: &dyn crate::traits::VectorStore = &mock;
        let payload = |user_id: &str, metadata: serde_json::Value| crate::traits::MemoryPayload {
            content: "test row".into(),
            user_id: user_id.into(),
            memory_type: "rule".into(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata,
        };
        store
            .upsert(
                "ns",
                "ns::3::src/hello.rs",
                vec![0.0; 4],
                payload("auto-ingestor", serde_json::json!({})),
            )
            .await
            .unwrap();
        store
            .upsert(
                "ns",
                "note-1",
                vec![0.0; 4],
                payload(
                    "agent",
                    serde_json::json!({
                        "governs": ["ns::src/hello.rs"],
                        "exact_edge_targets": true,
                    }),
                ),
            )
            .await
            .unwrap();
        assert_eq!(normalize_and_precheck_namespace(store, "ns").await, Ok(()));
    }

    /// A rule naming a moved or deleted file keeps its target: normalization
    /// must not relink it to another file whose path ends the same way.
    #[tokio::test]
    async fn precheck_keeps_a_plain_target_whose_file_is_gone() {
        let mock = crate::guard::testkit::MockStore::new();
        let store: &dyn crate::traits::VectorStore = &mock;
        let payload = |user_id: &str, metadata: serde_json::Value| crate::traits::MemoryPayload {
            content: "test row".into(),
            user_id: user_id.into(),
            memory_type: "rule".into(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata,
        };
        store
            .upsert(
                "ns",
                "ns::3::src/x.rs",
                vec![0.0; 4],
                payload("auto-ingestor", serde_json::json!({})),
            )
            .await
            .unwrap();
        store
            .upsert(
                "ns",
                "rule-1",
                vec![0.0; 4],
                payload(
                    "agent",
                    serde_json::json!({ "governs": ["ns::missing/src/x.rs"] }),
                ),
            )
            .await
            .unwrap();
        // An orphaned target warns and passes.
        assert_eq!(normalize_and_precheck_namespace(store, "ns").await, Ok(()));
        let (_, rule) = store.get("ns", "rule-1").await.unwrap().unwrap();
        assert_eq!(
            rule.metadata["governs"],
            serde_json::json!(["ns::missing/src/x.rs"])
        );
    }
}
