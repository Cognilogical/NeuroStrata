use super::*;
use crate::store::ladybug::tests::common::{
    governs_count, resolve, retired_test_payload, retired_test_store, PROBE_SOURCE,
};
use serde_json::json;

#[test]
fn a_legacy_absolute_declaration_finds_the_file_it_meant() {
    let known = vec![
        "src/store/ladybug.rs".to_string(),
        "src/daemon.rs".to_string(),
    ];
    assert_eq!(
        resolve("C:/dev/projects/neurostrata/src/store/ladybug.rs", &known).as_deref(),
        Some("src/store/ladybug.rs")
    );
    // Backslashes are the same path, written the way Windows hands it over.
    assert_eq!(
        resolve(
            r"C:\dev\projects
eurostrata\src\daemon.rs",
            &known
        )
        .as_deref(),
        Some("src/daemon.rs")
    );
}

#[test]
fn an_exact_declaration_is_returned_untouched() {
    let known = vec!["src/daemon.rs".to_string()];
    assert_eq!(
        resolve("src/daemon.rs", &known).as_deref(),
        Some("src/daemon.rs")
    );
}

/// The migration doctor prescribes is a re-ingest, which qualifies every
/// id. A rule that still declares the old absolute path must follow it.
#[test]
fn a_legacy_absolute_declaration_finds_its_qualified_id() {
    let known = vec![
        "probe::src/store/ladybug.rs".to_string(),
        "probe::src/daemon.rs".to_string(),
    ];
    assert_eq!(
        resolve("C:/dev/projects/neurostrata/src/store/ladybug.rs", &known).as_deref(),
        Some("probe::src/store/ladybug.rs")
    );
    assert_eq!(
        resolve("C:/old/mylib.rs", &["probe::lib.rs".to_string()]),
        None
    );
    assert_eq!(
        resolve(
            "C:/old/src/a.rs",
            &["probe::src/a.rs".to_string(), "other::src/a.rs".to_string()]
        ),
        None,
        "a path two namespaces hold is ambiguous"
    );
}

#[test]
fn an_ambiguous_suffix_is_left_alone() {
    // A wrong edge is worse than a missing one.
    // Both "mod.rs" and "x/mod.rs" are suffixes of the declaration.
    let known = vec!["mod.rs".to_string(), "x/mod.rs".to_string()];
    assert_eq!(resolve("C:/proj/x/mod.rs", &known), None);
}

#[test]
fn a_target_that_was_never_ingested_stays_unresolved() {
    let known = vec!["src/daemon.rs".to_string()];
    assert_eq!(resolve("C:/proj/src/nowhere.rs", &known), None);
}

#[test]
fn a_declaration_prefers_its_own_namespace_then_its_exact_id_then_one_suffix() {
    // Generation 5 is active; the qualified form is now generation-scoped.
    let scoped = crate::parser::ingest::generation_scoped_id("probe", 5, "src/a.rs");
    let both = vec![scoped.clone(), "src/a.rs".to_string()];
    assert!(matches!(
        pick_declared_target("probe", 5, "src/a.rs", &both),
        crate::traits::TargetResolution::Resolved(ref id) if *id == scoped
    ));
    assert!(matches!(
        pick_declared_target("probe", 5, "src/a.rs", &["src/a.rs".to_string()]),
        crate::traits::TargetResolution::Resolved(ref id) if id == "src/a.rs"
    ));
    assert!(matches!(
        pick_declared_target("probe", 5, "C:/old/src/a.rs", std::slice::from_ref(&scoped)),
        crate::traits::TargetResolution::Resolved(ref id) if *id == scoped
    ));
    assert!(
        matches!(
            pick_declared_target(
                "probe",
                5,
                "C:/old/src/a.rs",
                &[
                    scoped.clone(),
                    crate::parser::ingest::generation_scoped_id("probe", 5, "a.rs"),
                ]
            ),
            crate::traits::TargetResolution::Ambiguous(_)
        ),
        "an ambiguous suffix is left alone"
    );
    assert!(declared_target_candidates("probe", 5, "C:/old/src/a.rs").contains(&scoped));
}

#[tokio::test]
async fn upsert_reports_unresolved_edge_target_and_declaration_index() {
    let store = retired_test_store().await;
    let report = store
        .upsert(
            "probe",
            "rule-with-deferred-edge",
            vec![0.0; 4],
            retired_test_payload(
                "rule",
                "agent",
                // A qualified cross-namespace target never gets a stub
                // (spec §3.2: stubs are only for the unqualified missing
                // case), so it still defers with `Missing`.
                json!({ "governs": ["other-ns::src/not-ingested.rs"] }),
            ),
        )
        .await
        .expect("memory write remains fail-soft");

    assert_eq!(report.id, "rule-with-deferred-edge");
    assert_eq!(report.deferred_edges.len(), 1);
    assert_eq!(report.deferred_edges[0].rel_type, "GOVERNS");
    assert_eq!(
        report.deferred_edges[0].declared_target,
        "other-ns::src/not-ingested.rs"
    );
    assert_eq!(report.deferred_edges[0].declaration_index, 0);
    assert!(matches!(
        report.deferred_edges[0].resolution,
        crate::traits::TargetResolution::Missing
    ));
}

/// A qualified declaration names one path in one namespace. When that
/// file was moved or deleted, a different file whose path ends the same
/// way is not what the rule meant, so the declaration stays unresolved.
/// Also confirms legacy absolute/Windows declarations still resolve by suffix.
#[test]
fn qualified_declaration_does_not_resolve_by_suffix_but_legacy_absolute_paths_do() {
    let known = KnownIds::new(["ns::3::src/x.rs"]);
    assert_eq!(known.resolve("ns::missing/src/x.rs"), None);
    assert_eq!(known.resolve("ns::2::missing/src/x.rs"), None);
    assert_eq!(known.resolve("other::missing/src/x.rs"), None);
    // A legacy absolute declaration still finds the file it meant,
    // even when a directory component contains `::`.
    assert_eq!(
        known.resolve("C:/proj/src/x.rs").as_deref(),
        Some("ns::3::src/x.rs")
    );
    assert_eq!(
        known.resolve("/work/dir::with::colons/src/x.rs").as_deref(),
        Some("ns::3::src/x.rs")
    );
}

#[test]
fn each_metadata_key_maps_to_its_edge_table() {
    let specs = edge_specs(&json!({
        "related_to": ["a"],
        "contained_by": ["parent"],
        "governs": ["src/lib.rs"]
    }));
    assert_eq!(specs.len(), 3);
    assert!(specs.contains(&EdgeSpec {
        rel_type: "RELATES_TO",
        target_id: "a".into(),
        points_at_target: true,
        declaration_index: 0
    }));
    assert!(specs.contains(&EdgeSpec {
        rel_type: "GOVERNS",
        target_id: "src/lib.rs".into(),
        points_at_target: true,
        declaration_index: 0
    }));
}

/// Containment points from the parent to the child, so a directory contains
/// its files rather than the other way round.
#[test]
fn containment_points_from_the_parent() {
    let specs = edge_specs(&json!({ "contained_by": ["src"] }));
    assert_eq!(specs[0].rel_type, "CONTAINS");
    assert!(!specs[0].points_at_target);
}

#[test]
fn absent_or_empty_metadata_asks_for_no_edges() {
    assert!(edge_specs(&json!({})).is_empty());
    assert!(edge_specs(&json!({ "related_to": [] })).is_empty());
    assert!(edge_specs(&json!({ "related_to": [""] })).is_empty());
    assert!(edge_specs(&json!(null)).is_empty());
}

/// A declaration naming something that was never ingested links nothing,
/// and is not counted as though it had.
#[tokio::test]
async fn a_declaration_with_no_node_behind_it_links_nothing() {
    let dir = std::env::temp_dir().join(format!("ns-relink-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let row = format!(
            "CREATE (m:Memory {{id: 'rule', namespace: 'probe', content: 'c', user_id: 'u', memory_type: 't', agent_name: 'a', location: '', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0]}})",
            escape_ladybug_string(r#"{"governs": ["src/never-ingested.rs"]}"#)
        );
    store
        .with_conn(move |conn| {
            conn.query(&row)?;
            Ok(())
        })
        .await
        .expect("seed a memory");

    assert_eq!(
        store
            .relink_edges("probe", PROBE_SOURCE)
            .await
            .expect("relink"),
        0
    );
    assert_eq!(governs_count(&store).await, 0);
}
