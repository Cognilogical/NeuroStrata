use super::*;
use crate::store::ladybug::tests::common::{
    read_sidecar, restore_model_env, serving_descriptor_for, store_state_fixture,
    store_state_payload, without_model_env,
};
use crate::store::ladybug::tests::identity::support::{
    ATTESTATION_REL_DDLS, attestation_node_ddl, with_attestation_conn,
};
use serde_json::json;

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn schema_ready_fast_path_retries_locked_unknown_upgrade_and_migrates_data_bearing() {
    // #91, #81: the schema-ready fast path used to return
    // before the LockedUnknown upgrade could run, so a store
    // whose first init happened before serving was bound stayed
    // unrecorded for the life of the instance. The fast path
    // now retries the upgrade when serving is bound, matches
    // the configuration, and the open is verified.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("fastpath-retry-latched", "BGESmallENV15");

    // Creating process: first init binds the schema latch, no
    // serving descriptor is bound, so nothing is recorded.
    let opener = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    opener
        .init("probe")
        .await
        .expect("init binds the schema latch");
    drop(opener);

    // Reopen: the db preexists with no sidecar, so the store
    // classifies LockedUnknown. Its init latches schema_ready
    // without recording (serving is unbound again).
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir);
    assert!(matches!(
        store.cached_store_state(),
        CachedStoreState::LockedUnknown
    ));
    store
        .init("probe")
        .await
        .expect("init latches schema_ready");
    assert!(
        store
            .schema_ready
            .load(std::sync::atomic::Ordering::Acquire)
    );
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "no sidecar: serving was unbound at the init"
    );
    // Bind serving == configured and re-init on the SAME
    // instance: the fast path must retry the upgrade, attest
    // the empty table from the engine, and record the pristine
    // sidecar.
    store.set_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    store
        .init("probe")
        .await
        .expect("fast-path init retries the upgrade");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], serde_json::json!(false));
    assert_eq!(
        sidecar["descriptor"]["model"],
        serde_json::json!("BGESmallENV15")
    );
    assert!(
        matches!(store.cached_store_state(), CachedStoreState::Recorded(ref recorded) if !recorded.has_data),
        "the fast path upgraded the store to Recorded pristine"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);

    // #77 Phase B: a data-bearing LockedUnknown store — a row
    // landed through a non-serving instance, so no sidecar
    // exists — whose serving matches the configuration and
    // whose physical width equals the serving width records
    // has_data: true.
    let fx = store_state_fixture("fastpath-migrate-data-bearing", "BGESmallENV15");
    let creator = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    creator.init("probe").await.expect("init");
    drop(creator);
    let writer = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir);
    writer.init("probe").await.expect("init");
    writer
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("the row lands");
    drop(writer);
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "a landed write backfills no sidecar: the store stays LockedUnknown"
    );
    let migrant = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    assert!(matches!(
        migrant.cached_store_state(),
        CachedStoreState::LockedUnknown
    ));
    let migrated = migrant
        .migrate_locked_unknown_data_bearing_store_state()
        .await
        .expect("the migration answers");
    assert!(
        migrated,
        "a data-bearing LockedUnknown store with matching width and serving migrates"
    );
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], serde_json::json!(true));
    assert_eq!(
        sidecar["descriptor"]["model"],
        serde_json::json!("BGESmallENV15")
    );
    assert!(
        matches!(migrant.cached_store_state(), CachedStoreState::Recorded(ref recorded) if recorded.has_data),
        "the cache records the data-bearing identity"
    );
    drop(migrant);
    let _ = std::fs::remove_dir_all(&fx.root);

    // A width mismatch refuses: the physical FLOAT[4] column
    // does not equal the serving width of 8, so the migration
    // records nothing and the store stays LockedUnknown.
    let fx = store_state_fixture("fastpath-migrate-mismatch", "BGESmallENV15");
    let creator = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    creator.init("probe").await.expect("init");
    drop(creator);
    let writer = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir);
    writer.init("probe").await.expect("init");
    writer
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("the row lands");
    drop(writer);
    let mismatched = LadybugStore::for_testing(&fx.db, 8)
        .expect("reopen at a different serving width")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    let migrated = mismatched
        .migrate_locked_unknown_data_bearing_store_state()
        .await
        .expect("the migration answers");
    assert!(
        !migrated,
        "a width-mismatched store refuses to migrate: physical FLOAT[4] != serving FLOAT[8]"
    );
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "no sidecar is recorded for a width mismatch"
    );
    drop(mismatched);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[test]
fn locked_unknown_attestation_table_info_failure_leaves_store_as_found() {
    // Panel condition 2 (finding P4-F3): the #74 attestation
    // helper documents that it never refuses an open, but a
    // query-EXECUTION failure used to propagate. Here the Memory
    // table is absent, so `CALL table_info('Memory')` itself
    // fails at execution ("Memory does not exist in catalog")
    // while the store opened fine. The helper must downgrade
    // that to the same leave-as-found Ok(false) its value
    // mismatches already return — and Memory must stay absent.
    with_attestation_conn("cond2-attestation-no-memory", |conn| {
        assert!(
            conn.query("CALL table_info('Memory') RETURN *").is_err(),
            "precondition: table_info fails at execution with no Memory table"
        );
        let attested = reconcile_empty_locked_unknown_width(
            conn,
            4,
            &attestation_node_ddl(4),
            &ATTESTATION_REL_DDLS,
        );
        assert!(
            matches!(attested, Ok(false)),
            "an unexecutable table-info query leaves the store as found, got {attested:?}"
        );
        assert!(
            conn.query("CALL table_info('Memory') RETURN *").is_err(),
            "the store is left as found: Memory is still absent afterwards"
        );
    });
}

#[test]
fn locked_unknown_attestation_count_failure_leaves_store_as_found() {
    // Panel condition 2 (finding P4-F3), the count-query leg:
    // `Memory` exists in the catalog as a REL table carrying an
    // `embedding FLOAT[8]` property, so table_info executes and
    // attests a physical width — but `MATCH (m:Memory)` cannot
    // bind a rel table as a node pattern, so the count query
    // fails at execution ("Cannot bind Memory as a node pattern
    // label") while the store opened fine. The helper must
    // downgrade that to leave-as-found Ok(false) too: no
    // drop/recreate, no record, catalog exactly as found.
    with_attestation_conn("cond2-attestation-rel-memory", |conn| {
        conn.query("CREATE NODE TABLE Other (id STRING, PRIMARY KEY (id))")
            .expect("create the rel table's endpoint table");
        conn.query("CREATE REL TABLE Memory (FROM Other TO Other, embedding FLOAT[8])")
            .expect("create Memory as a rel table");
        assert!(
            conn.query("CALL table_info('Memory') RETURN *").is_ok(),
            "precondition: table_info executes for the rel-table Memory"
        );
        assert!(
            conn.query("MATCH (m:Memory) RETURN count(m)").is_err(),
            "precondition: the count query fails at execution for a rel-table Memory"
        );
        let attested = reconcile_empty_locked_unknown_width(
            conn,
            4,
            &attestation_node_ddl(4),
            &ATTESTATION_REL_DDLS,
        );
        assert!(
            matches!(attested, Ok(false)),
            "an unexecutable count query leaves the store as found, got {attested:?}"
        );
        // Left exactly as found: table_info still attests the same
        // rel-table Memory at FLOAT[8], and the count still fails.
        let mut widths = Vec::new();
        for row in conn
            .query("CALL table_info('Memory') RETURN *")
            .expect("table_info still executes afterwards")
        {
            let row = row.row_result().expect("table_info row");
            if let Some(lbug::Value::String(ty)) = row.get(2) {
                widths.push(ty.clone());
            }
        }
        assert_eq!(widths, vec!["FLOAT[8]".to_string()]);
        assert!(
            conn.query("MATCH (m:Memory) RETURN count(m)").is_err(),
            "the store is left as found: the count query still fails afterwards"
        );
    });
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn locked_unknown_stamp_step_reattests_and_skips_store_with_landed_row() {
    // Panel condition 3 (findings SA-F1 + N1): the #74 upgrade
    // attested emptiness inside init's schema closure but stamped
    // the pristine sidecar afterwards without re-checking it, so
    // a write landing between the attestation and the stamp was
    // stamped over as if the store were pristine. A deterministic
    // mid-init interleave is not constructible with existing
    // seams (no hook runs between the attestation and the stamp),
    // so this pins the behavior at the stamp-step seam itself,
    // following this program's disclosed-seam precedent: build
    // the state init would be in after a positive attestation —
    // a LockedUnknown store, serving == configured, with a row
    // now landed in the window — and invoke the stamp step
    // directly, exactly as init does.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("cond3-stamp-reattest", "BGESmallENV15");

    // The pre-sidecar store: a non-serving open creates the DB
    // file and schema but records no sidecar, so every later
    // construction classifies LockedUnknown.
    let creator = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    creator.init("probe").await.expect("init");
    drop(creator);
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "the pre-sidecar fixture carries no sidecar"
    );

    // One row lands through a second LadybugStore instance on
    // the same database — the cross-instance shape (N1): that
    // instance's per-Self write_lock shares no turn with the
    // instance that will run the stamp step. The fixtures
    // support sequential handles only, so the writer is dropped
    // before the stamping instance opens; the state the stamp
    // step then faces — LockedUnknown with a row present — is
    // exactly the state the mid-init window produces.
    let writer = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    writer.init("probe").await.expect("init");
    writer
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("the second instance's write lands");
    drop(writer);
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "the landed write backfills no sidecar"
    );

    // The stamping instance: serving bound and == configured,
    // cached state LockedUnknown. Invoking the stamp step here
    // must re-attest, find the row, and stamp nothing.
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    assert!(
        matches!(store.cached_store_state(), CachedStoreState::LockedUnknown),
        "precondition: the stamping instance classifies LockedUnknown"
    );
    store
        .reattest_and_upgrade_empty_locked_unknown_store_state(4)
        .await;
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "the stamp step must not record a pristine sidecar over a landed row"
    );
    assert!(
        matches!(store.cached_store_state(), CachedStoreState::LockedUnknown),
        "the cached state stays LockedUnknown when the re-attestation finds rows"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn locked_unknown_stamp_step_attests_and_stamps_in_one_turn() {
    // Split-turn follow-up finding: condition 3's re-attestation
    // (above) closed the attestation→stamp window at init level,
    // but the stamp step itself still executed the stamp AFTER
    // its re-attestation's writer turn had been released,
    // consuming a bool parked across the turn boundary: a write
    // committing in between — its first-write flip no-ops on
    // LockedUnknown — was recorded over as `has_data: false`.
    // The fix moves the stamp into the turn:
    // `LockedUnknownStamp::attest_and_stamp` is the single unit
    // the turn's closure executes.
    //
    // Seam disclosure (the condition-3 precedent): a
    // deterministic interleave *inside* the turn is not
    // constructible — no hook runs between the attestation and
    // the stamp within the turn, which is precisely the property
    // the fix relies on — so this pins behavior at the seam the
    // fix creates, the attest-and-stamp unit itself, driven here
    // through `with_conn` (which holds the same write turn the
    // production closure runs under):
    //   * on a store with a landed row the unit stamps nothing;
    //   * on an empty store the unit ALONE stamps the pristine
    //     sidecar and moves the cached state — nothing runs
    //     after it. Re-splitting the stamp out of the unit (the
    //     pre-fix shape: attest in the turn, stamp after the
    //     `.await` from a parked flag) fails the empty-store leg,
    //     because the unit then leaves the store unstamped.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();

    // Row leg: the state the window produces — LockedUnknown,
    // serving == configured, a row landed (cross-instance, as in
    // the condition-3 test).
    let fx = store_state_fixture("p1-stamp-turn-row", "BGESmallENV15");
    let creator = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    creator.init("probe").await.expect("init");
    drop(creator);
    let writer = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    writer.init("probe").await.expect("init");
    writer
        .upsert(
            "probe",
            "m1",
            vec![0.1, 0.2, 0.3, 0.4],
            store_state_payload(),
        )
        .await
        .expect("the second instance's write lands");
    drop(writer);
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "the landed write backfills no sidecar"
    );
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    assert!(
        matches!(store.cached_store_state(), CachedStoreState::LockedUnknown),
        "precondition: the stamping instance classifies LockedUnknown"
    );
    let stamp = store.locked_unknown_stamp();
    let (create_node_table, create_rel_tables) = memory_table_ddl(4);
    store
        .with_conn(move |conn| {
            stamp.attest_and_stamp(conn, 4, &create_node_table, &create_rel_tables)
        })
        .await
        .expect("the attest-and-stamp unit runs and attests without error");
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "the unit must not record a pristine sidecar over a landed row"
    );
    assert!(
        matches!(store.cached_store_state(), CachedStoreState::LockedUnknown),
        "the cached state stays LockedUnknown when the unit's attestation finds rows"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);

    // Empty leg: the unit alone — invoked exactly once, with no
    // post-turn stamp after it — records the pristine identity.
    let fx = store_state_fixture("p1-stamp-turn-empty", "BGESmallENV15");
    let creator = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    creator.init("probe").await.expect("init");
    drop(creator);
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "the pre-sidecar fixture carries no sidecar"
    );
    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    assert!(
        matches!(store.cached_store_state(), CachedStoreState::LockedUnknown),
        "precondition: the stamping instance classifies LockedUnknown"
    );
    let stamp = store.locked_unknown_stamp();
    let (create_node_table, create_rel_tables) = memory_table_ddl(4);
    store
        .with_conn(move |conn| {
            stamp.attest_and_stamp(conn, 4, &create_node_table, &create_rel_tables)
        })
        .await
        .expect("the attest-and-stamp unit runs and attests without error");
    let sidecar = read_sidecar(&fx.db);
    assert_eq!(sidecar["has_data"], json!(false));
    assert_eq!(sidecar["descriptor"]["model"], json!("BGESmallENV15"));
    match store.cached_store_state() {
        CachedStoreState::Recorded(recorded) => {
            assert!(!recorded.has_data);
            assert_eq!(recorded.descriptor, serving_descriptor_for("BGESmallENV15"));
        }
        _ => panic!("the unit moves the cached state to Recorded(pristine)"),
    }
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn locked_unknown_concurrent_upsert_never_lands_under_a_pristine_stamp() {
    // The window at the production seam: the stamp step and an
    // upsert from the SAME instance race for the instance's
    // writer turn — the queued-upsert shape the split-turn
    // finding names. Whichever order the turns run in, the
    // outcome must never be a row sitting under a
    // `has_data: false` record:
    //   * upsert first: its flip no-ops on LockedUnknown, and
    //     the stamp step's in-turn attestation then finds the
    //     row and stamps nothing (no sidecar at all);
    //   * stamp first: the store is Recorded pristine when the
    //     upsert commits, and its first-write flip moves the
    //     record to `has_data: true` in the committing turn.
    // Both orders are sound, so the invariant below — never a
    // pristine record over a landed row — holds deterministically
    // with the stamp inside the turn.
    let _model_env = crate::model_choice::model_env_test_lock().await;
    let previous = without_model_env();
    let fx = store_state_fixture("p1-stamp-window", "BGESmallENV15");
    let creator = LadybugStore::for_testing(&fx.db, 4)
        .expect("open temp database")
        .with_embed_config_dir(&fx.config_dir);
    creator.init("probe").await.expect("init");
    drop(creator);
    assert!(
        !crate::model_choice::store_state_path(&fx.db).exists(),
        "the pre-sidecar fixture carries no sidecar"
    );

    let store = LadybugStore::for_testing(&fx.db, 4)
        .expect("reopen temp database")
        .with_embed_config_dir(&fx.config_dir)
        .with_serving_descriptor(Some(serving_descriptor_for("BGESmallENV15")));
    assert!(
        matches!(store.cached_store_state(), CachedStoreState::LockedUnknown),
        "precondition: the stamping instance classifies LockedUnknown"
    );
    let stamp_step = store.reattest_and_upgrade_empty_locked_unknown_store_state(4);
    let write = store.upsert(
        "probe",
        "m1",
        vec![0.1, 0.2, 0.3, 0.4],
        store_state_payload(),
    );
    let (_, written) = tokio::join!(stamp_step, write);
    written.expect("the racing upsert succeeds in either turn order");
    let (_, landed) = store
        .get("probe", "m1")
        .await
        .expect("read the raced row back")
        .expect("the raced row landed");
    assert_eq!(landed.content, store_state_payload().content);
    if crate::model_choice::store_state_path(&fx.db).exists() {
        let sidecar = read_sidecar(&fx.db);
        assert_eq!(
            sidecar["has_data"],
            json!(true),
            "a landed row must never sit under a pristine (has_data: false) record"
        );
        assert_eq!(sidecar["descriptor"]["model"], json!("BGESmallENV15"));
    }
    drop(store);
    let _ = std::fs::remove_dir_all(&fx.root);
    restore_model_env(previous);
}
