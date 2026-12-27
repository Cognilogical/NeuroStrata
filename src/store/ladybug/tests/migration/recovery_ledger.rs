use super::*;
use crate::store::ladybug::tests::common::{
    count_memory, insert_row, insert_row_with_location, memory_ddl, open, query_count, seed,
    stored_namespace, FaultGuard,
};
use crate::store::ladybug::tests::migration::support::{
    memory_ddl_without_namespace, namespace_recovery_chunk_rows, namespace_recovery_payload,
    namespace_recovery_state, table_exists,
};

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): recovery's pristine evidence is
/// destroyed by its own first write, so an interrupted pass used to read
/// "not pristine" on retry and quarantine the metadata-only rows an
/// uninterrupted pass recovers. Two unrelated bare rows that both name
/// `alpha` recover cleanly uninterrupted; this is the interrupted variant,
/// on the genuine pre-namespace-column store the exception exists for. The
/// eligibility is persisted before the first column or row mutation, the
/// open stays non-blocking and reports the retry, and the retry finishes
/// with zero quarantine.
#[tokio::test]
async fn an_interrupted_recovery_keeps_metadata_eligibility_for_the_original_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl_without_namespace(),
        &[
            &insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#),
            &insert_row("src/b.rs", None, r#"{"namespace":"alpha"}"#),
        ],
    );

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(
            &store,
            &[fault_injection::Fault::NamespaceRecoveryAfterFirstRowMutation],
        );
        store
            .init("alpha")
            .await
            .expect("an interrupted recovery never blocks the open");
        let report = store.last_migration_report().expect("migration report");
        assert!(
            report
                .skipped_reason
                .as_deref()
                .unwrap_or_default()
                .contains("namespace_recovery_failed"),
            "unexpected report: {report:?}"
        );
        // The injected crash landed after exactly one row moved.
        assert_eq!(
            count_memory(&store, "m.namespace = 'alpha'").await,
            1,
            "the interrupted pass recovers exactly one row"
        );
        assert_eq!(count_memory(&store, "m.namespace IS NULL").await, 1);
        assert_eq!(
            namespace_recovery_state(&store).await.as_deref(),
            Some("in_progress"),
            "the interrupted pass leaves its eligibility durable"
        );
        assert!(
            namespace_recovery_payload(&store)
                .await
                .as_deref()
                .unwrap_or_default()
                .contains(r#""has_namespace_column":false"#),
            "the ledger keeps the pre-column store's original shape"
        );
        assert!(
            !table_exists(&store, "LegacyIdAlias").await,
            "a failed namespace leg records no aliases"
        );
    }

    store.init("alpha").await.expect("the retry completes");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.skipped_reason, None, "unexpected report: {report:?}");
    assert_eq!(
        report.null_namespace_recovered, 1,
        "the retry recovers the remaining original row: {report:?}"
    );
    assert_eq!(
        report.quarantined, 0,
        "restored eligibility quarantines nothing: {report:?}"
    );
    assert_eq!(
        stored_namespace(&store, "src/a.rs").await.as_deref(),
        Some("alpha")
    );
    assert_eq!(
        stored_namespace(&store, "src/b.rs").await.as_deref(),
        Some("alpha"),
        "the second metadata-only row is recovered, not quarantined"
    );
    assert_eq!(count_memory(&store, "m.namespace IS NULL").await, 0);
    assert_eq!(
        count_memory(&store, &format!("m.namespace = '{QUARANTINE_NAMESPACE}'")).await,
        0
    );
    assert_eq!(
        namespace_recovery_state(&store).await.as_deref(),
        Some("complete"),
        "the finished pass spends its eligibility"
    );
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): the restored eligibility covers
/// only the rows that were pending when it was captured. A NULL row inserted
/// between the interrupted pass and its retry has no structural evidence, so
/// it must be quarantined rather than inherit the interrupted pristine
/// verdict.
#[tokio::test]
async fn a_null_row_inserted_between_recovery_attempts_does_not_inherit_the_exception() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#),
            &insert_row("src/b.rs", None, r#"{"namespace":"alpha"}"#),
        ],
    );

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(
            &store,
            &[fault_injection::Fault::NamespaceRecoveryAfterFirstRowMutation],
        );
        store
            .init("alpha")
            .await
            .expect("an interrupted recovery never blocks the open");
        assert_eq!(
            namespace_recovery_state(&store).await.as_deref(),
            Some("in_progress")
        );
    }

    // A row that appears after the interruption, claiming the same tenant
    // with nothing structural behind the claim.
    let inserted = insert_row("src/c.rs", None, r#"{"namespace":"alpha"}"#);
    store
        .with_conn(move |conn| {
            conn.query(&inserted)?;
            Ok(())
        })
        .await
        .expect("the late NULL row lands");

    store.init("alpha").await.expect("the retry completes");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.skipped_reason, None, "unexpected report: {report:?}");
    assert_eq!(
        report.null_namespace_recovered, 1,
        "only the original pending row is left to recover: {report:?}"
    );
    assert_eq!(
        report.quarantined, 1,
        "the late row gets no inherited exception: {report:?}"
    );
    assert_eq!(
        stored_namespace(&store, "src/b.rs").await.as_deref(),
        Some("alpha"),
        "the original metadata-only row is still recovered"
    );
    assert_eq!(
        stored_namespace(&store, "src/c.rs").await.as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "a row that appeared after the interruption is not covered"
    );
    assert!(store
        .get("alpha", "src/c.rs")
        .await
        .expect("alpha lookup")
        .is_none());
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): the eligibility ledger is only
/// read or written when it proves it belongs to this migration. A table that
/// collides on the name is left untouched and the recovery leg fails closed
/// instead of retrying on evidence it cannot trust.
#[tokio::test]
async fn a_foreign_namespace_recovery_ledger_is_refused_and_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_row = insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#);
    seed(
            &db,
            &memory_ddl("id"),
            &[
                "CREATE NODE TABLE LegacyNamespaceRecoveryState (id STRING, payload STRING, PRIMARY KEY (id))",
                "CREATE (:LegacyNamespaceRecoveryState {id: '__legacy_namespace_recovery__', payload: 'user-data'})",
                legacy_row.as_str(),
            ],
        );

    let store = open(&db);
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
    assert!(
        report
            .skipped_reason
            .as_deref()
            .unwrap_or_default()
            .contains("incompatible schema"),
        "unexpected report: {report:?}"
    );
    assert_eq!(
        stored_namespace(&store, "src/a.rs").await,
        None,
        "the refused pass mutates no row"
    );
    assert_eq!(
            query_count(
                &store,
                "MATCH (s:LegacyNamespaceRecoveryState {id: '__legacy_namespace_recovery__'}) WHERE s.payload = 'user-data' RETURN count(s)"
                    .to_string()
            )
            .await,
            1,
            "the user-owned table is untouched"
        );
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU9h`): a crash after the final row
/// mutation but before the ledger settles leaves `in_progress` beside a
/// fully recovered store. The retry sees no pending row, so it must still
/// settle that ledger instead of returning early and leaving the store
/// permanently retryable.
#[tokio::test]
async fn an_interrupted_recovery_after_its_final_mutation_is_settled_by_the_next_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#)],
    );

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(
            &store,
            &[fault_injection::Fault::NamespaceRecoveryBeforeComplete],
        );
        store
            .init("alpha")
            .await
            .expect("an interrupted recovery never blocks the open");
        let report = store.last_migration_report().expect("migration report");
        assert!(
            report
                .skipped_reason
                .as_deref()
                .unwrap_or_default()
                .contains("namespace_recovery_failed"),
            "unexpected report: {report:?}"
        );
        // Every row is already recovered; only the ledger is unfinished.
        assert_eq!(
            stored_namespace(&store, "src/a.rs").await.as_deref(),
            Some("alpha")
        );
        assert_eq!(count_memory(&store, "m.namespace IS NULL").await, 0);
        assert_eq!(
            namespace_recovery_state(&store).await.as_deref(),
            Some("in_progress"),
            "the crash lands between the last mutation and the settlement"
        );
    }

    store.init("alpha").await.expect("the retry completes");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.skipped_reason, None, "unexpected report: {report:?}");
    assert_eq!(
        report.null_namespace_recovered, 0,
        "the retry recovers nothing: the work was already done: {report:?}"
    );
    assert_eq!(report.quarantined, 0, "unexpected report: {report:?}");
    assert_eq!(
        namespace_recovery_state(&store).await.as_deref(),
        Some("complete"),
        "an empty-pending retry settles the stranded ledger"
    );
    assert!(
        namespace_recovery_chunk_rows(&store).await.is_empty(),
        "settling the ledger drops its chunk rows"
    );
    assert_eq!(
        stored_namespace(&store, "src/a.rs").await.as_deref(),
        Some("alpha")
    );
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): only an `in_progress` ledger is
/// consulted. A completed pass spends its eligibility, so a `NULL` row that
/// appears afterwards gets the ordinary structural rules instead of
/// inheriting the pristine verdict.
#[tokio::test]
async fn a_complete_ledger_is_ignored_and_a_later_null_row_does_not_inherit_eligibility() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#),
            &insert_row("src/b.rs", None, r#"{"namespace":"alpha"}"#),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("the first open recovers");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 2);
    assert_eq!(report.quarantined, 0);
    assert_eq!(
        namespace_recovery_state(&store).await.as_deref(),
        Some("complete")
    );

    let inserted = insert_row("src/c.rs", None, r#"{"namespace":"alpha"}"#);
    store
        .with_conn(move |conn| {
            conn.query(&inserted)?;
            Ok(())
        })
        .await
        .expect("the late NULL row lands");

    drop(store);
    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("the reopened store completes");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.skipped_reason, None, "unexpected report: {report:?}");
    assert_eq!(
        report.null_namespace_recovered, 0,
        "no restored eligibility exists to apply: {report:?}"
    );
    assert_eq!(
        report.quarantined, 1,
        "the late row gets the ordinary rules: {report:?}"
    );
    assert_eq!(
        stored_namespace(&store, "src/c.rs").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert_eq!(
        stored_namespace(&store, "src/a.rs").await.as_deref(),
        Some("alpha")
    );
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): malformed persisted evidence
/// must fail the leg closed through the real reader, not only through its
/// payload parser. The rows stay untouched and the report names the reason.
#[tokio::test]
async fn a_malformed_in_progress_payload_fails_closed_through_the_recovery_leg() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let statements = ["CREATE NODE TABLE LegacyNamespaceRecoveryState (id STRING, state STRING, owner STRING, payload STRING, PRIMARY KEY (id))".to_string(),
            format!(
                "CREATE (:LegacyNamespaceRecoveryState {{id: '{NAMESPACE_RECOVERY_SENTINEL_ID}', state: 'in_progress', owner: '{NAMESPACE_RECOVERY_OWNER_TOKEN}', payload: 'not-json'}})"
            ),
            insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#)];
    let statement_refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &statement_refs);

    let store = open(&db);
    store.init("alpha").await.expect("the open never blocks");
    let report = store.last_migration_report().expect("migration report");
    let reason = report.skipped_reason.as_deref().unwrap_or_default();
    assert!(reason.contains("namespace_recovery_failed"), "{report:?}");
    assert!(
        reason.contains("unreadable namespace recovery payload"),
        "{report:?}"
    );
    assert_eq!(
        stored_namespace(&store, "src/a.rs").await,
        None,
        "the refused pass mutates no row"
    );
    assert_eq!(
            query_count(
                &store,
                format!(
                    "MATCH (s:LegacyNamespaceRecoveryState {{id: '{NAMESPACE_RECOVERY_SENTINEL_ID}'}}) WHERE s.payload = 'not-json' RETURN count(s)"
                )
            )
            .await,
            1,
            "the unreadable ledger is left as it was"
        );
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): ownership is proven per row, not
/// just at the sentinel. A forged owner or an extra row under the ledger name
/// refuses the leg and leaves the table exactly as found.
#[tokio::test]
async fn a_forged_owner_or_extra_ledger_row_is_refused_and_left_untouched() {
    let forged_schema =
            "CREATE NODE TABLE LegacyNamespaceRecoveryState (id STRING, state STRING, owner STRING, payload STRING, PRIMARY KEY (id))"
                .to_string();
    // Subcase A: the sentinel's owner token is not this migration's.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("forged-owner.lbug");
    let statements = [forged_schema.clone(),
            "CREATE (:LegacyNamespaceRecoveryState {id: '__legacy_namespace_recovery__', state: 'in_progress', owner: 'someone-else', payload: '{}'})".to_string(),
            insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#)];
    let statement_refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &statement_refs);
    let store = open(&db);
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
    assert_eq!(stored_namespace(&store, "src/a.rs").await, None);
    assert_eq!(
        query_count(
            &store,
            "MATCH (s:LegacyNamespaceRecoveryState) WHERE s.owner = 'someone-else' RETURN count(s)"
                .to_string()
        )
        .await,
        1,
        "the forged ledger is untouched"
    );
    drop(store);

    // Subcase B: a correct sentinel plus a row this migration never writes.
    let db = dir.path().join("extra-row.lbug");
    let statements = [forged_schema,
            format!(
                "CREATE (:LegacyNamespaceRecoveryState {{id: '{NAMESPACE_RECOVERY_SENTINEL_ID}', state: 'in_progress', owner: '{NAMESPACE_RECOVERY_OWNER_TOKEN}', payload: '{{\"has_namespace_column\":true,\"pristine_legacy_store\":true,\"saw_scoped_row\":false}}'}})"
            ),
            format!(
                "CREATE (:LegacyNamespaceRecoveryState {{id: 'user-extra', state: 'in_progress', owner: '{NAMESPACE_RECOVERY_OWNER_TOKEN}', payload: '[\"src/a.rs\"]'}})"
            ),
            insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#)];
    let statement_refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &statement_refs);
    let store = open(&db);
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
    assert_eq!(stored_namespace(&store, "src/a.rs").await, None);
    assert_eq!(
        query_count(
            &store,
            "MATCH (s:LegacyNamespaceRecoveryState) RETURN count(s)".to_string()
        )
        .await,
        2,
        "both foreign rows are untouched"
    );
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): the pass-1 evidence a retry
/// restores is what the interrupted pass actually decided from. A pending
/// generation-scoped row makes the store non-pristine for the
/// uncorroborated-metadata path; recomputing that on retry (where the scoped
/// row is already namespace'd) would recover a metadata-only row that the
/// uninterrupted pass quarantines.
#[tokio::test]
async fn a_pass_one_retry_keeps_the_scoped_and_precolumn_evidence_it_restored() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl_without_namespace(),
        &[
            &insert_row_with_location("alpha::7::src/evil.rs", None, "{}", "src/evil.rs"),
            &insert_row("src/a.rs", None, r#"{"namespace":"alpha"}"#),
        ],
    );

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(
            &store,
            &[fault_injection::Fault::NamespaceRecoveryAfterFirstRowMutation],
        );
        store
            .init("alpha")
            .await
            .expect("an interrupted recovery never blocks the open");
        assert_eq!(
            stored_namespace(&store, "alpha::7::src/evil.rs")
                .await
                .as_deref(),
            Some("alpha"),
            "pass 1 recovers the scoped row before the injected crash"
        );
        let payload = namespace_recovery_payload(&store).await.unwrap_or_default();
        assert!(
            payload.contains(r#""saw_scoped_row":true"#),
            "the scoped-row evidence is durable: {payload}"
        );
        assert!(
            payload.contains(r#""has_namespace_column":false"#),
            "the pre-column store shape is durable: {payload}"
        );
        assert!(
            payload.contains(r#""pristine_legacy_store":true"#),
            "the pristine verdict is durable: {payload}"
        );
    }

    store.init("alpha").await.expect("the retry completes");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.skipped_reason, None, "unexpected report: {report:?}");
    assert_eq!(
        report.null_namespace_recovered, 0,
        "the restored scoped-row evidence blocks the metadata-only recovery: {report:?}"
    );
    assert_eq!(
        report.quarantined, 1,
        "the metadata-only row is quarantined as on an uninterrupted pass: {report:?}"
    );
    assert_eq!(
        stored_namespace(&store, "src/a.rs").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert_eq!(
        namespace_recovery_state(&store).await.as_deref(),
        Some("complete")
    );
}
