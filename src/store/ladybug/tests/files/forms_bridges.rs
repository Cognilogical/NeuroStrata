use super::*;
use crate::store::ladybug::tests::common::{
    create_form_scan_edge, create_form_scan_row, retired_test_payload, retired_test_store,
};
use crate::store::ladybug::tests::files::support::bridges_without_cache;
use serde_json::json;

/// Per-logical-file retrieval must rank the GLOBAL candidate pool, not each
/// spelling in isolation: a high-value hit from a later form outranks the
/// low-value hits an earlier form would have used to fill a per-form limit.
#[tokio::test]
async fn memories_for_file_forms_preserves_global_best_hit_across_form_cutoff_boundary() {
    let form_a = "src/lib.rs";
    let form_b = "/tmp/ns-v1190-project/src/lib.rs";
    let dir = std::env::temp_dir().join(format!("ns-v1190-forms-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    let store = LadybugStore::for_testing(dir.join("db"), 4).expect("open temp database");
    store.init("ns").await.expect("init namespace");

    for id in ["hit-a1", "hit-a2", "hit-a3"] {
        let mtype = if id == "hit-a3" {
            "structural"
        } else {
            "symbol"
        };
        store
            .upsert(
                "ns",
                id,
                vec![0.0; 4],
                retired_test_payload(
                    mtype,
                    "agent",
                    json!({"governs": [form_a], "locations": [{"path": form_a}]}),
                ),
            )
            .await
            .expect("seed form_a hit");
    }
    store
        .upsert(
            "ns",
            "best-rule-b1",
            vec![0.0; 4],
            retired_test_payload(
                "rule",
                "agent",
                json!({"governs": [form_b], "locations": [{"path": form_b}]}),
            ),
        )
        .await
        .expect("seed form_b rule");

    let out = store
        .memories_for_file_forms(
            "ns",
            None,
            &[form_a.to_string(), form_b.to_string()],
            None,
            false,
            &[],
            &[],
            2,
        )
        .await
        .expect("multi-form retrieval");

    assert!(
        out.hits.iter().any(|h| h.id == "best-rule-b1"),
        "global best rule must survive the per-form cutoff: {:?}",
        out.hits.iter().map(|h| h.id.as_str()).collect::<Vec<_>>()
    );
    assert!(out.hits.len() <= 2, "global limit is 2");
    let mut seen = std::collections::HashSet::new();
    assert!(
        out.hits.iter().all(|h| seen.insert(h.id.clone())),
        "hits are globally deduped"
    );
}

/// Bridge enrichment runs once on the merged per-logical-file hit set, not
/// once per spelling -- the counter must read exactly 1 for two forms.
#[tokio::test]
async fn memories_for_file_forms_enriches_bridges_once_per_logical_file() {
    crate::store::ladybug::set_bridge_enrichment_test_active(true);
    reset_bridge_enrichment_counter_for_tests();
    let form_a = "src/lib.rs";
    let form_b = "/tmp/ns-v1190-project/src/lib.rs";
    let forms = vec![form_a.to_string(), form_b.to_string()];
    let dir = std::env::temp_dir().join(format!("ns-v1190-bridges-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    let store = LadybugStore::for_testing(dir.join("db"), 4).expect("open temp database");
    store.init("ns").await.expect("init namespace");

    store
        .upsert(
            "ns",
            "seed-1",
            vec![0.0; 4],
            retired_test_payload(
                "fact",
                "agent",
                json!({"governs": [form_a], "locations": [{"path": form_a}]}),
            ),
        )
        .await
        .expect("seed seed-1");
    store
        .upsert(
            "ns",
            "seed-2",
            vec![0.0; 4],
            retired_test_payload(
                "rule",
                "agent",
                json!({"governs": [form_b], "locations": [{"path": form_b}]}),
            ),
        )
        .await
        .expect("seed seed-2");

    let out = store
        .memories_for_file_forms("ns", None, &forms, None, false, &[], &[], 10)
        .await
        .expect("ok");

    assert!(!out.hits.is_empty(), "at least one seed hit is returned");
    assert_eq!(
        bridge_enrichment_counter_for_tests(),
        1,
        "bridge enrichment runs once per logical file, not once per form"
    );
    crate::store::ladybug::set_bridge_enrichment_test_active(false);
}

/// Hits that share a file node share its neighborhood. Reading each
/// neighborhood and target row once per pass must find the same bridges
/// as reading them per hit: non-normative and same-domain targets are
/// skipped, cross-domain rules and procedures are kept, two per hit.
#[tokio::test]
async fn cached_bridge_enrichment_matches_per_hit_reads() {
    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            let file = "probe::src/shared.rs";
            create_form_scan_row(conn, file, "file", "src/shared.rs", json!({}))?;
            create_form_scan_row(
                conn,
                "probe::src/shared.rs#function:entry@1",
                "symbol",
                "src/shared.rs",
                json!({}),
            )?;
            create_form_scan_edge(
                conn,
                file,
                "probe::src/shared.rs#function:entry@1",
                "CONTAINS",
            )?;
            for i in 0..8 {
                let id = format!("rule-{i}");
                create_form_scan_row(
                    conn,
                    &id,
                    "rule",
                    "",
                    json!({"domain": ["store"], "governs": ["src/shared.rs"]}),
                )?;
                create_form_scan_edge(conn, &id, file, "GOVERNS")?;
            }
            for (id, kind, metadata) in [
                ("ui-fact", "fact", json!({"domain": ["ui"]})),
                (
                    "runtime-procedure",
                    "procedure",
                    json!({"domain": ["runtime"]}),
                ),
                ("plain-context", "context", json!({"domain": ["ui"]})),
                ("via-note", "fact", json!({"domain": ["docs"]})),
                ("deploy-rule", "rule", json!({"domain": ["deploy"]})),
            ] {
                create_form_scan_row(conn, id, kind, "", metadata)?;
            }
            for (from, to, edge) in [
                ("ui-fact", file, "GOVERNS"),
                ("runtime-procedure", file, "RELATES_TO"),
                ("plain-context", file, "RELATES_TO"),
                ("rule-0", "via-note", "RELATES_TO"),
                ("rule-3", "via-note", "RELATES_TO"),
                ("via-note", "deploy-rule", "RELATES_TO"),
            ] {
                create_form_scan_edge(conn, from, to, edge)?;
            }
            Ok(())
        })
        .await
        .unwrap();

    let types = [
        "rule".to_string(),
        "fact".to_string(),
        "procedure".to_string(),
    ];
    let cached = store
        .memories_for_file_forms(
            "probe",
            None,
            &["src/shared.rs".to_string()],
            None,
            true,
            &types,
            &[],
            20,
        )
        .await
        .unwrap()
        .hits;
    let mut reference = cached.clone();
    for hit in &mut reference {
        hit.conceptual_bridges.clear();
    }
    bridges_without_cache(&store, "probe", &mut reference).await;

    let bridges = |hits: &[MemoryHit]| {
        serde_json::to_string(
            &hits
                .iter()
                .map(|hit| (&hit.id, &hit.conceptual_bridges))
                .collect::<Vec<_>>(),
        )
        .unwrap()
    };
    assert!(
        cached.len() >= 9,
        "rules and the fact are hits: {}",
        bridges(&cached)
    );
    assert!(
        cached
            .iter()
            .filter(|hit| !hit.conceptual_bridges.is_empty())
            .count()
            >= 2,
        "the fixture must produce bridges: {}",
        bridges(&cached)
    );
    assert_eq!(bridges(&cached), bridges(&reference));
}
