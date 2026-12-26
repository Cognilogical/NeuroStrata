use super::*;
use crate::store::ladybug::tests::common::{count_memory, insert_row, open, seed, FaultGuard};
use crate::store::ladybug::tests::migration::support::{
    memory_ddl_without_namespace, namespace_recovery_chunk_rows, namespace_recovery_state,
};

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): the sentinel payload carries
/// only the three verdicts, and the pending ids travel in bounded chunks, so
/// no statement is asked to hold the whole pending set.
#[test]
fn namespace_recovery_payload_and_chunks_round_trip() {
    let evidence = NamespaceRecoveryEvidence {
        has_namespace_column: false,
        pristine_legacy_store: true,
        saw_scoped_row: false,
        eligible_ids: ["b".to_string(), "a".to_string()].into_iter().collect(),
    };
    let payload = evidence.to_payload();
    assert_eq!(
        NamespaceRecoveryHeader::from_payload(&payload),
        Some(NamespaceRecoveryHeader {
            has_namespace_column: false,
            pristine_legacy_store: true,
            saw_scoped_row: false,
        })
    );
    assert!(
        !payload.contains("eligible_ids") && !payload.contains("\"a\""),
        "the sentinel carries no id payload: {payload}"
    );
    let chunks = namespace_recovery_chunk_payloads(&evidence.eligible_ids);
    assert_eq!(chunks, vec![r#"["a","b"]"#.to_string()]);
    // A payload that lost a field, or carries the wrong type, is refused
    // rather than half-restored.
    assert_eq!(
        NamespaceRecoveryHeader::from_payload(r#"{"pristine_legacy_store":true}"#),
        None
    );
    assert_eq!(
        NamespaceRecoveryHeader::from_payload(
            r#"{"has_namespace_column":false,"pristine_legacy_store":true,"saw_scoped_row":"no"}"#
        ),
        None
    );
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): chunking is what bounds the
/// persisted eligibility. Thousands of long ids must produce many chunks,
/// none of them near the engine's statement bound, and lose nothing.
#[test]
fn namespace_recovery_chunks_bound_thousands_of_long_ids() {
    let ids: BTreeSet<String> = (0..4000)
        .map(|index| format!("src/{:0>8}/{}.rs", index, "x".repeat(200)))
        .collect();
    let chunks = namespace_recovery_chunk_payloads(&ids);
    assert!(
        chunks.len() > 100,
        "4000 long ids must span many chunks, got {}",
        chunks.len()
    );
    for chunk in &chunks {
        let literal = escape_ladybug_string(chunk);
        assert!(
            literal.len() <= NAMESPACE_RECOVERY_CHUNK_MAX_BYTES,
            "a chunk payload literal must stay bounded, got {} bytes",
            literal.len()
        );
        let parsed: Vec<String> = serde_json::from_str(chunk).expect("a JSON id array");
        assert!(!parsed.is_empty(), "no empty chunk is written");
    }
    let restored: BTreeSet<String> = chunks
        .iter()
        .flat_map(|chunk| serde_json::from_str::<Vec<String>>(chunk).expect("id array"))
        .collect();
    assert_eq!(restored, ids, "chunking loses no id and invents none");
}

/// PR #485 review (`PRRT_kwDOSGVZFM69QU8y`): the bounded chunks have to work
/// through a real store, not just in memory. A pristine legacy store with
/// thousands of long pending ids is interrupted after its first mutation;
/// the ledger must hold the ids in many bounded rows and the retry must
/// recover every original row with zero quarantine.
#[tokio::test]
async fn an_interrupted_recovery_chunks_thousands_of_long_ids_and_still_completes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let ids: Vec<String> = (0..2000)
        .map(|index| format!("src/{:0>8}/{}.rs", index, "x".repeat(180)))
        .collect();
    let statements: Vec<String> = ids
        .iter()
        .map(|id| insert_row(id, None, r#"{"namespace":"alpha"}"#))
        .collect();
    let statement_refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl_without_namespace(), &statement_refs);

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
    }
    assert_eq!(
        namespace_recovery_state(&store).await.as_deref(),
        Some("in_progress")
    );
    let chunks = namespace_recovery_chunk_rows(&store).await;
    assert!(
        chunks.len() > 20,
        "the pending set must be spread over many bounded rows, got {}",
        chunks.len()
    );
    let mut ledger_ids: BTreeSet<String> = BTreeSet::new();
    for (position, (index, payload)) in chunks.iter().enumerate() {
        assert_eq!(*index, position, "the chunk sequence is contiguous");
        assert!(
            escape_ladybug_string(payload).len() <= NAMESPACE_RECOVERY_CHUNK_MAX_BYTES,
            "chunk {index} exceeds the statement bound"
        );
        ledger_ids.extend(serde_json::from_str::<Vec<String>>(payload).expect("id array"));
    }
    assert_eq!(
        ledger_ids,
        ids.iter().cloned().collect::<BTreeSet<_>>(),
        "the ledger holds every original id and nothing else"
    );

    store.init("alpha").await.expect("the retry completes");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.skipped_reason, None, "unexpected report: {report:?}");
    assert_eq!(
        report.null_namespace_recovered,
        ids.len() - 1,
        "the retry recovers every remaining original row: {report:?}"
    );
    assert_eq!(
        report.quarantined, 0,
        "restored eligibility quarantines nothing: {report:?}"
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
    assert!(
        namespace_recovery_chunk_rows(&store).await.is_empty(),
        "a complete ledger drops its chunk rows"
    );
}
