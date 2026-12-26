use super::*;
use crate::store::ladybug::tests::common::{
    FaultGuard, insert_row, insert_row_with_location, memory_ddl, open, rel_table_ddl, seed,
    stored_namespace,
};
use crate::store::ladybug::tests::migration::support::{
    edge_statement, memory_ddl_without_namespace,
};

/// `#9`: a forged `metadata.namespace` in a multi-tenant store is
/// quarantined, never exposed under the tenant it names.
#[tokio::test]
async fn a_forged_metadata_namespace_is_quarantined_on_a_multi_tenant_store() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("victim-row", Some("victim"), "{}"),
            &insert_row("attacker-row", Some("attacker"), "{}"),
            &insert_row("forged-row", None, r#"{"namespace":"victim"}"#),
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    assert_eq!(
        stored_namespace(&store, "forged-row").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert!(
        store
            .get("victim", "forged-row")
            .await
            .expect("victim lookup")
            .is_none()
    );
    assert!(
        store
            .get_quarantined("forged-row")
            .await
            .expect("recovery lookup")
            .is_some()
    );
}

/// `#9`: two sibling tenants are ambiguity, even when the metadata claim
/// names one of them.
#[tokio::test]
async fn ambiguous_siblings_quarantine_even_a_matching_claim() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/main.rs", None, r#"{"namespace":"beta"}"#),
            &insert_row("alpha::5::src/main.rs", Some("alpha"), "{}"),
            &insert_row("beta::5::src/main.rs", Some("beta"), "{}"),
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    assert_eq!(
        stored_namespace(&store, "src/main.rs").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert!(
        store
            .get("beta", "src/main.rs")
            .await
            .expect("beta lookup")
            .is_none()
    );
}

/// `#9`: a two-segment namespace prefix is structural evidence, so a
/// conflicting metadata claim is quarantined rather than trusted.
#[tokio::test]
async fn a_two_segment_prefix_does_not_authenticate_a_conflicting_claim() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("alpha-tenant", Some("alpha"), "{}"),
            &insert_row_with_location(
                "alpha::src/main.rs",
                None,
                r#"{"namespace":"beta"}"#,
                "src/main.rs",
            ),
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    assert_eq!(
        stored_namespace(&store, "alpha::src/main.rs")
            .await
            .as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert!(
        store
            .get("beta", "alpha::src/main.rs")
            .await
            .expect("beta lookup")
            .is_none()
    );
}

/// `#9`: pass 1 recovers a scoped row first; pass 2 then sees it as
/// structural evidence and quarantines the conflicting bare claim. The
/// store is a genuine pre-namespace-column one, which is the only reason
/// pass 1 may recover the scoped id without an independent edge.
#[tokio::test]
async fn pass_one_recovers_before_pass_two_quarantines_the_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl_without_namespace(),
        &[
            "CREATE (:Memory {id: 'alpha::7::src/a.rs', content: 'c', user_id: 'auto-ingestor', memory_type: 'file', agent_name: 'unknown', location: 'src/a.rs', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0], name: 'n'})",
            "CREATE (:Memory {id: 'src/a.rs', content: 'c', user_id: 'auto-ingestor', memory_type: 'file', agent_name: 'unknown', location: 'src/a.rs', location_lines: '', metadata: '{\"namespace\":\"beta\"}', embedding: [0.0,0.0,0.0,0.0], name: 'n'})",
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 1);
    assert_eq!(report.quarantined, 1);

    assert_eq!(
        stored_namespace(&store, "alpha::7::src/a.rs")
            .await
            .as_deref(),
        Some("alpha")
    );
    assert_eq!(
        stored_namespace(&store, "src/a.rs").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
}

/// `#9`: a tenant recovered in pass 1 is durable evidence that this is not
/// a pristine pre-namespace-column store, so an *unrelated* bare row's
/// uncorroborated metadata claim is quarantined in pass 2. The old flag was
/// snapshotted before pass 1 and stayed `false`, exposing `beta`.
#[tokio::test]
async fn pass_one_recovery_blocks_unrelated_forged_metadata_in_pass_two() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl_without_namespace(),
        &[
            "CREATE (:Memory {id: 'alpha::7::src/a.rs', content: 'c', user_id: 'auto-ingestor', memory_type: 'file', agent_name: 'unknown', location: 'src/a.rs', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0], name: 'n'})",
            "CREATE (:Memory {id: 'forged-row', content: 'c', user_id: 'auto-ingestor', memory_type: 'file', agent_name: 'unknown', location: 'forged-row', location_lines: '', metadata: '{\"namespace\":\"beta\"}', embedding: [0.0,0.0,0.0,0.0], name: 'n'})",
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 1);
    assert_eq!(report.quarantined, 1);
    assert_eq!(
        stored_namespace(&store, "alpha::7::src/a.rs")
            .await
            .as_deref(),
        Some("alpha"),
        "pass 1 recovers the generation-scoped row"
    );
    assert_eq!(
        stored_namespace(&store, "forged-row").await.as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "a tenant exists now, so the unrelated claim is not exposed"
    );
    assert!(
        store
            .get("beta", "forged-row")
            .await
            .expect("beta lookup")
            .is_none()
    );
}

/// `#3`: a syntactically valid forged scoped id must not recover a tenant by
/// itself. Pass 1 requires independent structural evidence (an incident edge
/// or a unique qualified sibling); a forged `victim::<gen>::<path>` row with
/// neither is quarantined even when a `victim` tenant and a matching forged
/// metadata claim exist.
#[tokio::test]
async fn pass_one_quarantines_forged_valid_scoped_id_without_corroboration() {
    // Subcase A: a real multi-tenant store, so the pristine exception can
    // never apply.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let statements = [
        rel_table_ddl().to_string(),
        insert_row("victim-row", Some("victim"), "{}"),
        insert_row("attacker-row", Some("attacker"), "{}"),
        // A well-formed scoped id and no evidence at all.
        insert_row_with_location("victim::7::secret", None, "{}", "secret"),
        // A well-formed scoped id and a matching metadata claim, but still
        // no independent evidence.
        insert_row_with_location(
            "victim::8::forged-meta",
            None,
            r#"{"namespace":"victim"}"#,
            "forged-meta",
        ),
        // The positive control: an incident edge pins this row to `victim`.
        insert_row_with_location("victim::9::real.rs", None, "{}", "real.rs"),
        "MATCH (a:Memory {id: 'victim::9::real.rs'}), (b:Memory {id: 'victim-row'}) \
             CREATE (a)-[:RELATES_TO {source: 'victim', valid_to: 0}]->(b)"
            .to_string(),
    ];
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);

    let store = open(&db);
    store
        .init("attacker")
        .await
        .expect("migration never blocks open");
    for forged in ["victim::7::secret", "victim::8::forged-meta"] {
        assert_eq!(
            stored_namespace(&store, forged).await.as_deref(),
            Some(QUARANTINE_NAMESPACE),
            "{forged} has no corroboration and must be quarantined"
        );
        assert!(
            store
                .get("victim", forged)
                .await
                .expect("victim lookup")
                .is_none(),
            "{forged} must never surface under the victim tenant"
        );
    }
    assert_eq!(
        stored_namespace(&store, "victim::9::real.rs")
            .await
            .as_deref(),
        Some("victim"),
        "the edge-corroborated row recovers, so the quarantines are not vacuous"
    );

    // Subcase B: a single-row store that already has a namespace column is
    // not the pristine fixture either, so an uncorroborated forged scoped id
    // is quarantined rather than exposed to the tenant it names.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "victim::7::secret",
            None,
            "{}",
            "secret",
        )],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    assert_eq!(
        stored_namespace(&store, "victim::7::secret")
            .await
            .as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert!(
        store
            .get("victim", "victim::7::secret")
            .await
            .expect("victim lookup")
            .is_none()
    );
}

/// `#9`: a store that already holds only quarantined rows is not a pristine
/// pre-namespace-column store either — the quarantine namespace is a
/// non-NULL namespace written by a modern binary.
#[tokio::test]
async fn a_quarantine_only_store_rejects_uncorroborated_metadata_claims() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("prior-orphan", Some(QUARANTINE_NAMESPACE), "{}"),
            &insert_row("forged-row", None, r#"{"namespace":"beta"}"#),
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    assert_eq!(
        stored_namespace(&store, "prior-orphan").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert_eq!(
        stored_namespace(&store, "forged-row").await.as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "quarantined rows are durable evidence of a modern store"
    );
    assert!(
        store
            .get("beta", "forged-row")
            .await
            .expect("beta lookup")
            .is_none()
    );
}

/// `#9`: an edge already incident on another tenant contradicts a
/// metadata claim, so the row is quarantined; without the edge the same
/// row is recovered.
#[tokio::test]
async fn an_incident_edge_to_another_tenant_blocks_metadata_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let statements = [
        rel_table_ddl().to_string(),
        insert_row("beta-tenant", Some("beta"), "{}"),
        insert_row_with_location("alpha::5::src/c.rs", Some("alpha"), "{}", "src/c.rs"),
        insert_row_with_location("src/c.rs", None, r#"{"namespace":"alpha"}"#, "src/c.rs"),
        edge_statement("RELATES_TO", "src/c.rs", "beta-tenant", "beta"),
        insert_row_with_location("alpha::5::src/d.rs", Some("alpha"), "{}", "src/d.rs"),
        insert_row_with_location("src/d.rs", None, r#"{"namespace":"alpha"}"#, "src/d.rs"),
    ];
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    assert_eq!(
        stored_namespace(&store, "src/c.rs").await.as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "an edge to another tenant contradicts the claim"
    );
    assert_eq!(
        stored_namespace(&store, "src/d.rs").await.as_deref(),
        Some("alpha"),
        "the corroborated sibling with no conflicting edge is recovered"
    );
}

/// `#3`: Pass 1 recovers a generation-scoped `NULL`-namespace row only when
/// the scoped namespace can actually name a tenant. An invalid scoped
/// namespace (`bad/ns::7::...`) or the reserved quarantine namespace must be
/// quarantined (or left untouched when protected), never assigned.
#[tokio::test]
async fn pass_one_never_recovers_an_invalid_or_reserved_scoped_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let reserved = format!("{QUARANTINE_NAMESPACE}::7::src/b.rs");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row_with_location("bad/ns::7::src/a.rs", None, "{}", "src/a.rs"),
            &insert_row_with_location(&reserved, None, "{}", "src/b.rs"),
            &insert_row_with_location(
                "bad/ns::7::src/c.rs",
                None,
                r#"{"eligibility":"private"}"#,
                "src/c.rs",
            ),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        split_scoped_id("bad/ns::7::src/a.rs")
            .expect("the id is generation-scoped")
            .0,
        "bad/ns"
    );
    assert_eq!(
        split_scoped_id(&reserved)
            .expect("the id is generation-scoped")
            .0,
        QUARANTINE_NAMESPACE
    );
    assert_eq!(
        stored_namespace(&store, "bad/ns::7::src/a.rs")
            .await
            .as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "a slash-bearing scoped namespace is never assigned"
    );
    assert_eq!(
        stored_namespace(&store, &reserved).await.as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "the reserved scoped namespace is never assigned"
    );
    assert_eq!(
        stored_namespace(&store, "bad/ns::7::src/c.rs").await,
        None,
        "a protected import with an invalid claim is left untouched"
    );
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 0);
    assert_eq!(report.quarantined, 2);
}

/// `#4`: the incident-edge `table_info` probe decides whether `r.source` is
/// read. A probe failure must abort recovery, not silently omit that
/// evidence and recover a row with a conflicting edge `source` into the
/// wrong tenant.
#[tokio::test]
async fn an_incident_edge_probe_failure_aborts_namespace_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            rel_table_ddl(),
            &insert_row("alpha-node", Some("alpha"), "{}"),
            &insert_row_with_location("alpha::7::src/main.rs", None, "{}", "src/main.rs"),
            "MATCH (a:Memory {id: 'alpha::7::src/main.rs'}), (b:Memory {id: 'alpha-node'}) \
                 CREATE (a)-[:RELATES_TO {source: 'beta'}]->(b)",
        ],
    );

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::EdgeTableInfoProbe]);
        store.init("alpha").await.expect("the open never blocks");
        let report = store.last_migration_report().expect("migration report");
        assert!(
            report
                .skipped_reason
                .as_deref()
                .unwrap_or_default()
                .contains("namespace_recovery_failed"),
            "unexpected report: {report:?}"
        );
        assert_eq!(
            stored_namespace(&store, "alpha::7::src/main.rs").await,
            None,
            "the failed probe must not recover the row"
        );
    }

    // With the probe healthy, the conflicting edge `source` is read and the
    // row is quarantined instead of recovered.
    store.init("alpha").await.expect("the retry runs");
    assert_eq!(
        stored_namespace(&store, "alpha::7::src/main.rs")
            .await
            .as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "the conflicting edge source quarantines the row"
    );
}
