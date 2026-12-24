#[cfg(test)]
use super::fault_injection;
#[cfg(test)]
use super::pause_if_armed;
#[cfg(test)]
use super::publication_phase_barrier;
use super::{
    active_generation_of_source, active_generation_snapshot_of, add_managed_ontology_graph_on_conn,
    alias_migration_complete, all_active_generations, async_trait, bind_unpinned_own_target,
    bounded, bump_access_count, clear_publication_marker, create_missing_edges,
    current_store_bytes_at, cypher_float_array, drop_managed_ontology_graph_on_conn,
    edge_provenance_entry, edge_specs, emit_write_shape_warning,
    ensure_no_dependent_managed_imports_on_conn, escape_ladybug_string, estimate_bulk_delete_bytes,
    estimate_edge_pairs_bytes, estimate_edge_targets_bytes, estimate_field_row_bytes,
    estimate_maintenance_wal_bytes, estimate_upsert_write_bytes, exact_target_exists,
    exact_target_in_namespace_exists, finish_write_tx, guarded_checkpoint, has_exact_edge_targets,
    has_pending_rebuild_artifacts, inspect_memory_columns, is_archived, is_mesh_conflicting,
    is_retired, is_retired_at, is_trusted_vault_import, is_unpinned_own_target,
    is_valid_relation_name, legacy_alias_in_conn, legacy_alias_in_conn_for_upsert,
    legacy_primary_key_error, legacy_row_still_present, logical_path_in_namespace,
    managed_projection_transition, mark_publication, materialize_stub_file_node,
    memory_payload_from_row, memory_payload_in_conn, memory_table_ddl,
    metadata_claims_vault_provenance, migrate_legacy_store, migration_report_needs_retry,
    non_quarantine_predicate, ontology_projection_options, ontology_projection_role,
    parse_metadata_or_warn, publication_marker_exists, publication_marker_id,
    publication_version_of, reconcile_contains_parents_on, reconcile_declared_edges_on,
    reconcile_empty_locked_unknown_width, reconcile_pristine_embedding_width,
    reconcile_publication_journaled, recover_interrupted_publications, recover_interrupted_rebuild,
    reject_embedded_namespace, reject_quarantine_namespace, resolve_target_on_write,
    retire_legacy_alias, retire_replaced_stubs, rollback_or_report, row_source_key, search_inner,
    search_lexical_paged, staging_marker_state, strip_vault_provenance, table_exists_checked,
    validate_managed_payload, vector_from_value, write_shape_warnings, write_timeout,
    write_turn_budget, zero_vector_str, ActiveGenerations, Arc, CachedStoreState, CheckpointRun,
    DomainSearchOutcome, DomainSearchRequest, EdgeCitations, EdgeProvenanceSource, EdgeReplay,
    HashMap, HashSet, HybridDomainSearchRequest, KnownIds, LadybugStore,
    LegacyPrimaryKeyMigrationError, LexicalSearchRequest, MemoryPayload, MigrationReport,
    OntologyMetadata, ProvenancedEdge, PublicationJournal, RelocateOutcome, RowResult,
    SearchInnerRequest, SearchResult, StagingMarkerState, VectorStore, WriteShapeWarning,
    ALIAS_MIGRATION_STATE_TABLE, ONTOLOGY_MEMORY_TYPE, PUBLICATION_STATE_TABLE,
    QUARANTINE_NAMESPACE, READ_TURN_BUDGET, ROW_OVERHEAD_BYTES, STORE_IDENTITY_DDL,
    STRUCTURAL_MEMORY_TYPES, TRUSTED_VAULT_IMPORT_MARKER,
};
use anyhow::Result;
use lbug::Connection;
use serde_json::Value;

#[async_trait]
impl VectorStore for LadybugStore {
    async fn init(&self, namespace: &str) -> Result<()> {
        // A data-bearing store refuses a
        // bound serving descriptor different from its recorded one,
        // before any schema DDL or vector work.
        self.check_data_bearing_identity()?;
        // Composite Recommendation #11: verify the embedding-space identity on
        // every init (including the schema-ready fast path) so an incompatible
        // descriptor is rejected before any vector lands. The recorded
        // descriptor is the effective one (serving, else recorded,
        // else configured, else the legacy placeholder).
        self.verify_or_record_embedding_descriptor(
            namespace,
            &self.effective_embedding_descriptor(),
        )?;

        if self.schema_ready.load(std::sync::atomic::Ordering::Acquire) {
            // `#17`: a previous `init` in this process can have finished inside
            // a failed alias leg. The open stayed non-blocking, so this fast
            // path is the retry point: reconcile the durable alias table before
            // any qualified write reads the partial map it left behind.
            if self
                .migration_recovery_pending
                .load(std::sync::atomic::Ordering::Acquire)
                && self.open_provenance.is_verified()
            {
                let retried = self
                    .write_with_deadline_migration(
                        "retrying store migration recovery",
                        migrate_legacy_store,
                    )
                    .await?;
                self.migration_recovery_pending.store(
                    migration_report_needs_retry(&retried),
                    std::sync::atomic::Ordering::Release,
                );
                *self
                    .migration_report
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(retried);
                self.invalidate_legacy_aliases();
            }
            // A previous init in this process already succeeded; the
            // sidecar maintenance is cached and idempotent.
            self.maintain_store_state().await;
            // #91, #81: a LockedUnknown store whose first init ran
            // before `serving` was bound, or suffered a transient
            // sidecar write error, would stay unrecorded forever
            // within this instance (the latch never re-enters the
            // stamp step, and the first write seals the store under
            // an unrecorded identity). Retry the upgrade here:
            // only when serving is bound, matches the
            // configuration, and the open is verified. The stamp
            // step re-attests emptiness from the engine before
            // stamping, so a store with rows never gets a pristine
            // sidecar recorded over them.
            if matches!(self.cached_store_state(), CachedStoreState::LockedUnknown)
                && self.open_provenance.is_verified()
                && self
                    .serving_descriptor()
                    .map(|serving| self.serving_matches_configured(&serving))
                    .unwrap_or(false)
            {
                self.reattest_and_upgrade_empty_locked_unknown_store_state(self.dimensions)
                    .await;
            }
            // #77: the empty-upgrade retry attests nothing for a
            // store the engine attests data-bearing; record the
            // `has_data: true` identity when it holds (rows > 0,
            // physical width == dimensions, serving == configured,
            // verified open) so a legacy data-bearing LockedUnknown
            // store enters Recorded identity protection from this
            // open rather than never. The migration re-checks every
            // gate itself, so this is a cheap no-op otherwise.
            // #409: a data-bearing legacy store lacking the in-store
            // marker records its adopted identity. This runs before the
            // #77 migration so an absent-sidecar legacy store is adopted
            // from its real pre-synthesis state (NULL provenance), never
            // from a sidecar this open fabricated. Errors are logged and
            // retried on the next open; they never block this one.
            if let Err(e) = self.adopt_store_identity_marker().await {
                tracing::warn!(
                    "embedding-marker adoption failed; it will be retried on the next open: {e}"
                );
            }
            if let Err(e) = self.migrate_locked_unknown_data_bearing_store_state().await {
                tracing::warn!("data-bearing LockedUnknown migration failed during init: {e}");
            }
            // #457 re-review: a first init cancelled after the schema latch
            // may have skipped the audit. The call is idempotent and skips
            // itself once a completed result exists, so retry it here.
            self.audit_row_identity_at_init().await;
            return Ok(());
        }

        let dimensions = self.dimensions;
        // Width reconciliation is armed only for stores the identity
        // system manages as pristine: recorded pristine, or fresh and
        // not yet recorded. A data-bearing store's mismatched open is
        // already refused above, and a pre-sidecar (LockedUnknown)
        // store keeps today's behavior exactly — its width backstop
        // stays at the engine, at vector use.
        //
        // The arming is also gated on this process having opened the
        // database through the normal verified path: on a recovery
        // open (`open_provenance`) the engine's width/emptiness
        // view is unauthenticated — WAL-only rows can present as
        // absent, so the `count(m)` the reconciliation reads can be
        // stale — and reconciliation is disarmed rather than allowed
        // to drop/recreate a recorded-pristine store's tables from
        // that view; a later verified open reconciles as today
        // (overseer panel condition 1, findings AC-F1/SA-F2).
        let reconcile_width = self.open_provenance.is_verified()
            && match self.cached_store_state() {
                CachedStoreState::Recorded(recorded) => !recorded.has_data,
                CachedStoreState::FreshUnrecorded => true,
                CachedStoreState::LockedUnknown => false,
                // Unreachable in practice — the identity check at
                // init entry already refused — but an unparseable
                // sidecar never arms reconciliation.
                CachedStoreState::Unparseable(_) => false,
            };
        // Issue #74: a LockedUnknown classification is ambiguous — it
        // covers both a genuine pre-sidecar store and a fresh store
        // whose provenance was lost because its first touch was a
        // non-serving open (which creates the DB file, so every later
        // construction sees it as preexisting) or a first write was
        // refused (which leaves the same bare file behind). When this
        // process binds a serving descriptor that matches the
        // configuration, the schema closure below attests from the
        // engine whether the Memory table is empty; only an attested
        // empty store is upgraded to a recorded pristine identity
        // after the closure succeeds. A store with rows is never
        // upgraded, refused, or reconciled here: genuine legacy
        // behavior is unchanged.
        //
        // The candidate is also gated on this process having opened
        // the database through the normal verified path: on a
        // non-verified open (`open_provenance`) the engine's empty
        // attestation is unauthenticated — WAL-only rows can present
        // as absent — so the upgrade never runs, the store stays
        // LockedUnknown, and a later verified open can still upgrade
        // it (panel condition 1, finding P1-F1).
        let locked_unknown_upgrade_candidate =
            matches!(self.cached_store_state(), CachedStoreState::LockedUnknown)
                && self.open_provenance.is_verified()
                && match self.serving_descriptor() {
                    Some(serving) => self.serving_matches_configured(&serving),
                    None => false,
                };
        let locked_unknown_attested_empty =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let locked_unknown_attested_flag = locked_unknown_attested_empty.clone();
        // `#408`: the store-open migration runs once, inside the schema
        // turn, and only when this open found a pre-existing Memory table.
        // An unverified recovery open skips it completely: its view of the
        // rows is unauthenticated, so migrating from it could rewrite rows
        // the WAL has not replayed yet.
        let migration_report_slot = Arc::clone(&self.migration_report);
        let migration_open_verified = self.open_provenance.is_verified();
        // Use write_with_deadline so the write lock is held INSIDE the
        // spawn_blocking closure (see R5). Holding an async lock across
        // with_conn releases it on timeout while the C++ call is still running.
        // Schema DDL uses `CREATE ... IF NOT EXISTS`, so re-init on an existing
        // store grows nothing; only a fresh (zero-byte) store pays for the
        // catalog pages. The authoritative check still re-measures inside the
        // writer turn, so this only chooses the estimate, never the verdict.
        let incoming = if current_store_bytes_at(&self.local_path) == 0 {
            estimate_maintenance_wal_bytes(&[], 2)
        } else {
            0
        };
        let outcome =
            self.write_with_deadline_migration_recovery("initializing schema", incoming, move |conn| {

            // An interrupted rename swap must be resumed or rolled back before
            // a fresh `Memory` table can be created; otherwise this open would
            // silently serve an empty store and hide the legacy rows. An
            // unverified recovery open has no authenticated view of the rows,
            // so it must not repair (and thereby mutate) either ledger.
            if migration_open_verified {
                if let Err(error) = recover_interrupted_rebuild(conn) {
                    let error = legacy_primary_key_error(error);
                    if let Some(primary_key) =
                        error.downcast_ref::<LegacyPrimaryKeyMigrationError>()
                    {
                        *migration_report_slot
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                            Some(MigrationReport {
                                run: true,
                                skipped_reason: Some(format!(
                                    "primary_key: {}",
                                    primary_key.detail
                                )),
                                ..MigrationReport::default()
                            });
                    }
                    return Err(error);
                }
                recover_interrupted_publications(conn)?;
            } else {
                // An unverified open cannot authenticate the rows a resume or
                // rollback would act on, and creating a fresh `Memory` table
                // over a half-swapped store would hide the legacy data for
                // good. Both a pending ledger and an unreadable one refuse
                // (#2, #M3): a failed probe must never fail open into fresh
                // `Memory` DDL.
                match has_pending_rebuild_artifacts(conn) {
                    Ok(false) => {}
                    Ok(true) => {
                        *migration_report_slot
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                            Some(MigrationReport {
                                run: true,
                                skipped_reason: Some(
                                    "primary_key: interrupted rebuild requires a verified open before access"
                                        .to_string(),
                                ),
                                ..MigrationReport::default()
                            });
                        return Err(LegacyPrimaryKeyMigrationError {
                            detail: "interrupted primary-key rebuild requires a verified open before the store can be accessed".to_string(),
                        }
                        .into());
                    }
                    Err(error) => {
                        let error = legacy_primary_key_error(error);
                        if let Some(primary_key) =
                            error.downcast_ref::<LegacyPrimaryKeyMigrationError>()
                        {
                            *migration_report_slot
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                                Some(MigrationReport {
                                    run: true,
                                    skipped_reason: Some(format!(
                                        "primary_key: {}",
                                        primary_key.detail
                                    )),
                                    ..MigrationReport::default()
                                });
                        }
                        return Err(error);
                    }
                }
            }
            let (create_node_table, create_rel_tables) = memory_table_ddl(dimensions);
            let mut memory_table_preexisting = false;
            if let Err(e) = conn.query(&create_node_table) {
                if !e.to_string().contains("already exists") {
                    return Err(e.into());
                }
                memory_table_preexisting = true;
            }

            if memory_table_preexisting {
                let report = if migration_open_verified {
                    match migrate_legacy_store(conn) {
                        Ok(report) => report,
                        Err(error) => {
                            if let Some(primary_key) =
                                error.downcast_ref::<LegacyPrimaryKeyMigrationError>()
                            {
                                *migration_report_slot
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                                    Some(MigrationReport {
                                        run: true,
                                        skipped_reason: Some(format!(
                                            "primary_key: {}",
                                            primary_key.detail
                                        )),
                                        ..MigrationReport::default()
                                    });
                            }
                            return Err(error);
                        }
                    }
                } else {
                    MigrationReport {
                        run: false,
                        skipped_reason: Some("unverified_open".to_string()),
                        ..MigrationReport::default()
                    }
                };
                *migration_report_slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(report);
            } else {
                *migration_report_slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(MigrationReport {
                    run: false,
                    skipped_reason: Some("memory_table_created".to_string()),
                    ..MigrationReport::default()
                });
            }

            for ddl in create_rel_tables {
                if let Err(e) = conn.query(ddl) {
                    if !e.to_string().contains("already exists") {
                        return Err(e.into());
                    }
                }
            }

            // Reconcile the pristine store's physical vector width
            // with the serving width before the sidecar maintenance
            // after this closure can adopt the serving descriptor: a
            // descriptor is never adopted over an unreconciled schema.
            if reconcile_width {
                reconcile_pristine_embedding_width(
                    conn,
                    dimensions,
                    &create_node_table,
                    &create_rel_tables,
                )?;
            }

            // Issue #74: for a LockedUnknown upgrade candidate (see
            // the computation before this closure), attest from the
            // engine — under the writer's turn — whether the Memory
            // table is empty, reconciling its width first when it is.
            // A non-empty table attests false and is left exactly as
            // found: no refusal, no reconciliation, no record.
            if locked_unknown_upgrade_candidate {
                let attested_empty = reconcile_empty_locked_unknown_width(
                    conn,
                    dimensions,
                    &create_node_table,
                    &create_rel_tables,
                )?;
                locked_unknown_attested_flag
                    .store(attested_empty, std::sync::atomic::Ordering::Release);
            }

            // RDF projection (Phase 1): idempotent migration for DBs created before
            // edge provenance columns existed. LadybugDB supports ALTER ... ADD.
            const EDGE_PROVENANCE_TABLES: [&str; 5] = ["RELATES_TO", "CONTAINS", "GOVERNS", "EXTRACTED_FROM", "DEPENDS_ON"];
            const EDGE_PROVENANCE_COLUMNS: [(&str, &str); 8] = [
                ("source", "STRING"),
                ("valid_from", "INT64"),
                ("valid_to", "INT64"),
                ("generation", "INT64"),
                ("extractor", "STRING"),
                ("confidence", "DOUBLE"),
                ("evidence_id", "STRING"),
                ("origin", "STRING"),
            ];
            for table in EDGE_PROVENANCE_TABLES {
                for (col, ty) in EDGE_PROVENANCE_COLUMNS {
                    let sql = format!("ALTER TABLE {} ADD {} {}", table, col, ty);
                    if let Err(e) = conn.query(&sql) {
                        let msg = e.to_string();
                        if !msg.contains("already has property") && !msg.contains("already exists") {
                            eprintln!("[neurostrata:schema] edge provenance migration failed for {}.{}: {}", table, col, msg);
                        }
                    }
                }
            }
            for table in EDGE_PROVENANCE_TABLES {
                let backfill_sql = format!(
                    "MATCH (a:Memory)-[r:{}]->(b:Memory) WHERE r.valid_to IS NULL SET r.source = COALESCE(r.source, a.namespace), r.valid_from = COALESCE(r.valid_from, 0), r.valid_to = 0, r.generation = COALESCE(r.generation, 0), r.extractor = COALESCE(r.extractor, 'upsert'), r.confidence = COALESCE(r.confidence, 1.0), r.evidence_id = COALESCE(r.evidence_id, a.id), r.origin = COALESCE(r.origin, 'local')",
                    table
                );
                if let Err(e) = conn.query(&backfill_sql) {
                    tracing::debug!("edge provenance backfill note for {}: {}", table, e);
                }
            }

            // #409: the single-row persisted embedding-identity marker. The
            // table exists on every store this build initialises; the row is
            // written with the first vector (or adopted on a verified open of
            // a data-bearing legacy store). A creation failure is not fatal
            // here: the first vector's marker write refuses if the table
            // really cannot accept the row.
            if let Err(e) = conn.query(STORE_IDENTITY_DDL) {
                if !format!("{e}").to_lowercase().contains("already exists") {
                    tracing::warn!("schema DDL table creation failed for StoreIdentity: {e}");
                }
            }

            // PQTH: Intake receipts table (operational, not memory rows)
            let create_receipts_table = "CREATE NODE TABLE IntakeReceipt (id STRING, namespace STRING, source_kind STRING, source_revision STRING, source_digest STRING, detected_intents STRING, raw_text STRING, created_at STRING, PRIMARY KEY (id))";
            if let Err(e) = conn.query(create_receipts_table) {
                if format!("{e}").to_lowercase().contains("already exists") {
                    tracing::debug!("schema DDL query note: {e}");
                } else {
                    tracing::warn!("schema DDL table creation failed: {e}");
                }
            }

            // PQTH: Intake candidates table (operational, not memory rows)
            let create_candidates_table = "CREATE NODE TABLE IntakeCandidate (id STRING, namespace STRING, receipt_id STRING, title STRING, description STRING, review_state STRING, disposition STRING, task_id STRING, cas_version INT64, created_at STRING, updated_at STRING, candidate_kind STRING, kind STRING, category STRING, provenance STRING, payload STRING, confidence DOUBLE, source_span STRING, extractor_fingerprint STRING, PRIMARY KEY (id))";
            if let Err(e) = conn.query(create_candidates_table) {
                if format!("{e}").to_lowercase().contains("already exists") {
                    tracing::debug!("schema DDL query note: {e}");
                } else {
                    tracing::warn!("schema DDL table creation failed: {e}");
                }
            }
            for stmt in [
                "ALTER TABLE IntakeCandidate ADD candidate_kind STRING",
                "ALTER TABLE IntakeCandidate ADD kind STRING",
                "ALTER TABLE IntakeCandidate ADD category STRING",
                "ALTER TABLE IntakeCandidate ADD provenance STRING",
                "ALTER TABLE IntakeCandidate ADD payload STRING",
                "ALTER TABLE IntakeCandidate ADD confidence DOUBLE",
                "ALTER TABLE IntakeCandidate ADD source_span STRING",
                "ALTER TABLE IntakeCandidate ADD extractor_fingerprint STRING",
            ] {
                if let Err(e) = conn.query(stmt) {
                    tracing::debug!("schema DDL query note: {e}");
                }
            }
            if let Err(e) = conn.query(
                "MATCH (c:IntakeCandidate) WHERE c.candidate_kind IS NULL OR c.candidate_kind = '' SET c.candidate_kind = 'task', c.kind = 'task_obligation', c.category = '', c.provenance = '', c.payload = '{}', c.confidence = 0.0, c.source_span = '', c.extractor_fingerprint = ''",
            ) {
                tracing::debug!("IntakeCandidate backfill note: {e}");
            }

            // Source-scoped staged ingestion. Two row kinds live in this table:
            //   * the counter row, `id = namespace`, whose `counter` allocates
            //     the next generation number (shared across sources so the
            //     generation-scoped node ids never collide);
            //   * a pointer row per source, `id = namespace::source_key`, whose
            //     `active_generation` names that source's published generation
            //     (0 = none). The pointer flip is the atomic publish step, and
            //     keying it by source is what keeps worktree B from overwriting
            //     worktree A's active generation.
            let create_generation_table = "CREATE NODE TABLE IngestGeneration (id STRING, namespace STRING, source_key STRING, active_generation INT64, counter INT64, PRIMARY KEY (id))";
            if let Err(e) = conn.query(create_generation_table) {
                if format!("{e}").to_lowercase().contains("already exists") {
                    tracing::debug!("schema DDL query note: {e}");
                } else {
                    tracing::warn!("schema DDL table creation failed: {e}");
                }
            }
            // One row per in-flight staging generation. A scalar marker on the
            // pointer row cannot represent two overlapping ingests of one
            // source: the second `begin_generation` would overwrite the first
            // and leave it unprotected from pruning.
            let create_staging_table = "CREATE NODE TABLE StagingGeneration (id STRING, namespace STRING, source_key STRING, generation INT64, base_generation INT64, created_at INT64, PRIMARY KEY (id))";
            if let Err(e) = conn.query(create_staging_table) {
                if format!("{e}").to_lowercase().contains("already exists") {
                    tracing::debug!("schema DDL query note: {e}");
                } else {
                    tracing::warn!("schema DDL table creation failed: {e}");
                }
            }
            for stmt in [
                "ALTER TABLE IngestGeneration ADD source_key STRING",
                "ALTER TABLE IngestGeneration ADD active_generation INT64",
                "ALTER TABLE IngestGeneration ADD counter INT64",
                "ALTER TABLE IngestGeneration ADD previous_generation INT64",
                // Crash-recovery markers must be declared columns: LadybugDB
                // binds `g.<property>` against the table schema and refuses a
                // marker that was only ever introduced through a SET clause.
                "ALTER TABLE IngestGeneration ADD relink_pending BOOLEAN",
                "ALTER TABLE IngestGeneration ADD stage_lease_id STRING",
                // Every publication bumps this stamp. A rollback binds to the
                // stamp its own publish returned, so restoring a generation
                // number cannot satisfy a delayed rollback from an earlier
                // publication (ABA on the generation counter).
                "ALTER TABLE IngestGeneration ADD publication_version INT64",
            ] {
                if let Err(e) = conn.query(stmt) {
                    tracing::debug!("schema DDL query note: {e}");
                }
            }
            // Backfill the publication stamp for pointer rows that predate the
            // column (NULL) or carry a corrupt one (0/negative): the snapshot
            // reader fails closed on any nonpositive stamp, so both become the
            // first version instead of leaving the store permanently unreadable.
            // A failed backfill is not a note: the store stays unreadable to
            // every bracket, so say it loudly.
            if let Err(e) = conn.query(
                "MATCH (g:IngestGeneration) WHERE g.publication_version IS NULL OR g.publication_version <= 0 SET g.publication_version = 1",
            ) {
                tracing::warn!(
                    "publication_version backfill failed; generation-bracketed reads will fail closed until it succeeds: {e}"
                );
            }

            let create_metric_table = "CREATE NODE TABLE MemoryMetric (id STRING, namespace STRING, kind STRING, name STRING, ts INT64, value DOUBLE, labels STRING, PRIMARY KEY (id))";
            if let Err(e) = conn.query(create_metric_table) {
                if format!("{e}").to_lowercase().contains("already exists") {
                    tracing::debug!("schema DDL query note: {e}");
                } else {
                    tracing::warn!("schema DDL table creation failed: {e}");
                }
            }

            Ok(())
        })
        .await;

        if outcome.is_ok() {
            self.schema_ready
                .store(true, std::sync::atomic::Ordering::Release);
            // `#17`: a migration leg that failed partway (an incomplete alias
            // table, or a namespace-recovery pass that could not finish) must be
            // retried before any qualified write trusts the store. The open
            // itself stays non-blocking; this only records that a retry is owed
            // and drops the alias cache the failed pass would otherwise leave.
            if let Some(report) = self.last_migration_report() {
                let needs_retry = migration_report_needs_retry(&report);
                let changed = report.pk_rebuilt
                    || report.null_namespace_recovered > 0
                    || report.quarantined > 0
                    || report.aliases_recorded > 0;
                self.migration_recovery_pending
                    .store(needs_retry, std::sync::atomic::Ordering::Release);
                if needs_retry || changed {
                    self.invalidate_legacy_aliases();
                }
            }
            // Issue #74: an engine-attested empty LockedUnknown store
            // first records its pristine identity under the serving
            // descriptor (see
            // `reattest_and_upgrade_empty_locked_unknown_store_state`);
            // the general maintenance below then proceeds as for any
            // recorded-pristine store.
            //
            // The stamp is gated on a FRESH attestation taken at
            // stamp time, not only the in-closure one above: a write
            // can land between the closure's attestation and this
            // stamp — from a primed non-canonical writer in this
            // instance, or, with no priming at all, from a second
            // LadybugStore instance on the same database, whose
            // per-Self `write_lock` shares no turn with this one —
            // and the stamp alone re-checks only cached state and
            // serving == configured, so it would record a pristine
            // identity over live data (overseer panel condition 3,
            // findings SA-F1 + N1). That fresh attestation and the
            // stamp it gates execute as one unit inside a single
            // writer's turn, so the window cannot reopen between the
            // stamp step's own check and its record — for writers
            // sharing this instance's turn. A writer in a second,
            // co-open instance shares no turn with this one, so the
            // guarantee does not extend to it; whether such co-open
            // is even possible is unproven, and the cross-instance
            // residual is tracked in #92.
            if locked_unknown_attested_empty.load(std::sync::atomic::Ordering::Acquire) {
                self.reattest_and_upgrade_empty_locked_unknown_store_state(dimensions)
                    .await;
            }
            // Issue #77: a LockedUnknown store that is not attested
            // empty here is data-bearing or unreadable; for the
            // former, attest rows > 0 AND physical width ==
            // dimensions and record the `has_data: true` identity,
            // so the store enters Recorded protection from this open.
            // The migration re-checks every gate itself (verified
            // open, LockedUnknown cached state, serving bound and
            // matching the configuration, width, and row count), so
            // this is a no-op after a successful empty upgrade and
            // on every ineligible open.
            // #409: a data-bearing legacy store lacking the in-store marker
            // records its adopted identity (from the sidecar when parseable,
            // with NULL provenance otherwise). This runs BEFORE the #77
            // migration below, which synthesizes a sidecar: an absent-sidecar
            // legacy store must be adopted from its real pre-synthesis state
            // (LockedUnknown, so NULL provenance) rather than from a sidecar
            // this open fabricated. Best effort: logged and retried on the
            // next open, never fatal.
            if let Err(e) = self.adopt_store_identity_marker().await {
                tracing::warn!(
                    "embedding-marker adoption failed; it will be retried on the next open: {e}"
                );
            }
            if let Err(e) = self.migrate_locked_unknown_data_bearing_store_state().await {
                tracing::warn!("data-bearing LockedUnknown migration failed during init: {e}");
            }
            // First successful init: record the store's pristine state
            // (or adopt a new configured descriptor while pristine).
            self.maintain_store_state().await;
            // #409: bounded, report-only row-identity audit on the first
            // init. It never blocks or undoes the open.
            self.audit_row_identity_at_init().await;
        }

        // Creating the tables is itself a write worth flushing.
        self.dirty.mark();
        outcome
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_intake_store(&self) -> Option<&dyn crate::traits::IntakeStore> {
        Some(self)
    }

    fn task_store(&self) -> Option<&dyn crate::traits::TaskStore> {
        Some(self)
    }

    async fn commit_action_batch(
        &self,
        namespace: &str,
        batch: crate::rdf::action::ActionWriteSet,
    ) -> std::result::Result<(), crate::rdf::action::ActionError> {
        LadybugStore::commit_action_batch(self, namespace, batch).await
    }

    fn opened_via_recovery(&self) -> bool {
        self.opened_via_recovery()
    }

    async fn upsert(
        &self,
        namespace: &str,
        id: &str,
        vector: Vec<f32>,
        payload: MemoryPayload,
    ) -> Result<crate::traits::UpsertReport> {
        // Store-boundary vault provenance is enforced inside the write
        // transaction (F0553): caller-supplied stamps are stripped there
        // unless the trusted vault importer wrote them or the existing row is
        // already vault-owned, so the check and mutation share one write turn.
        //
        // A zero vector carries metadata only: it is not embedder output and
        // must not record a producer identity (#409 re-review). An empty vector
        // means the same thing as an all-zero one -- no embedder produced it --
        // so it is normalized to the store's zero vector here rather than
        // reaching the engine as a width-mismatched embedding. `append_record`
        // normalizes it identically, so both write paths agree on the input
        // (#632).
        let vector = if vector.is_empty() {
            vec![0.0; self.dimensions]
        } else {
            vector
        };
        let skip_identity = vector.iter().all(|component| *component == 0.0);
        // AC3: canonicalize resolvable targets at write time via KnownIds::resolve.
        // Fetch known symbol ids for this namespace and rewrite unqualified edge
        // targets in payload.metadata to their qualified (resolved) form when
        // unambiguous. Qualified targets are left untouched.
        // DR-1/DR-2 before any store access: a malformed address is refused
        // here even when a caller bypassed the server or task surface.
        // A qualified id names its owner. A foreign prefix is never a legacy
        // shape and must not be laundered by an existing row: without this,
        // upsert could mutate another namespace's row through this one.
        crate::domain::validate_id_for_namespace(id, namespace)?;
        // Re-spell an owned prefix with the exact stored namespace before the
        // id is used for the lexical doc, mentions, edges or the report. A
        // differently-cased prefix is the same owner; the stored spelling is
        // the one the row (and every future lookup) must carry.
        let canonical_id = crate::domain::canonicalize_id_for_namespace(id, namespace)?;
        let strict: Result<(), crate::domain::ValidationError> = (|| {
            crate::domain::validate_namespace(namespace)?;
            crate::domain::validate_id(&canonical_id)?;
            Ok(())
        })();
        let legacy_refusal: Option<crate::domain::ValidationError> = match strict {
            Ok(()) => None,
            Err(reason) => {
                // Legacy rows written before DR-1/DR-2 remain updatable
                // (feedback, edits) only when the address has a legacy-valid
                // shape. Whether the row actually exists is re-checked inside
                // the write turn, not from a preflight read that can go stale.
                if crate::domain::validate_namespace_legacy(namespace).is_err()
                    || crate::domain::validate_id_for_read(&canonical_id).is_err()
                {
                    return Err(reason.into());
                }
                Some(reason)
            }
        };
        let legacy_address = legacy_refusal.is_some();
        let namespace = namespace.to_string();
        // R14: reject empty/whitespace namespaces before hitting the store.
        if namespace.trim().is_empty() {
            anyhow::bail!("namespace must be non-empty");
        }
        // `#408`: the quarantine namespace is reserved for rows the store
        // moved out of tenant scope. Ordinary writes must never be able to
        // place a row there (#7).
        reject_quarantine_namespace(&namespace, "an upsert")?;
        reject_embedded_namespace(&namespace, "an upsert")?;
        // First-write race guard: on a pristine store, refuse the first
        // write if the configured model changed since this process
        // recorded the store's descriptor (a setup pick landed while the
        // store is open). Checked before any engine write, so a refused
        // upsert lands nothing.
        self.guard_first_write()?;
        let raw_id = id.to_string();
        let id_was_canonicalized = raw_id != canonical_id;
        // `#408`: a qualified id from a re-ingest must land on the row an older
        // binary wrote as a bare id, not create a second row. Resolved before
        // the lexical doc, mentions, edges and the report so the whole write
        // path sees the legacy row's stored identity; the write turn re-resolves
        // because a publication can repoint the alias after this read.
        //
        // Resolved before the `preserves_real_vector` probe below: that probe
        // reads through `get_row`, which swallows a failed alias load as a read
        // miss, so a transient alias-load failure must fail closed here first
        // instead of being consumed by the probe.
        let requested_id = canonical_id.clone();
        let id = match self.resolve_legacy_alias(&namespace, &requested_id).await? {
            Some(stored_id) if stored_id != requested_id => {
                tracing::debug!(
                    "store-open migration resolved memory id '{}' to legacy row '{}'",
                    requested_id,
                    stored_id
                );
                stored_id
            }
            _ => requested_id.clone(),
        };
        // A metadata-only upsert preserves whatever embedding the target row
        // already holds, so when that row is vector-bearing this write still
        // touches an embedding space: the identity gates must run for it. The
        // decision is re-made inside the write turn below (the row can change
        // between this preflight and the write); this handle is what the turn
        // consults.
        let identity_gate = self.identity_gate();
        // The first-data flip handle: built here, after the alias probe, so the
        // store-state snapshot it carries is the one those reads established
        // (not an entry-time snapshot taken before them). One clone moves into
        // the write closure below, so the task that commits the first real
        // vector write records the transition itself. Metadata-only zero
        // vectors are not embedder output: they must not flip the sidecar to
        // data-bearing before real vectors land (#523).
        let first_write_flip = self.first_write_flip(skip_identity);
        // #409: the marker write shares that writer turn: it lands before
        // the first vector MERGE, and a failure refuses the upsert with zero
        // vectors written.
        let first_write_marker = self.first_write_marker(skip_identity);

        // Every successful upsert is one sample of the MemoryCount series for
        // the namespace; anomalies surface through the rolling detector. The
        // sample is taken only after the write lands, so a refused legacy
        // address is never counted as data.
        // Deterministic race window (`#6`): a `begin_generation` that lands
        // after the alias lookup above but before the write turn is what the
        // `requested_id` reset inside the turn exists to survive. Tests arm
        // this hook to pause exactly there; production builds compile it out.
        #[cfg(test)]
        pause_if_armed(&namespace);
        // Parse shape warnings from the ORIGINAL payload before the write.
        let mut payload = payload;
        // AC3: canonicalize resolvable (unqualified) edge targets at write time,
        // and look up the node an own-namespace `ns::path` target means now.
        let mut cached_symbol_ids: Option<std::sync::Arc<Vec<String>>> = None;
        let has_unqualified_edge_target = [
            "related_to",
            "contained_by",
            "governs",
            "extracted_from",
            "depends_on",
        ]
        .iter()
        .any(|key| {
            payload
                .metadata
                .get(*key)
                .and_then(|v| v.as_array())
                .is_some_and(|arr| {
                    arr.iter().any(|item| {
                        item.as_str().is_some_and(|s| {
                            !s.contains(crate::parser::ingest::NAMESPACE_SEPARATOR)
                                || is_unpinned_own_target(&namespace, s)
                        })
                    })
                })
        });
        // Declared targets can be guaranteed exact by the caller (vault notes
        // name other notes by id, not by a path that might resolve to a symbol
        // from a different source). Path rewriting in that case would silently
        // relink the declaration to a different node (PR #363).
        let exact_edge_targets = has_exact_edge_targets(&payload.metadata);
        // Which node each stored `ns::path` target resolved to in this write.
        // Materialisation binds that node: the stored spelling alone would
        // reach a pre-generation row with the same id first, and only the
        // newest generation when another worktree's tree held the file.
        let mut rewritten_targets: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        if has_unqualified_edge_target && !exact_edge_targets {
            let ids = self.mention_symbol_ids(&namespace).await?;
            let known = KnownIds::new(ids.iter().map(|s| s.as_str()));
            for key in [
                "related_to",
                "contained_by",
                "governs",
                "extracted_from",
                "depends_on",
            ] {
                if let Some(arr) = payload
                    .metadata
                    .get(key)
                    .and_then(|v| v.as_array())
                    .cloned()
                {
                    let mut new_arr = Vec::with_capacity(arr.len());
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            if !s.contains(crate::parser::ingest::NAMESPACE_SEPARATOR) {
                                if let Some(resolved) = known.resolve(s) {
                                    // Never pin a rule to one ingest generation:
                                    // `ns::G::path` is stored as `ns::path`, which
                                    // every later generation and worktree resolves.
                                    let stored =
                                        match crate::parser::ingest::unpinned_target(&resolved) {
                                            Some(stored) => {
                                                rewritten_targets.insert(stored.clone(), resolved);
                                                stored
                                            }
                                            None => resolved,
                                        };
                                    new_arr.push(serde_json::Value::String(stored));
                                    continue;
                                }
                            } else if is_unpinned_own_target(&namespace, s) {
                                // Already stored as `ns::path` (a re-save): the
                                // same lookup finds the node it means now.
                                if let Some(resolved) = known.resolve(s) {
                                    if resolved != s {
                                        rewritten_targets.insert(s.to_string(), resolved);
                                    }
                                }
                            }
                        }
                        new_arr.push(item);
                    }
                    if let Some(obj) = payload.metadata.as_object_mut() {
                        obj.insert(key.to_string(), serde_json::Value::Array(new_arr));
                    }
                }
            }
            cached_symbol_ids = Some(ids);
        }
        // Capture raw topology before canonicalization (F17 preserve raw).
        let raw_topology_original: Option<serde_json::Value> = payload
            .metadata
            .get("topology")
            .and_then(|t| t.as_object())
            .map(|obj| {
                let mut m = serde_json::Map::new();
                for key in ["component", "target_system"] {
                    if let Some(v) = obj.get(key) {
                        m.insert(key.to_string(), v.clone());
                    }
                }
                serde_json::Value::Object(m)
            });
        let had_topology_original = payload.metadata.get("topology_original").is_some();
        // Refresh ontology before canonicalization (per-namespace).
        self.refresh_ontology(&namespace).await;
        let ontology = self.get_ontology(&namespace);
        if let Some(topology) = payload.metadata.get_mut("topology") {
            crate::rdf::canonicalize_topology(topology, &ontology);
        }
        // Stamp topology_original if changed and not already present.
        if !had_topology_original {
            if let (Some(raw), Some(topo)) =
                (&raw_topology_original, payload.metadata.get("topology"))
            {
                // Determine if any field changed.
                let mut changed = false;
                if let (Some(raw_obj), Some(topo_obj)) = (raw.as_object(), topo.as_object()) {
                    for key in ["component", "target_system"] {
                        if let (Some(Value::String(r)), Some(Value::String(c))) =
                            (raw_obj.get(key), topo_obj.get(key))
                        {
                            if r != c {
                                changed = true;
                            }
                        }
                    }
                }
                if changed {
                    if let Some(obj) = payload.metadata.as_object_mut() {
                        obj.insert("topology_original".to_string(), raw.clone());
                    }
                }
            }
        }
        if payload.metadata.is_object() {
            let now_ts = chrono::Utc::now().timestamp();
            crate::domain::materialize_facets_bitemporal(
                &payload.memory_type,
                &mut payload.metadata,
                now_ts,
            );
        }

        // Write-side concept_iri stamping (F20): if metadata.concept_iri absent
        // and metadata.domain resolves to v2 registry entry with concept_iri,
        // stamp metadata.concept_iri (string or string[] for multi-domain).
        if payload.metadata.get("concept_iri").is_none() {
            if let Some(domain_val) = payload.metadata.get("domain").cloned() {
                let domains: Vec<String> = match &domain_val {
                    serde_json::Value::String(s) => vec![s.clone()],
                    serde_json::Value::Array(arr) => arr
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect(),
                    _ => vec![],
                };
                // normalize slugs
                let mut slugs: Vec<String> = domains
                    .iter()
                    .filter_map(|d| crate::domain::normalize_domain_slug(d))
                    .collect();
                slugs.sort();
                slugs.dedup();
                if !slugs.is_empty() {
                    // read the stored registry row, wherever it lives (optional)
                    let reg_payload_opt = match self.stored_registry_row(&namespace).await {
                        Ok(p) => p,
                        Err(e) => {
                            tracing::warn!("registry lookup failed for '{namespace}': {e}");
                            None
                        }
                    };
                    let mut iris: Vec<String> = Vec::new();
                    if let Some((_, reg_payload)) = &reg_payload_opt {
                        let entries =
                            crate::registry::registry_domain_entries(&reg_payload.metadata);
                        for slug in &slugs {
                            for e in &entries {
                                if e.get("slug").and_then(|s| s.as_str()) == Some(slug.as_str()) {
                                    if let Some(iri) = e.get("concept_iri").and_then(|v| v.as_str())
                                    {
                                        if !iri.trim().is_empty()
                                            && !iris.contains(&iri.to_string())
                                        {
                                            iris.push(iri.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // Ontology grounding (F21): if registry did not provide iris, consult vocabulary.
                    let mut strict_missing = false;
                    if iris.is_empty() {
                        let reg_meta = reg_payload_opt
                            .as_ref()
                            .map(|(_, p)| p.metadata.clone())
                            .unwrap_or(serde_json::Value::Null);
                        if let Some(cfg) = crate::ontology_grounding::resolve_config(&reg_meta) {
                            match crate::ontology_grounding::load_vocabulary(&cfg.path) {
                                Ok(vocab) => {
                                    let v_iris =
                                        crate::ontology_grounding::concept_iris_from_vocabulary(
                                            &vocab, &slugs,
                                        );
                                    if v_iris.is_empty() {
                                        if cfg.mode == "strict" {
                                            strict_missing = true;
                                        }
                                    } else {
                                        iris = v_iris;
                                    }
                                }
                                Err(_) => {
                                    // warnings handled by ontology_warnings surface
                                }
                            }
                        }
                    }

                    if !iris.is_empty() {
                        let val = if iris.len() == 1 {
                            serde_json::json!(iris[0])
                        } else {
                            let mut s = iris.clone();
                            s.sort();
                            s.dedup();
                            serde_json::json!(s)
                        };
                        if let Some(obj) = payload.metadata.as_object_mut() {
                            obj.insert("concept_iri".to_string(), val);
                        }
                    }

                    if strict_missing {
                        if let Some(obj) = payload.metadata.as_object_mut() {
                            obj.insert(
                                "validation_warning".to_string(),
                                serde_json::json!(format!(
                                    "ontology: no concept_iri for domain(s) {}",
                                    slugs.join(", ")
                                )),
                            );
                        }
                    }
                }
            }
        }
        // Mention detection (OxiRS §1.8): only for agent/user-written rows.
        let mut mentions_for_write: Vec<String> = Vec::new();
        if payload.user_id != "auto-ingestor" {
            let ids = match cached_symbol_ids {
                Some(ids) => ids,
                None => self.mention_symbol_ids(&namespace).await?,
            };
            let known = KnownIds::new(ids.iter().map(|s| s.as_str()));
            let mut mentions =
                crate::mention::detect_mentions(&payload.content, &payload.location, &known);
            // Exclude both spellings: a noncanonical row updated in place keeps
            // its raw id, and a self-mention under either address must not
            // create an edge to itself.
            mentions.retain(|m| m != &id && m != &raw_id && m != &canonical_id);
            // Skip symbols already declared via related_to (declared intent wins).
            if let Some(arr) = payload
                .metadata
                .get("related_to")
                .and_then(|v| v.as_array())
            {
                let declared: std::collections::HashSet<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                mentions.retain(|m| !declared.contains(m));
            }
            if !mentions.is_empty() {
                if let Some(obj) = payload.metadata.as_object_mut() {
                    obj.insert("mentions".to_string(), serde_json::json!(mentions));
                }
            } else {
                if let Some(obj) = payload.metadata.as_object_mut() {
                    obj.remove("mentions");
                }
            }
            mentions_for_write = mentions;
        }

        let mut shape_warnings = write_shape_warnings(&payload);
        // SHACL validation of the payload against the namespace's compiled
        // shapes, purely advisory: violations surface as warnings, never a
        // failed write.
        let shacl_adapter = crate::rdf::reasoning::ReasoningAdapter::new();
        if let Some(ont_idx) = self.ontology.load().get(namespace.as_str()) {
            // SHACL violations land in the warning list instead of being
            // discarded: every finding surfaces to the writer, never blocks.
            for v in shacl_adapter.validate_payload(ont_idx, &payload) {
                shape_warnings.push(WriteShapeWarning {
                    field: v.field,
                    why: v.why,
                    skipped: "SHACL (advisory)".to_string(),
                });
            }
        }
        for v in crate::rdf::validate_memory(&payload) {
            shape_warnings.push(WriteShapeWarning {
                field: v.field,
                why: v.why,
                skipped: "SHACL Core (warn-first)".to_string(),
            });
        }
        // The stub materializer needs the embedding width for its zero vector;
        // captured here so the closure stays `FnOnce + Send + 'static`.
        let dimensions = self.dimensions;
        // #414/#453: estimate AFTER canonicalization/enrichment so the facets,
        // mentions, declared edges and stub nodes actually written are all
        // counted. The authoritative cap check runs inside the writer turn.
        let incoming_bytes = estimate_upsert_write_bytes(
            vector.len(),
            &id,
            &namespace,
            &payload,
            dimensions,
            &mentions_for_write,
        );
        // No pre-flight here: capacity can be freed between a measurement and
        // the writer turn. The authoritative check inside the turn decides.
        let zero_vec = zero_vector_str(dimensions);
        // Keep a payload copy: the lexical id must be the one the write turn
        // actually chose, which can differ from the id resolved before it.
        let lexical_payload = payload.clone();
        let refresh_ont_after_upsert = payload.memory_type == "action_type"
            || crate::registry::is_registry_row(&payload.metadata);
        let registry_id = crate::registry::registry_row_id(&namespace);
        let ns_for_post_refresh = namespace.clone();
        // `#11`: a request whose stripped logical path still begins with
        // `"{namespace}::"` may resolve through the prefixed-bare fallback,
        // which records an alias inside the write turn. Invalidate the cached
        // alias map afterwards so reads see the new bridge immediately.
        let prefixed_request_alias = {
            let logical = logical_path_in_namespace(&requested_id, &namespace);
            logical.starts_with(&format!(
                "{namespace}{}",
                crate::parser::ingest::NAMESPACE_SEPARATOR
            ))
        };
        // Set only when the writer turn retired a stale alias; the in-memory
        // alias cache must be dropped before its next lookup.
        let retired_alias = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let retired_alias_in_turn = retired_alias.clone();
        // Snapshot provenance before the write turn so the unverified-open
        // guard below never observes a later state change.
        let open_verified = self.open_provenance.is_verified();
        // Managed ontology/registry payloads are parsed and bounded before the
        // write turn: a malformed document is refused before anything is
        // locked or mutated (spec §8.2).
        validate_managed_payload(&namespace, &id, &payload)?;
        // Catalog handle for the managed-projection sync inside the row tx.
        let catalog_context = self.ontobug_catalog_on_conn();
        let payload_for_write = payload;
        let outcome = self.write_with_deadline_within_cap("writing a memory", Some(incoming_bytes), move |conn| {
            let mut payload = payload_for_write.clone();
            // F0547/F0548/F0553: vault provenance decision inside the write
            // transaction so a concurrent write cannot race the check. Trust
            // only internal import marker (not spoofable agent_name, not
            // mutable existing-row vault_source metadata).
            if is_trusted_vault_import(&payload.metadata) {
                if let Some(obj) = payload.metadata.as_object_mut() {
                    obj.remove(TRUSTED_VAULT_IMPORT_MARKER);
                }
            } else if metadata_claims_vault_provenance(&payload.metadata) {
                strip_vault_provenance(&mut payload.metadata);
            } else if let Some(obj) = payload.metadata.as_object_mut() {
                obj.remove(TRUSTED_VAULT_IMPORT_MARKER);
            }
            // `#8`/`#15`: an unverified recovery open must fail closed before
            // touching `Memory` when a qualified write would depend on migration
            // state it cannot verify — an interrupted alias ledger, or a legacy
            // store whose aliases or namespaces have not been migrated yet.
            // Snapshotting `open_verified` before the turn keeps this decision
            // stable while the closure runs.
            if !open_verified && table_exists_checked(conn, "Memory")? {
                let ledger_incomplete = table_exists_checked(conn, ALIAS_MIGRATION_STATE_TABLE)?
                    && !alias_migration_complete(conn)?;
                let alias_table_exists = table_exists_checked(conn, "LegacyIdAlias")?;
                let columns = inspect_memory_columns(conn)?;
                let has_null_namespace = !columns.iter().any(|column| column.name == "namespace")
                    || conn
                        .query("MATCH (m:Memory) WHERE m.namespace IS NULL RETURN m.id LIMIT 1")?
                        .next()
                        .is_some();
                let is_qualified_req =
                    crate::parser::ingest::is_qualified(&namespace, &requested_id)
                        || crate::parser::generation::split_scoped_id(&requested_id).is_some();
                if ledger_incomplete
                    || (is_qualified_req && (has_null_namespace || !alias_table_exists))
                {
                    anyhow::bail!(
                        "unverified recovery open cannot perform qualified writes while legacy store migration is pending or incomplete"
                    );
                }
            }
            // Composite Rec #14: memory ids are globally unique (PRIMARY KEY), so
            // an upsert of an existing id into a DIFFERENT namespace would silently
            // relocate the row. The owner check runs inside the write turn, once,
            // so the preflight read cannot go stale before the write lands.
            let owner_of = |conn: &Connection, candidate: &str| -> Result<Option<String>> {
                let query = format!(
                    "MATCH (m:Memory {{id: '{}'}}) RETURN m.namespace LIMIT 1",
                    escape_ladybug_string(candidate)
                );
                let mut result = conn.query(&query)?;
                Ok(result.next().map(|row| row.row_result()).transpose()?.map(|row| format!("{}", row[0])))
            };
            // Test-only: model a `begin_generation` that lands after the
            // pre-turn alias resolution but before this writer turn, so the
            // inner staging check has to re-decide freshness itself.
            #[cfg(test)]
            if fault_injected!(StagingMarkerAfterAliasMatch) {
                if let Some((scoped_namespace, generation, _)) =
                    crate::parser::generation::split_scoped_id(&requested_id)
                {
                    if scoped_namespace == namespace {
                        conn.query(&format!(
                            "MERGE (s:StagingGeneration {{id: '{}::race'}}) SET s.namespace = '{}', s.source_key = 'race', s.generation = {generation}, s.base_generation = 0, s.created_at = {}",
                            escape_ladybug_string(&crate::parser::ingest::generation_key(
                                &namespace, "race"
                            )),
                            escape_ladybug_string(&namespace),
                            chrono::Utc::now().timestamp()
                        ))?;
                    }
                }
            }
            // Ownership and the in-place decision read the caller's canonical
            // identity and its raw spelling — never the alias resolved before
            // this turn, which a publication may have repointed since.
            let raw_owner = if id_was_canonicalized {
                owner_of(conn, &raw_id)?
            } else {
                None
            };
            let canonical_owner = owner_of(conn, &canonical_id)?;
            for (candidate, owner) in [(&raw_id, &raw_owner), (&canonical_id, &canonical_owner)] {
                if let Some(existing_ns) = owner {
                    if existing_ns != &namespace {
                        anyhow::bail!(
                            "cross-namespace id collision: memory '{}' belongs to namespace '{}', cannot upsert into '{}'",
                            candidate,
                            existing_ns,
                            namespace
                        );
                    }
                }
            }
            // A differently-spelled row that already lives in this namespace is
            // updated in place: forking a second row under the new spelling
            // would split one memory in two. Only the raw spelling can own that
            // in-place update; an existing canonical row means the canonical
            // write is the authoritative one.
            let update_in_place =
                id_was_canonicalized && raw_owner.is_some() && canonical_owner.is_none();
            // Finalize the id this turn writes, in one place and one explicit
            // precedence order: an in-place legacy spelling wins; otherwise a
            // live staging marker pins the generation-scoped id; otherwise the
            // alias as recorded now decides between the legacy row and a new
            // write. An expired marker is not an in-flight generation: writing
            // through its alias would mutate the live row.
            let mut used_alias = false;
            let mut write_id = if update_in_place {
                raw_id.clone()
            } else {
                canonical_id.clone()
            };
            if !update_in_place {
                if let Some((scoped_namespace, generation, _)) =
                    crate::parser::generation::split_scoped_id(&requested_id)
                {
                    if scoped_namespace == namespace {
                        match staging_marker_state(conn, &namespace, generation)? {
                            StagingMarkerState::Expired => anyhow::bail!(
                                "generation {} of namespace '{}' has an expired staging marker; refusing to write",
                                generation,
                                namespace
                            ),
                            // A marker can appear after the async lookup above.
                            // The staged row must keep the requested scoped id
                            // or `abort_generation` cannot discard the write.
                            StagingMarkerState::Fresh => {
                                write_id = requested_id.clone();
                            }
                            // No marker: an older binary may have written a
                            // generation-scoped id directly. Re-read the alias
                            // inside this turn; the lookup refuses closed
                            // generations, so an aborted or superseded id
                            // keeps its own identity instead of mutating the
                            // live bare row.
                            StagingMarkerState::Absent => {
                                if let Some(stored) = legacy_alias_in_conn_for_upsert(
                                    conn,
                                    &namespace,
                                    &requested_id,
                                )? {
                                    write_id = stored;
                                    used_alias = true;
                                }
                            }
                        }
                    } else if let Some(stored) =
                        legacy_alias_in_conn_for_upsert(conn, &namespace, &requested_id)?
                    {
                        write_id = stored;
                        used_alias = true;
                    }
                } else if let Some(stored) =
                    legacy_alias_in_conn_for_upsert(conn, &namespace, &requested_id)?
                {
                    write_id = stored;
                    used_alias = true;
                }
            }
            // One authoritative ownership read for the id that will actually be
            // written. An alias that names a row in another namespace must not
            // redirect this write, and a stale alias whose target is gone must
            // not resurrect it.
            let mut write_owner = owner_of(conn, &write_id)?;
            if used_alias && write_owner.is_none() {
                // The legacy row the alias named was deleted after the mapping
                // was recorded. Ignore and retire the stale alias so a
                // qualified re-ingest creates the canonical row instead of
                // recreating a deleted bare identity.
                retire_legacy_alias(conn, &namespace, &requested_id)?;
                retired_alias_in_turn.store(true, std::sync::atomic::Ordering::Release);
                write_id = canonical_id.clone();
                write_owner = owner_of(conn, &write_id)?;
            }
            if let Some(existing_ns) = &write_owner {
                if existing_ns != &namespace {
                    anyhow::bail!(
                        "cross-namespace id collision: memory '{}' belongs to namespace '{}', cannot upsert into '{}'",
                        write_id,
                        existing_ns,
                        namespace
                    );
                }
            }
            let row_exists = write_owner.is_some();
            let id = write_id;
            // The final id decides managed validation: alias/staging/legacy
            // precedence can rewrite the caller's spelling, so the pre-turn
            // fail-fast check is repeated against the id this turn stores.
            validate_managed_payload(&namespace, &id, &payload)?;
            // Legacy-shaped rows remain updatable only when they already
            // exist: the recheck lives in this turn so a row deleted after the
            // preflight read is not recreated by the write.
            if legacy_address && !legacy_row_still_present(conn, &namespace, &id)? {
                return Err(match &legacy_refusal {
                    Some(reason) => reason.clone().into(),
                    None => anyhow::anyhow!(
                        "legacy-shaped memory '{}' is not present in namespace '{}'; refusing to create it",
                        id,
                        namespace
                    ),
                });
            }
            // Managed-source writes need the catalog tables. DDL runs before
            // the row transaction (spec §7.1): `CALL table_info` ends an
            // explicit transaction. The pre- and post-images decide whether
            // the tables must exist; without them no managed projection can
            // exist to drop either, so an ordinary write pays no catalog probe.
            let pre_image = memory_payload_in_conn(conn, &namespace, &id)?;
            let pre_managed = pre_image.as_ref().is_some_and(|pre| {
                pre.memory_type == ONTOLOGY_MEMORY_TYPE
                    || crate::registry::is_registry_row_payload(&id, &namespace, pre)
            });
            let post_managed = payload.memory_type == ONTOLOGY_MEMORY_TYPE
                || crate::registry::is_registry_row_payload(&id, &namespace, &payload);
            let catalog_tables = if pre_managed || post_managed {
                let catalog = ontobug::Catalog::from_database_uninitialized(
                    std::sync::Arc::clone(&catalog_context.db),
                    &catalog_context.local_path,
                );
                catalog
                    .ensure_table_on(conn)
                    .map_err(|error| anyhow::anyhow!(error))?;
                true
            } else {
                false
            };
            let safe_id = escape_ladybug_string(&id);
            let safe_ns = escape_ladybug_string(&namespace);
            let safe_content = escape_ladybug_string(&payload.content);
            let safe_user_id = escape_ladybug_string(&payload.user_id);
            let safe_memory_type = escape_ladybug_string(&payload.memory_type);
            let safe_agent_name = escape_ladybug_string(
                payload.agent_name.as_deref().unwrap_or("unknown"),
            );
            let safe_location = escape_ladybug_string(&payload.location);
            let safe_location_lines = escape_ladybug_string(&payload.location_lines);
            let safe_metadata = escape_ladybug_string(&serde_json::to_string(&payload.metadata)?);

            let vec_str = cypher_float_array(&vector);

            // Re-decide the metadata-only case inside the turn: the row may
            // have become vector-bearing after the preflight probe, and this
            // write would then preserve a real embedding without running the
            // identity gates (#632).
            let preserves_real_vector = if skip_identity && row_exists {
                let probe = format!(
                    "MATCH (m:Memory {{id: '{}', namespace: '{}'}}) RETURN m.embedding LIMIT 1",
                    safe_id, safe_ns
                );
                match conn.query(&probe)?.next().map(|row| row.row_result()).transpose()? {
                    Some(row) => row
                        .first()
                        .map(vector_from_value)
                        .transpose()?
                        .is_some_and(|vector| vector.iter().any(|value| *value != 0.0)),
                    None => false,
                }
            } else {
                false
            };
            // #409: the marker and the row/vector write are one unit. Wrapping
            // them in a transaction means a write failure cannot leave a marker
            // behind in a store that holds no vector from this write.
            conn.query("BEGIN TRANSACTION")?;
            let write = (|| -> Result<()> {
                if !skip_identity || preserves_real_vector {
                    // The same entry point refuses a write under a serving
                    // descriptor different from a data-bearing store's
                    // recorded one, and refuses a persisted marker that
                    // disagrees with it or with the sidecar.
                    identity_gate.check(conn, false)?;
                }
                first_write_marker
                    .ensure_written_before_first_vector(conn, preserves_real_vector)?;
                if row_exists {
                    // Update only the row this namespace owns. A foreign row with
                    // the same id was refused above and is never touched.
                    // A metadata-only zero vector must not erase a stored real
                    // embedding on an existing row: preserve the vector (#523).
                    let update_query = if skip_identity {
                        format!(
                            "MATCH (m:Memory {{id: '{}', namespace: '{}'}}) SET m.content = '{}', m.user_id = '{}', m.memory_type = '{}', m.agent_name = '{}', m.location = '{}', m.location_lines = '{}', m.metadata = '{}'",
                            safe_id, safe_ns, safe_content, safe_user_id, safe_memory_type, safe_agent_name, safe_location, safe_location_lines, safe_metadata
                        )
                    } else {
                        format!(
                            "MATCH (m:Memory {{id: '{}', namespace: '{}'}}) SET m.content = '{}', m.user_id = '{}', m.memory_type = '{}', m.agent_name = '{}', m.location = '{}', m.location_lines = '{}', m.metadata = '{}', m.embedding = {}",
                            safe_id, safe_ns, safe_content, safe_user_id, safe_memory_type, safe_agent_name, safe_location, safe_location_lines, safe_metadata, vec_str
                        )
                    };
                    conn.query(&update_query)?;
                } else {
                    // Strict new write: no row exists for this id anywhere, so a
                    // plain CREATE lands exactly one row in the requested namespace.
                    let insert_query = format!(
                        "CREATE (m:Memory {{id: '{}', namespace: '{}', content: '{}', user_id: '{}', memory_type: '{}', agent_name: '{}', location: '{}', location_lines: '{}', metadata: '{}', embedding: {}}})",
                        safe_id, safe_ns, safe_content, safe_user_id, safe_memory_type, safe_agent_name, safe_location, safe_location_lines, safe_metadata, vec_str
                    );
                    conn.query(&insert_query)?;
                }
                // Project the managed ontology/registry graphs from the
                // post-image and drop those the pre-image owned but the
                // post-image no longer does, in this same transaction: a
                // failed projection rolls the row write back with it.
                if catalog_tables {
                    let transition = managed_projection_transition(
                        &namespace,
                        &id,
                        pre_image.as_ref(),
                        &payload,
                    )?;
                    if !transition.is_empty() {
                        let scope =
                            crate::store::ontology_catalog::namespace_projection_scope(&namespace)?;
                        let extra_identities: Vec<String> = pre_image
                            .as_ref()
                            .and_then(|payload| {
                                OntologyMetadata::from_metadata(&payload.metadata).ok()
                            })
                            .and_then(|metadata| metadata.ontology_iri)
                            .into_iter()
                            .collect();
                        Self::with_ontobug_catalog_on_conn(
                            &catalog_context,
                            conn,
                            &scope,
                            |catalog, conn, scope| {
                                for graph in &transition.drops {
                                    ensure_no_dependent_managed_imports_on_conn(
                                        catalog,
                                        conn,
                                        scope,
                                        graph,
                                        &extra_identities,
                                    )?;
                                }
                                for graph in &transition.drops {
                                    drop_managed_ontology_graph_on_conn(
                                        catalog, conn, scope, graph,
                                    )?;
                                }
                                for write in &transition.writes {
                                    let (role, options) = match &write.ontology {
                                        Some(metadata) => (
                                            ontology_projection_role(metadata),
                                            ontology_projection_options(metadata),
                                        ),
                                        None => (
                                            ontobug::SchemaRole::Shacl,
                                            ontobug::AddOptions::default(),
                                        ),
                                    };
                                    add_managed_ontology_graph_on_conn(
                                        catalog,
                                        conn,
                                        scope,
                                        &write.graph,
                                        &write.document,
                                        role,
                                        &options,
                                    )?;
                                }
                                Ok(())
                            },
                        )?;
                    }
                }
                Ok(())
            })();
            match write {
                Ok(()) => {
                    if let Err(error) = conn.query("COMMIT") {
                        return Err(rollback_or_report(
                            conn,
                            anyhow::anyhow!("transaction commit failed: {error}"),
                        ));
                    }
                }
                Err(error) => {
                    return Err(rollback_or_report(conn, error));
                }
            }

            // The core row write has landed, so this write's data is in the
            // store: record the first-data transition here, in the
            // committing task, before the best-effort edge bookkeeping.
            // The caller may already have been released by the write
            // deadline; the transition must not depend on what the
            // caller observed. Monotonic and idempotent, so a
            // collision-retry re-run of this closure is safe.
            first_write_flip.flip_store_state_to_data(preserves_real_vector);

            // Emit shape warnings after successful row write.
            for w in &shape_warnings {
                emit_write_shape_warning(&namespace, &id, w);
            }

            let mut deferred_edges = Vec::new();
            let edge_now = chrono::Utc::now().timestamp();

            // F6: collect resolved edge provenance entries to stamp on the row.
            let mut resolved_edge_entries: Vec<serde_json::Value> = Vec::new();

            // Materialise the edges this memory declares. A target that does not exist
            // yet simply produces no edge: MATCH finds nothing and MERGE never runs.
            // That is deliberate -- a rule may name a file the ingester has not reached.
            for edge in edge_specs(&payload.metadata) {
                // F18 endpoint role: GOVERNS requires rule source.
                if edge.rel_type == "GOVERNS" && !(payload.memory_type == "rule" || payload.memory_type == "fact" || payload.memory_type == "context") {
                    emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                        field: "metadata.governs".to_string(),
                        why: format!("endpoint role mismatch: GOVERNS requires source=rule (got {})", payload.memory_type),
                        skipped: "this edge materialization".to_string(),
                    });
                    continue;
                }
                let target = if exact_edge_targets {
                    // The caller guaranteed exact ids, so do not infer a path
                    // or a generation: materialising must bind what it named
                    // even when another node shares the logical path (#363).
                    // The verbatim id is a real note id too (`<ns>::7::path`
                    // is exported as-is), so it is tried before the namespace
                    // prefix is read as an alias for a bare id.
                    match crate::parser::ingest::exact_target_match_fallible(
                        &namespace,
                        &edge.target_id,
                        |candidate| {
                            exact_target_in_namespace_exists(conn, &namespace, candidate)
                                .map_err(|e| e.to_string())
                        },
                    ) {
                        Ok(Some(found)) => found.to_string(),
                        Ok(None) => {
                            deferred_edges.push(crate::traits::EdgeResolutionStatus {
                                rel_type: edge.rel_type.to_string(),
                                declared_target: edge.target_id.clone(),
                                declaration_index: edge.declaration_index,
                                resolution: crate::traits::TargetResolution::Missing,
                            });
                            emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                                field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                                why: "exact target does not exist yet".to_string(),
                                skipped: "this edge materialization".to_string(),
                            });
                            continue;
                        }
                        Err(e) => {
                            deferred_edges.push(crate::traits::EdgeResolutionStatus {
                                rel_type: edge.rel_type.to_string(),
                                declared_target: edge.target_id.clone(),
                                declaration_index: edge.declaration_index,
                                resolution: crate::traits::TargetResolution::Failed(e),
                            });
                            emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                                field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                                why: "exact target lookup failed".to_string(),
                                skipped: "this edge materialization".to_string(),
                            });
                            continue;
                        }
                    }
                } else if let Some(found) =
                    bind_unpinned_own_target(conn, &namespace, &edge.target_id, &rewritten_targets)
                {
                    found
                } else if edge.target_id.contains(crate::parser::ingest::NAMESPACE_SEPARATOR) {
                    // (E) Qualified: exact ID lookup in any namespace.
                    match exact_target_exists(conn, &edge.target_id) {
                        Ok(true) => edge.target_id.clone(),
                        Ok(false) => {
                            if let Some(stripped) = edge.target_id.strip_prefix(&format!("{}{}", namespace, crate::parser::ingest::NAMESPACE_SEPARATOR)) {
                                match resolve_target_on_write(conn, &namespace, stripped) {
                                    crate::traits::TargetResolution::Resolved(found) => found,
                                    _ => {
                                        deferred_edges.push(crate::traits::EdgeResolutionStatus {
                                            rel_type: edge.rel_type.to_string(),
                                            declared_target: edge.target_id.clone(),
                                            declaration_index: edge.declaration_index,
                                            resolution: crate::traits::TargetResolution::Missing,
                                        });
                                        emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                                            field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                                            why: "qualified target does not exist".to_string(),
                                            skipped: "this edge materialization".to_string(),
                                        });
                                        continue;
                                    }
                                }
                            } else {
                                deferred_edges.push(crate::traits::EdgeResolutionStatus {
                                    rel_type: edge.rel_type.to_string(),
                                    declared_target: edge.target_id.clone(),
                                    declaration_index: edge.declaration_index,
                                    resolution: crate::traits::TargetResolution::Missing,
                                });
                                emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                                    field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                                    why: "qualified target does not exist".to_string(),
                                    skipped: "this edge materialization".to_string(),
                                });
                                continue;
                            }
                        }
                        Err(e) => {
                            deferred_edges.push(crate::traits::EdgeResolutionStatus {
                                rel_type: edge.rel_type.to_string(),
                                declared_target: edge.target_id.clone(),
                                declaration_index: edge.declaration_index,
                                resolution: crate::traits::TargetResolution::Failed(e.to_string()),
                            });
                            emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                                field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                                why: "target lookup failed".to_string(),
                                skipped: "this edge materialization".to_string(),
                            });
                            continue;
                        }
                    }
                } else {
                    match resolve_target_on_write(conn, &namespace, &edge.target_id) {
                        crate::traits::TargetResolution::Resolved(found) => found,
                        // Spec §3.2: a GOVERNS target that names a file not yet
                        // ingested auto-materialises a stub `file` node so the
                        // edge forms immediately instead of waiting for an
                        // ingest that may never come. Only the unqualified,
                        // unambiguous `Missing` case stubs -- an ambiguous or
                        // failed resolution, or a qualified cross-namespace id,
                        // still defers.
                        crate::traits::TargetResolution::Missing
                            if edge.rel_type == "GOVERNS" && payload.memory_type == "rule" =>
                        {
                            match materialize_stub_file_node(
                                conn,
                                &namespace,
                                &edge.target_id,
                                &zero_vec,
                            ) {
                                Ok(stub_id) => stub_id,
                                Err(e) => {
                                    deferred_edges.push(crate::traits::EdgeResolutionStatus {
                                        rel_type: edge.rel_type.to_string(),
                                        declared_target: edge.target_id.clone(),
                                        declaration_index: edge.declaration_index,
                                        resolution: crate::traits::TargetResolution::Failed(
                                            e.to_string(),
                                        ),
                                    });
                                    emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                                        field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                                        why: "stub materialization failed".to_string(),
                                        skipped: "this edge materialization".to_string(),
                                    });
                                    continue;
                                }
                            }
                        }
                        resolution @ crate::traits::TargetResolution::Missing
                        | resolution @ crate::traits::TargetResolution::Ambiguous(_)
                        | resolution @ crate::traits::TargetResolution::Failed(_) => {
                            deferred_edges.push(crate::traits::EdgeResolutionStatus {
                                rel_type: edge.rel_type.to_string(),
                                declared_target: edge.target_id.clone(),
                                declaration_index: edge.declaration_index,
                                resolution,
                            });
                            emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                                field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                                why: "unqualified target is missing or ambiguous".to_string(),
                                skipped: "this edge materialization".to_string(),
                            });
                            continue;
                        }
                    }
                };
                // F18 endpoint role matrix: check source/target memory types.
                let target_type = {
                    let q = format!(
                        "MATCH (m:Memory {{id: '{}'}}) WHERE {} RETURN m.memory_type",
                        escape_ladybug_string(&target),
                        non_quarantine_predicate("m")
                    );
                    match conn.query(&q) {
                        // Disposition: a failed row takes this query's failure path (warn, empty type).
                        Ok(mut r) => match r.next().map(|row| row.row_result()).transpose() {
                            Ok(row) => row.map(|row| format!("{}", row[0])).unwrap_or_default(),
                            Err(e) => {
                                tracing::warn!("upsert target_type lookup failed for {target}: {e}");
                                String::new()
                            }
                        },
                        Err(e) => {
                            tracing::warn!("upsert target_type lookup failed for {target}: {e}");
                            String::new()
                        }
                    }
                };
                if !crate::rdf::shacl::endpoint_role_allowed(edge.rel_type, &payload.memory_type, &target_type) {
                    emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                        field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                        why: format!("endpoint role mismatch: {} (source={} target={})", edge.rel_type, payload.memory_type, target_type),
                        skipped: "warn-only: edge materialized despite role mismatch".to_string(),
                    });
                    // warn-only: do not skip edge materialization
                }
                // F18: GOVERNS source must be rule even when target missing/stubbed.
                // (handled above for resolved targets; missing targets skip role check)
                // F6: stamp edge provenance for this resolved declaration.
                let source = EdgeProvenanceSource::from_row(
                    &payload.metadata,
                    &payload.location,
                    &payload.location_lines,
                    &payload.content,
                );
                let (evidence_id, entry) = edge_provenance_entry(
                    &id,
                    edge.rel_type,
                    edge.declaration_index,
                    &edge.target_id,
                    &target,
                    if edge.points_at_target {
                        "self_to_target"
                    } else {
                        "target_to_self"
                    },
                    &source,
                );
                resolved_edge_entries.push(entry);
                if !is_valid_relation_name(edge.rel_type) {
                    deferred_edges.push(crate::traits::EdgeResolutionStatus {
                        rel_type: edge.rel_type.to_string(),
                        declared_target: edge.target_id.clone(),
                        declaration_index: edge.declaration_index,
                        resolution: crate::traits::TargetResolution::Failed(
                            "invalid relation name for Cypher interpolation".to_string(),
                        ),
                    });
                    continue;
                }
                let target_safe = escape_ladybug_string(&target);
                let (from, to) = if edge.points_at_target {
                    (safe_id.as_str(), target_safe.as_str())
                } else {
                    (target_safe.as_str(), safe_id.as_str())
                };
                let evidence_id_safe = escape_ladybug_string(&evidence_id);
                let edge_query = format!(
                    "MATCH (a:Memory {{id: '{}'}}), (b:Memory {{id: '{}'}}) WHERE {} AND {} MERGE (a)-[r:{}]->(b) ON CREATE SET r.source = '{}', r.valid_from = {}, r.valid_to = 0, r.generation = 0, r.extractor = 'upsert', r.evidence_id = '{}' ON MATCH SET r.source = '{}', r.valid_from = {}, r.extractor = 'upsert', r.evidence_id = '{}'",
                    from,
                    to,
                    non_quarantine_predicate("a"),
                    non_quarantine_predicate("b"),
                    edge.rel_type, safe_ns, edge_now, evidence_id_safe, safe_ns, edge_now, evidence_id_safe
                );
                if let Err(e) = conn.query(&edge_query) {
                    deferred_edges.push(crate::traits::EdgeResolutionStatus {
                        rel_type: edge.rel_type.to_string(),
                        declared_target: edge.target_id.clone(),
                        declaration_index: edge.declaration_index,
                        resolution: crate::traits::TargetResolution::Failed(e.to_string()),
                    });
                    emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                        field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                        why: "edge materialization failed".to_string(),
                        skipped: "this edge materialization".to_string(),
                    });
                    eprintln!("[neurostrata:write-shape] edge query error: {}", e);
                }
            }

            // F6: stamp edge_sources provenance on the declaring row's metadata.
            if !resolved_edge_entries.is_empty() {
                // Dedupe identical entries.
                let mut deduped: Vec<serde_json::Value> = Vec::new();
                for e in &resolved_edge_entries {
                    if !deduped.iter().any(|d| d == e) {
                        deduped.push(e.clone());
                    }
                }
                // Build edge_sources array and merge into metadata.
                let edge_sources = serde_json::json!(deduped);
                // Read current metadata, merge edge_sources, write back.
                let read_q = format!(
                    "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' RETURN m.metadata",
                    escape_ladybug_string(&namespace),
                    escape_ladybug_string(&id)
                );
                if let Ok(mut res) = conn.query(&read_q) {
                    // Disposition: mirror this read's failure handling (skipped on query failure; a failed row reads as no row).
                    if let Some(Ok(row)) = res.next().map(|r| r.row_result()) {
                        if let lbug::Value::String(meta_str) = &row[0] {
                            if let Ok(mut meta) = serde_json::from_str::<serde_json::Value>(meta_str) {
                                if let Some(obj) = meta.as_object_mut() {
                                    obj.insert("edge_sources".to_string(), edge_sources);
                                    let new_meta = serde_json::to_string(&meta).unwrap_or_default();
                                    let safe_new_meta = escape_ladybug_string(&new_meta);
                                    let update_q = format!(
                                        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' SET m.metadata = '{}'",
                                        escape_ladybug_string(&namespace),
                                        escape_ladybug_string(&id),
                                        safe_new_meta
                                    );
                                    if let Err(e) = conn.query(&update_q) {
                                        tracing::warn!("edge_sources provenance update failed for '{namespace}:{id}': {e}");
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // Materialize mention edges (always delete old mention-detector rows,
            // then create fresh ones only if there are mentions to write).
            // Deleting unconditionally is required for non-ingested rows: a
            // re-upsert with no mentions must clear edges left from a previous
            // upsert that did have them. Ingested rows never carry mention edges.
            if payload.user_id != "auto-ingestor" {
                let del_q = format!(
                    "MATCH (a:Memory {{id: '{}'}})-[r:RELATES_TO]->(b:Memory) WHERE r.extractor = 'mention-detector' AND {} DELETE r",
                    escape_ladybug_string(&id),
                    non_quarantine_predicate("b")
                );
                if let Err(e) = conn.query(&del_q) {
                    tracing::warn!("stale mention-edge cleanup failed for '{namespace}:{id}': {e}");
                }
                for m in &mentions_for_write {
                    let m_safe = escape_ladybug_string(m);
                    let q = format!(
                        "MATCH (a:Memory {{id: '{}'}}), (b:Memory {{id: '{}'}}) WHERE {} AND {} CREATE (a)-[:RELATES_TO {{source: '{}', valid_from: {}, valid_to: 0, generation: 0, extractor: 'mention-detector', evidence_id: '{}'}}]->(b)",
                        escape_ladybug_string(&id),
                        m_safe,
                        non_quarantine_predicate("a"),
                        non_quarantine_predicate("b"),
                        escape_ladybug_string(&namespace),
                        edge_now,
                        escape_ladybug_string(&id),
                    );
                    if let Err(e) = conn.query(&q) {
                        tracing::warn!("mention-edge creation failed for '{namespace}:{id}': {e}");
                    }
                }
            }

            Ok(crate::traits::UpsertReport {
                id: id.clone(),
                deferred_edges,
            })
        })
        .await;
        // A retired alias must never survive in the in-memory map, even when
        // the rest of the write was refused after the retirement.
        if retired_alias.load(std::sync::atomic::Ordering::Acquire) {
            self.invalidate_legacy_aliases();
        }
        if let Ok(report) = &outcome {
            self.metrics.record(
                &ns_for_post_refresh,
                crate::telemetry::anomaly::MetricKind::MemoryCount,
                "upsert",
                chrono::Utc::now().timestamp(),
                1.0,
                std::collections::BTreeMap::new(),
            );
            // The lexical doc must address the id the write turn actually
            // chose: alias resolution or an in-place legacy row can differ
            // from the spelling the caller asked for.
            let doc = Self::lexical_doc(&ns_for_post_refresh, &report.id, &lexical_payload);
            self.lexical_apply_doc(doc);
            if prefixed_request_alias {
                self.invalidate_legacy_aliases();
            }
            if refresh_ont_after_upsert || report.id == registry_id {
                self.refresh_ontology(&ns_for_post_refresh).await;
            }
            // No caller-side first-data flip: the committing task
            // already recorded the transition inside the write closure
            // (see above), so it is recorded even when this caller was
            // released by the deadline before the write landed.
        }
        outcome
    }

    /// One `CREATE` in one write turn, for a fresh machine-made record. The
    /// engine refuses an id that already exists, so this can never overwrite
    /// or move a row. See `write_machine_record` for what it skips.
    async fn append_record(
        &self,
        namespace: &str,
        id: &str,
        vector: Vec<f32>,
        payload: MemoryPayload,
    ) -> Result<()> {
        self.write_machine_record(namespace, id, vector, payload, false)
            .await
    }

    /// The same one-turn write for a machine-made record under a fixed id:
    /// the row is updated in place when this namespace owns it, created when
    /// no row has the id, and refused when another namespace owns it.
    async fn put_record(
        &self,
        namespace: &str,
        id: &str,
        vector: Vec<f32>,
        payload: MemoryPayload,
    ) -> Result<()> {
        self.write_machine_record(namespace, id, vector, payload, true)
            .await
    }

    /// CAS-by-write-turn: the read and the write happen inside one turn, and
    /// the store's single-writer lock serialises it against every other writer
    /// (in-process and, via the database file lock, cross-process). Concurrent
    /// rule firings therefore serialize instead of losing increments between a
    /// separate get and upsert.
    async fn increment_metadata_counter(&self, namespace: &str, id: &str, key: &str) -> Result<()> {
        reject_quarantine_namespace(namespace, "a metadata counter increment")?;
        reject_embedded_namespace(namespace, "a metadata counter increment")?;
        let namespace = namespace.to_string();
        let id = id.to_string();
        let key = key.to_string();
        // #453: a metadata counter rewrite is a growing write; it shares the
        // byte-cap admission instead of slipping through as maintenance.
        let metadata_len = self.metadata_len_for_estimate(&namespace, &id).await?;
        let incoming =
            estimate_field_row_bytes(&[&namespace, &id, &key]).saturating_add(metadata_len);
        self.write_with_deadline_within_cap(
            "recording a metadata counter",
            Some(incoming),
            move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);
            let safe_id = escape_ladybug_string(&id);
            let read = format!(
                "MATCH (m:Memory) WHERE m.id = '{safe_id}' AND m.namespace = '{safe_ns}' RETURN m.metadata"
            );
            let mut rows = conn.query(&read)?;
            let Some(row) = rows.next().map(|r| r.row_result()).transpose()? else {
                return Ok(());
            };
            let metadata_str = format!("{}", row[0]);
            let mut metadata: Value = serde_json::from_str(&metadata_str)
                .unwrap_or_else(|_| serde_json::json!({}));
            if !metadata.is_object() {
                anyhow::bail!(
                    "memory '{id}' carries metadata that is not an object"
                );
            }
            let hits = metadata
                .get(&key)
                .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)))
                .unwrap_or(0);
            if let Some(obj) = metadata.as_object_mut() {
                obj.insert(key.clone(), serde_json::json!(hits + 1));
            }
            let safe_meta =
                escape_ladybug_string(&serde_json::to_string(&metadata)?);
            let write = format!(
                "MATCH (m:Memory) WHERE m.id = '{safe_id}' AND m.namespace = '{safe_ns}' SET m.metadata = '{safe_meta}'"
            );
            conn.query(&write)?;
            Ok(())
        },
        )
        .await
    }

    async fn search(
        &self,
        namespace: &str,
        vector: Vec<f32>,
        limit: usize,
        include_tasks: bool,
        include_archived: bool,
    ) -> Result<Vec<SearchResult>> {
        let outcome = search_inner(
            self,
            SearchInnerRequest {
                namespace,
                vector,
                limit,
                include_tasks,
                include_archived,
                include_code_ast: true,
                domain_keys: HashSet::new(),
                query_text: None,
                exact: true,
                search_mode: crate::traits::SearchMode::Default,
            },
        )
        .await?;
        Ok(outcome.results)
    }

    async fn search_with_domain(
        &self,
        request: DomainSearchRequest<'_>,
    ) -> Result<DomainSearchOutcome> {
        let DomainSearchRequest {
            namespace,
            vector,
            limit,
            include_tasks,
            include_archived,
            domains,
            query_text,
            exact,
        } = request;
        self.search_hybrid_with_domain(HybridDomainSearchRequest {
            namespace,
            vector,
            limit,
            include_tasks,
            include_archived,
            include_code_ast: true,
            domains,
            query_text,
            exact,
            search_mode: crate::traits::SearchMode::Default,
        })
        .await
    }

    async fn search_lexical(
        &self,
        request: LexicalSearchRequest<'_>,
    ) -> Result<crate::traits::LexicalSearchOutcome> {
        let LexicalSearchRequest {
            namespace,
            query,
            limit,
            include_tasks,
            include_archived,
            domains,
            principal,
            fuzzy_max_distance,
        } = request;
        search_lexical_paged(
            self,
            namespace,
            query,
            0,
            limit,
            include_tasks,
            include_archived,
            domains,
            principal,
            fuzzy_max_distance,
        )
        .await
    }

    async fn rebuild_lexical_index(&self, namespace: Option<&str>) -> Result<usize> {
        // `#8`: a rebuild of the recovery namespace indexes nothing.
        if namespace == Some(QUARANTINE_NAMESPACE) {
            return Ok(0);
        }
        let namespaces = match namespace {
            Some(namespace) => vec![namespace.to_string()],
            None => self.list_namespaces().await?,
        };

        {
            let mut index = self.lexical.write().unwrap_or_else(|e| e.into_inner());
            let mut loaded = self.lexical_loaded.write().expect("lexical loaded lock");
            for namespace in &namespaces {
                index.clear_namespace(namespace);
                loaded.remove(namespace);
            }
        }

        let mut total = 0;
        for namespace in &namespaces {
            self.ensure_lexical_loaded(namespace).await?;
            total += self
                .lexical
                .read()
                .expect("lexical index lock")
                .namespaces
                .get(namespace)
                .map(|partition| partition.len())
                .unwrap_or(0);
        }
        Ok(total)
    }

    async fn nearest_by_raw_distance(
        &self,
        namespace: &str,
        vector: Vec<f32>,
        query: crate::traits::RawDistanceQuery,
    ) -> Result<Vec<crate::traits::RawDistanceCandidate>> {
        // `#8`: quarantined rows never compete as dedup candidates.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        // This path runs ARRAY_DISTANCE too. The marker and sidecar checks
        // must share the query's store turn, otherwise a concurrent first
        // marker write can change the embedding space in between (#457
        // re-review).
        let identity_gate = self.identity_gate();
        let scope = query.scope;
        let limit = query.limit;
        let namespace = namespace.to_string();
        let is_procedure_scope =
            matches!(scope, crate::traits::DedupCandidateScope::Procedure { .. });
        let proc_trigger = match &scope {
            crate::traits::DedupCandidateScope::Procedure { trigger } => Some(trigger.clone()),
            _ => None,
        };

        self.with_conn(move |conn| {
            identity_gate.check(conn, true)?;
            let safe_ns = escape_ladybug_string(&namespace);
            let vec_str = cypher_float_array(&vector);
            let now = chrono::Utc::now().timestamp();
            // ns-748: dedup candidates must honor active-generation/scoped-row
            // filtering so superseded or staged/unpublished rows cannot block
            // writes or be linked as existing memories.
            let active = ActiveGenerations::read_checked(conn, &namespace)?;

            const FETCH_MULTIPLIER: usize = 10;
            let fetch_limit = limit.max(1) * FETCH_MULTIPLIER;

            // Excluded memory types for Domain scope (structural + task + procedure + symbol/code_ast).
            // Procedure scope restricts to memory_type = 'procedure' instead.
            let excluded_types_str = if is_procedure_scope {
                // exclude everything; we filter to procedure in Rust + SQL
                String::new()
            } else {
                let mut excluded = STRUCTURAL_MEMORY_TYPES
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>();
                excluded.push("task".to_string());
                excluded.push("procedure".to_string());
                excluded.push("symbol".to_string());
                excluded.push("code_ast".to_string());
                excluded
                    .iter()
                    .map(|t| format!("'{}'", t))
                    .collect::<Vec<_>>()
                    .join(", ")
            };

            let type_filter = if is_procedure_scope {
                "AND m.memory_type = 'procedure'".to_string()
            } else {
                format!("AND NOT m.memory_type IN [{}]", excluded_types_str)
            };

            let search_query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' {} RETURN m.id, array_distance(m.embedding, {}) AS dist, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata ORDER BY dist ASC, m.id ASC LIMIT {}",
                safe_ns, type_filter, vec_str, fetch_limit
            );

            let result = conn.query(&search_query)?;
            let mut out = Vec::new();
            for row in result {
                if out.len() >= limit {
                    break;
                }
                let row = row.row_result()?;
                let id: String = format!("{}", row[0]);
                let distance: f32 = match &row[1] {
                    lbug::Value::Float(f) if f.is_finite() && *f >= 0.0 => *f,
                    lbug::Value::Double(d) if d.is_finite() && *d >= 0.0 => *d as f32,
                    _ => continue,
                };
                let content: String = format!("{}", row[2]);
                let user_id: String = format!("{}", row[3]);
                let memory_type: String = format!("{}", row[4]);
                let agent_name: String = format!("{}", row[5]);
                let location: String = format!("{}", row[6]);
                let location_lines: String = format!("{}", row[7]);
                let metadata_str: String = format!("{}", row[8]);
                let metadata_val: Value =
                    parse_metadata_or_warn(&metadata_str, "metadata");

                // Lifecycle filters (Rust side).
                if is_retired_at(&metadata_val, now) {
                    continue;
                }
                if is_archived(&metadata_val) {
                    continue;
                }
                if is_mesh_conflicting(&metadata_val) {
                    continue;
                }
                if crate::registry::is_registry_row(&metadata_val) {
                    continue;
                }
                if memory_type != "procedure" && user_id == "auto-ingestor" {
                    continue;
                }
                // ns-748: exclude superseded/staged-unpublished scoped rows.
                if !active.reaches(&id, &namespace, &memory_type, &metadata_val) {
                    continue;
                }

                // Procedure scope: trigger match, not lapsed, not spent.
                if is_procedure_scope {
                    let trig_ok = proc_trigger
                        .as_ref()
                        .map(|t| {
                            metadata_val
                                .get("trigger")
                                .and_then(|v| v.as_str())
                                .map(|s| s == t)
                                .unwrap_or(false)
                        })
                        .unwrap_or(false);
                    if !trig_ok {
                        continue;
                    }
                    // lapsed?
                    if is_retired_at(&metadata_val, now) {
                        continue;
                    }
                    // spent?
                    if let Some(rf) = metadata_val.get("remaining_fires") {
                        if !rf.is_null() && rf.as_i64() == Some(0) {
                            continue;
                        }
                    }
                }

                out.push(crate::traits::RawDistanceCandidate {
                    id,
                    raw_distance: distance,
                    payload: MemoryPayload {
                        content,
                        user_id,
                        memory_type,
                        agent_name: if agent_name == "unknown" || agent_name.is_empty() {
                            None
                        } else {
                            Some(agent_name)
                        },
                        location,
                        location_lines,
                        metadata: metadata_val,
                    },
                });
            }
            Ok(out)
        })
        .await
    }

    async fn find_active_exact_content(
        &self,
        namespace: &str,
        exact_content: &str,
        scope: crate::traits::DedupCandidateScope,
    ) -> Result<Vec<crate::traits::ExactContentCandidate>> {
        // `#8`: quarantined rows never compete as duplicate-content candidates.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        let is_procedure_scope =
            matches!(scope, crate::traits::DedupCandidateScope::Procedure { .. });
        let proc_trigger = match &scope {
            crate::traits::DedupCandidateScope::Procedure { trigger } => Some(trigger.clone()),
            _ => None,
        };
        let namespace = namespace.to_string();
        let exact_content = exact_content.to_string();
        self.with_conn(move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);
            let safe_content = escape_ladybug_string(&exact_content);
            let now = chrono::Utc::now().timestamp();
            // ns-748: dedup candidates must honor active-generation/scoped-row
            // filtering so superseded or staged/unpublished rows cannot block
            // writes or be linked as existing memories.
            let active = ActiveGenerations::read_checked(conn, &namespace)?;

            let type_filter = if is_procedure_scope {
                "AND m.memory_type = 'procedure'".to_string()
            } else {
                let mut excluded = STRUCTURAL_MEMORY_TYPES
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>();
                excluded.push("task".to_string());
                excluded.push("procedure".to_string());
                excluded.push("symbol".to_string());
                excluded.push("code_ast".to_string());
                let s = excluded.iter().map(|t| format!("'{}'", t)).collect::<Vec<_>>().join(", ");
                format!("AND NOT m.memory_type IN [{}]", s)
            };

            let query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.content = '{}' {} RETURN m.id, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata",
                safe_ns, safe_content, type_filter
            );
            let result = conn.query(&query)?;
            let mut out = Vec::new();
            for row in result {
                let row = row.row_result()?;
                let id: String = format!("{}", row[0]);
                let content: String = format!("{}", row[1]);
                let user_id: String = format!("{}", row[2]);
                let memory_type: String = format!("{}", row[3]);
                let agent_name: String = format!("{}", row[4]);
                let location: String = format!("{}", row[5]);
                let location_lines: String = format!("{}", row[6]);
                let metadata_str: String = format!("{}", row[7]);
                let metadata_val: Value =
                    parse_metadata_or_warn(&metadata_str, "metadata");

                if is_retired_at(&metadata_val, now) {
                    continue;
                }
                if is_archived(&metadata_val) {
                    continue;
                }
                if is_mesh_conflicting(&metadata_val) {
                    continue;
                }
                if crate::registry::is_registry_row(&metadata_val) {
                    continue;
                }
                if memory_type != "procedure" && user_id == "auto-ingestor" {
                    continue;
                }
                // ns-748: exclude superseded/staged-unpublished scoped rows.
                if !active.reaches(&id, &namespace, &memory_type, &metadata_val) {
                    continue;
                }

                if is_procedure_scope {
                    let trig_ok = proc_trigger
                        .as_ref()
                        .map(|t| {
                            metadata_val
                                .get("trigger")
                                .and_then(|v| v.as_str())
                                .map(|s| s == t)
                                .unwrap_or(false)
                        })
                        .unwrap_or(false);
                    if !trig_ok {
                        continue;
                    }
                    if is_retired_at(&metadata_val, now) {
                        continue;
                    }
                    if let Some(rf) = metadata_val.get("remaining_fires") {
                        if !rf.is_null() && rf.as_i64() == Some(0) {
                            continue;
                        }
                    }
                }

                out.push(crate::traits::ExactContentCandidate {
                    id,
                    payload: MemoryPayload {
                        content,
                        user_id,
                        memory_type,
                        agent_name: if agent_name == "unknown" || agent_name.is_empty() {
                            None
                        } else {
                            Some(agent_name)
                        },
                        location,
                        location_lines,
                        metadata: metadata_val,
                    },
                });
            }
            Ok(out)
        })
        .await
    }

    async fn delete(&self, namespace: &str, id: &str) -> Result<()> {
        reject_quarantine_namespace(namespace, "a delete")?;
        reject_embedded_namespace(namespace, "a delete")?;
        // A namespace that no release would have written is refused before
        // the write turn, so a malformed scope cannot reach a Cypher match.
        crate::domain::validate_namespace_legacy(namespace)?;
        // Reads must be able to address rows an earlier release wrote, but a
        // malformed address is refused before the turn begins.
        crate::domain::validate_id_for_read(id)?;
        let ownership = crate::domain::validate_id_for_namespace(id, namespace);
        // Keep the raw spelling and the exact spelling this namespace gives
        // the id. The requested row is deleted first: when both spellings
        // coexist, the caller asked for the raw one, not the canonical twin.
        // A foreign-prefixed id that still lives here is a pre-DR-1 anomaly
        // (e.g. a freshness flag); the delete stays scoped to this namespace
        // and must be able to clean it up. It keeps the raw spelling for that
        // fallback, and refuses with the ownership rule only when no such row
        // exists here.
        let canonical_id = match &ownership {
            Ok(()) => crate::domain::canonicalize_id_for_namespace(id, namespace)?,
            Err(_) => id.to_string(),
        };
        let namespace = namespace.to_string();
        let raw_id = id.to_string();
        // A qualified id for a row an older binary wrote bare must delete that
        // stored row, not report the qualified id missing. The lookup uses the
        // canonical spelling so a differently-cased owned prefix still finds
        // the same alias, and a foreign prefix is refused before it can be
        // laundered through an alias that belongs to this namespace.
        let stored_id = if ownership.is_ok() {
            match self.resolve_legacy_alias(&namespace, &canonical_id).await {
                Ok(Some(aliased)) => Some(aliased),
                Ok(None) => None,
                Err(error) => {
                    tracing::warn!("legacy alias lookup failed during delete: {error}");
                    None
                }
            }
        } else {
            None
        };
        let index_namespace = namespace.clone();
        let _index_id = id;
        let safe_ns_for_estimate = escape_ladybug_string(&namespace);
        let safe_id_for_estimate = escape_ladybug_string(id);
        let predicate =
            format!("m.namespace = '{safe_ns_for_estimate}' AND m.id = '{safe_id_for_estimate}'");
        let (rows, edges) = self.count_delete_targets(&predicate).await?;
        let incoming = estimate_bulk_delete_bytes(&[&namespace, id], rows, edges);
        let catalog_context = self.ontobug_catalog_on_conn();
        let outcome =
            self.write_with_deadline_recovery("deleting a memory", incoming, move |conn| {

            // Re-resolve inside the same writer turn as publication. The
            // outer lookup preserves staging-generation semantics; this
            // second lookup catches a repointed alias and refuses a protected
            // target instead of deleting or missing it through a stale id.
            let stored_id = if stored_id.is_some() {
                match legacy_alias_in_conn(conn, &namespace, &canonical_id)? {
                    Some(stored) => Some(stored),
                    None => Some(canonical_id.clone()),
                }
            } else {
                None
            };

            let safe_ns = escape_ladybug_string(&namespace);


            let exists = |candidate: &str| -> Result<bool> {
                Ok(conn
                    .query(&format!(
                        "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' RETURN m.id LIMIT 1",
                        escape_ladybug_string(candidate),
                        safe_ns
                    ))?
                    .next()
                    .is_some())
            };
            // A silent no-op on a missing id reads as success to the caller
            // (the CLI then reports a deletion that never happened), so
            // resolve the row first and fail loudly when it is absent. The
            // requested spelling wins, then the exact spelling this namespace
            // gives the id, then the row an older binary wrote bare and the
            // alias table still points at.
            let mut candidates = vec![raw_id.clone()];
            if canonical_id != raw_id {
                candidates.push(canonical_id.clone());
            }
            if let Some(stored) = stored_id.as_ref() {
                if !candidates.contains(stored) {
                    candidates.push(stored.clone());
                }
            }
            let mut found = None;
            for candidate in &candidates {
                if exists(candidate)? {
                    found = Some(candidate.clone());
                    break;
                }
            }
            let effective_id = match found {
                Some(effective_id) => effective_id,
                None => {
                    // A foreign-prefixed id that still has a row here is a
                    // pre-DR-1 anomaly; only then is the ownership rule the
                    // reason the delete is refused.
                    if let Err(reason) = &ownership {
                        return Err(reason.clone().into());
                    }
                    anyhow::bail!("No memory with id '{}' in namespace '{}'. Note: stored ids are namespace-qualified for ingested nodes.", raw_id, namespace);
                }
            };

            // DDL stays outside the row transaction (spec §7.1). Without a
            // SchemaEntry table there can be no managed projection to drop.
            let catalog_tables = table_exists_checked(conn, "SchemaEntry")?;
            if catalog_tables {
                let catalog = ontobug::Catalog::from_database_uninitialized(
                    Arc::clone(&catalog_context.db),
                    &catalog_context.local_path,
                );
                catalog
                    .ensure_table_on(conn)
                    .map_err(|error| anyhow::anyhow!(error))?;
            }

            // `CALL table_info` is a catalog read that ends an explicit
            // transaction, so the probe happens before BEGIN.
            let legacy_aliases = table_exists_checked(conn, "LegacyIdAlias")?;
            conn.query("BEGIN TRANSACTION")?;
            let write = (|| -> Result<String> {
                let payload = memory_payload_in_conn(conn, &namespace, &effective_id)?;
                let graphs = match payload.as_ref() {
                    Some(payload) => crate::store::ontology_catalog::managed_source_graphs(
                        &namespace,
                        &effective_id,
                        payload,
                    )?,
                    None => Vec::new(),
                };
                if catalog_tables && !graphs.is_empty() {
                    let scope =
                        crate::store::ontology_catalog::namespace_projection_scope(&namespace)?;
                    let extra_identities: Vec<String> = payload
                        .as_ref()
                        .and_then(|payload| {
                            OntologyMetadata::from_metadata(&payload.metadata).ok()
                        })
                        .and_then(|metadata| metadata.ontology_iri)
                        .into_iter()
                        .collect();
                    Self::with_ontobug_catalog_on_conn(
                        &catalog_context,
                        conn,
                        &scope,
                        |catalog, conn, scope| {
                            for graph in &graphs {
                                ensure_no_dependent_managed_imports_on_conn(
                                    catalog,
                                    conn,
                                    scope,
                                    graph,
                                    &extra_identities,
                                )?;
                            }
                            for graph in &graphs {
                                drop_managed_ontology_graph_on_conn(
                                    catalog, conn, scope, graph,
                                )?;
                            }
                            Ok(())
                        },
                    )?;
                }

                conn.query(&format!(
                    "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' DETACH DELETE m",
                    escape_ladybug_string(&effective_id),
                    safe_ns
                ))?;
                // Retire any legacy identity that pointed at the row just removed.
                // A surviving mapping would send the next qualified write back to
                // this deleted bare id and recreate it.
                if legacy_aliases {
                    conn.query(&format!(
                        "MATCH (a:LegacyIdAlias) WHERE a.id = '{}' DELETE a",
                        escape_ladybug_string(&effective_id)
                    ))?;
                }
                Ok(effective_id)
            })();
            finish_write_tx(conn, write)
        })
        .await;
        match outcome {
            Ok(effective_id) => {
                // Only the row that was actually deleted owns a lexical
                // document. The raw and canonical spellings may be separate
                // live rows (for example `Probe::row` and `probe::row`), and
                // every write path keys the document by the stored id, so
                // removing another spelling would erase a surviving row from
                // search while leaving it in the graph.
                self.lexical_remove_doc(&index_namespace, &effective_id);
                self.invalidate_legacy_aliases();
                self.refresh_ontology(&index_namespace).await;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    async fn relocate(&self, id: &str, from: &str, to: &str) -> Result<RelocateOutcome> {
        // Source, destination and id are validated before the row is read or
        // moved, so a malformed destination cannot half-apply a relocation.
        // A bare file-path id written by an earlier release stays relocatable,
        // but only when that row already exists: the legacy shape is a read
        // compatibility gate, never a licence to create a new one.
        crate::domain::validate_namespace(from)?;
        crate::domain::validate_namespace(to)?;
        crate::domain::validate_id_for_read(id)?;
        crate::domain::validate_id_for_namespace(id, from)?;
        // An owned prefix is re-spelled with the exact source namespace before
        // the lookup; an older row may still sit under the raw spelling, so
        // that spelling remains the fallback below.
        let canonical_id = crate::domain::canonicalize_id_for_namespace(id, from)?;
        let strict_id = crate::domain::validate_id(&canonical_id);
        let legacy_source = strict_id.is_err();
        // A quarantined row is not tenant data in any direction: neither its
        // source nor its destination may be the reserved namespace (#7).
        reject_quarantine_namespace(from, "relocating out of the namespace")?;
        reject_embedded_namespace(from, "relocating out of the namespace")?;
        reject_quarantine_namespace(to, "relocating into the namespace")?;
        reject_embedded_namespace(to, "relocating into the namespace")?;
        if !legacy_source && from == to {
            // A strict id in its own namespace is a no-op: no store read.
            return Ok(RelocateOutcome::SameNamespace);
        }
        let effective = match self.get(from, &canonical_id).await? {
            Some((_, payload)) => Some((canonical_id.clone(), payload)),
            None if canonical_id != id => self
                .get(from, id)
                .await?
                .map(|(_, payload)| (id.to_string(), payload)),
            None => None,
        };
        let (effective_id, payload) = match effective {
            Some(found) => found,
            None => {
                // A legacy-shaped id may only move if that row exists. The
                // refusal keeps the DR-2 rule as its reason for both a
                // same-namespace call and a cross-namespace move.
                if legacy_source {
                    return Err(strict_id
                        .expect_err("legacy_source implies strict failure")
                        .into());
                }
                return Ok(RelocateOutcome::NotFound);
            }
        };
        if from == to {
            // Existence proved for a legacy id; there is nowhere to move it.
            return Ok(RelocateOutcome::SameNamespace);
        }
        // An ingested node's id names the namespace that owns it, and the next
        // ingest of that namespace would MERGE onto the moved row and update it
        // where it now sits -- the cross-project theft qualified ids exist to stop.
        if payload.user_id == "auto-ingestor"
            || effective_id.contains(crate::parser::ingest::NAMESPACE_SEPARATOR)
        {
            return Ok(RelocateOutcome::Ingested);
        }

        let index_id = effective_id.clone();
        let index_from = from.to_string();
        let index_to = to.to_string();
        let preflight_managed = payload.memory_type
            == crate::store::ontology_catalog::ONTOLOGY_MEMORY_TYPE
            || crate::registry::is_registry_row_payload(&effective_id, from, &payload);
        let catalog_context = self.ontobug_catalog_on_conn();
        let (id, from, to) = (effective_id, from.to_string(), to.to_string());
        let incoming = estimate_maintenance_wal_bytes(&[&id, &from, &to], 1);
        let outcome =
            self.write_with_deadline_within_cap("moving a memory", Some(incoming), move |conn| {

            // One statement, so there is no moment at which the memory exists in
            // neither namespace, and the row keeps its id, vector and edges.
            // VERIFY the row actually sat in `from` before claiming the move:
            // the SET clause matches-and-mutates silently, so without this the
            // Tantivy index would be rewritten for a row that never moved.
            let exists_query = format!(
                "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' AND m.user_id <> 'auto-ingestor' RETURN m.user_id",
                escape_ladybug_string(&id),
                escape_ladybug_string(&from)
            );
            let present = {
                let mut rows = conn.query(&exists_query)?;
                rows.next().map(|r| r.row_result()).transpose()?.is_some()
            };
            if !present {
                return Ok(RelocateOutcome::NotFound);
            }

            // DDL stays outside the row transaction (spec §7.1). A managed
            // source or destination needs the catalog tables even when the
            // source projection was never created.
            let catalog_tables = if preflight_managed {
                let catalog = ontobug::Catalog::from_database_uninitialized(
                    Arc::clone(&catalog_context.db),
                    &catalog_context.local_path,
                );
                catalog
                    .ensure_table_on(conn)
                    .map_err(|error| anyhow::anyhow!(error))?;
                true
            } else {
                table_exists_checked(conn, "SchemaEntry")?
            };

            conn.query("BEGIN TRANSACTION")?;
            let moved = (|| -> Result<RelocateOutcome> {
                let moved_payload = memory_payload_in_conn(conn, &from, &id)?.ok_or_else(|| {
                    anyhow::anyhow!(
                        "memory '{}' disappeared from namespace '{}' during relocation",
                        id,
                        from
                    )
                })?;
                let source_graphs = crate::store::ontology_catalog::managed_source_graphs(
                    &from,
                    &id,
                    &moved_payload,
                )?;
                let destination_ontology =
                    crate::store::ontology_catalog::ontology_projection_document(
                        &to,
                        &id,
                        &moved_payload,
                    )?;
                let destination_registry =
                    crate::store::ontology_catalog::registry_projection_document(
                        &to,
                        &id,
                        &moved_payload,
                    )?;

                if catalog_tables
                    && (!source_graphs.is_empty()
                        || destination_ontology.is_some()
                        || destination_registry.is_some())
                {
                    let extra_identities: Vec<String> =
                        OntologyMetadata::from_metadata(&moved_payload.metadata)
                            .ok()
                            .and_then(|metadata| metadata.ontology_iri)
                            .into_iter()
                            .collect();
                    let source_scope =
                        crate::store::ontology_catalog::namespace_projection_scope(&from)?;
                    Self::with_ontobug_catalog_on_conn(
                        &catalog_context,
                        conn,
                        &source_scope,
                        |catalog, conn, scope| {
                            for graph in &source_graphs {
                                ensure_no_dependent_managed_imports_on_conn(
                                    catalog,
                                    conn,
                                    scope,
                                    graph,
                                    &extra_identities,
                                )?;
                            }
                            for graph in &source_graphs {
                                drop_managed_ontology_graph_on_conn(
                                    catalog, conn, scope, graph,
                                )?;
                            }
                            Ok(())
                        },
                    )?;
                    let destination_scope =
                        crate::store::ontology_catalog::namespace_projection_scope(&to)?;
                    Self::with_ontobug_catalog_on_conn(
                        &catalog_context,
                        conn,
                        &destination_scope,
                        |catalog, conn, scope| {
                            if let Some((graph, document, metadata)) = &destination_ontology {
                                let options = ontology_projection_options(metadata);
                                add_managed_ontology_graph_on_conn(
                                    catalog,
                                    conn,
                                    scope,
                                    graph,
                                    document,
                                    ontology_projection_role(metadata),
                                    &options,
                                )?;
                            }
                            if let Some((graph, document)) = &destination_registry {
                                add_managed_ontology_graph_on_conn(
                                    catalog,
                                    conn,
                                    scope,
                                    graph,
                                    document,
                                    ontobug::SchemaRole::Shacl,
                                    &ontobug::AddOptions::default(),
                                )?;
                            }
                            Ok(())
                        },
                    )?;
                }

                let query = format!(
                    "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' AND m.user_id <> 'auto-ingestor' SET m.namespace = '{}'",
                    escape_ladybug_string(&id),
                    escape_ladybug_string(&from),
                    escape_ladybug_string(&to)
                );
                conn.query(&query)?;
                Ok(RelocateOutcome::Moved)
            })();
            finish_write_tx(conn, moved)
        })
        .await;
        if matches!(outcome, Ok(RelocateOutcome::Moved)) {
            self.lexical_remove_doc(&index_from, &index_id);
            let mut doc = Self::lexical_doc(&index_to, &index_id, &payload);
            doc.namespace = index_to.clone();
            self.lexical_apply_doc(doc);
            // Both caches changed: the source lost a row and the destination
            // gained one, so refresh after the projection transaction commits.
            self.refresh_ontology(&index_from).await;
            self.refresh_ontology(&index_to).await;
        }
        outcome
    }

    async fn export_database(&self, dir: &str) -> Result<()> {
        let dir = std::path::PathBuf::from(dir);
        let source = self.local_path.clone();
        // Checkpoint first so the snapshot cannot miss writes still in the
        // WAL. The engine's EXPORT DATABASE is not used: it SIGSEGVd in
        // lbug 0.20.4's planner on every store (planExportTableData ->
        // std::__format on a dangling string_view). Revalidated on lbug
        // 0.22.3: EXPORT DATABASE of a fixture store succeeded (Linux
        // x86_64); the file copy below remains the snapshot mechanism.
        //
        // The turn is held across the CHECKPOINT and every file copy, so a
        // writer of this process cannot interleave a write between the
        // flush and the copies (issue #95). It cannot travel through
        // `with_conn`: that takes `write_lock` itself, and tokio's Mutex
        // is not reentrant — so the turn is acquired here, handed to the
        // blocking task through `write_owning_turn`, and kept for the
        // copies below. An external writer (another process, or the same
        // store without this instance's lock) can still mutate the source
        // mid-copy; the metadata bracket on the copy catches that.
        let mut turn = self
            .acquire_write_turn_within(
                "exporting the database",
                write_turn_budget(),
                std::panic::Location::caller(),
            )
            .await?;
        let started = std::time::Instant::now();
        let latch = self.checkpoints.clone();
        let checkpoint_run: CheckpointRun = {
            let (returned, outcome) = Self::write_owning_turn(
                self.db.clone(),
                latch.clone(),
                None,
                turn,
                None,
                move |conn| Ok(guarded_checkpoint(conn, &latch)),
            )
            .await?;
            turn = returned;
            outcome?
        };
        match checkpoint_run {
            // A skip is not a failed checkpoint: nothing was attempted (#211).
            CheckpointRun::Skipped => {
                anyhow::bail!(
                    "checkpoint skipped: an earlier one ran out of buffer pool and a retry would \
                     grow ladybug.db; raise NEUROSTRATA_BUFFER_POOL_BYTES and restart"
                );
            }
            CheckpointRun::Attempted(result) => {
                crate::storage::snapshot::record_checkpoint_outcome(
                    &self.local_path,
                    started.elapsed().as_millis() as u64,
                    result.is_ok(),
                );
                result?;
            }
        }
        // Still held: no writer of this process reaches the copies below.
        let _write_guard = turn;

        Self::export_database_files_with_provenance(&source, &dir, true)
    }

    async fn checkpoint(&self) -> Result<()> {
        // Cleared first: a write that lands while the engine is flushing must
        // survive, and clearing afterwards would drop its mark.
        let had_writes = self.dirty.take();

        // The duration and success of every real checkpoint is recorded so
        // `compute_storage_status` reports actual hygiene, not constants.
        let started = std::time::Instant::now();
        let latch = self.checkpoints.clone();
        let run = self
            .with_conn(move |conn| Ok(guarded_checkpoint(conn, &latch)))
            .await;
        let outcome = match run {
            // The latch skipped it: no CHECKPOINT ran, so nothing is recorded
            // as a failed one. The latch counted the skip itself (#211).
            Ok(CheckpointRun::Skipped) => {
                if had_writes {
                    self.dirty.mark();
                }
                anyhow::bail!(
                    "checkpoint skipped: an earlier one ran out of buffer pool and a retry would \
                     grow ladybug.db; raise NEUROSTRATA_BUFFER_POOL_BYTES and restart"
                );
            }
            Ok(CheckpointRun::Attempted(result)) => {
                crate::storage::snapshot::record_checkpoint_outcome(
                    &self.local_path,
                    started.elapsed().as_millis() as u64,
                    result.is_ok(),
                );
                result
            }
            // A checkpoint the engine refused to even start is a failed
            // attempt in the same accounting as one that failed inside it.
            Err(e) => {
                crate::storage::snapshot::record_checkpoint_outcome(
                    &self.local_path,
                    started.elapsed().as_millis() as u64,
                    false,
                );
                Err(e)
            }
        };

        if outcome.is_err() && had_writes {
            self.dirty.mark();
        }
        outcome
    }

    fn is_dirty(&self) -> bool {
        self.dirty.is_set()
    }

    async fn list_edges(&self, namespace: &str) -> Result<Vec<ProvenancedEdge>> {
        LadybugStore::list_edges(self, namespace).await
    }

    async fn reconcile_contains_parents(
        &self,
        namespace: &str,
        child: &str,
        keep: &[String],
    ) -> Result<usize> {
        reject_quarantine_namespace(namespace, "containment edge reconciliation")?;
        reject_embedded_namespace(namespace, "containment edge reconciliation")?;
        let namespace = namespace.to_string();
        let child = child.to_string();
        let keep = keep.to_vec();
        // Preflight stale edges and metadata size so WAL admission is
        // conservative for unbounded stale deletions + metadata rewrite.
        // Read errors propagate rather than shrinking the estimate.
        let stale_parents = self
            .stale_contains_parent_ids_for_estimate(&namespace, &child, &keep)
            .await?;
        let metadata_len = self.metadata_len_for_estimate(&namespace, &child).await?;
        let mut sized: Vec<&str> = vec![&namespace, &child];
        sized.extend(keep.iter().map(String::as_str));
        sized.extend(stale_parents.iter().map(String::as_str));
        let incoming = estimate_maintenance_wal_bytes(&sized, stale_parents.len().max(1) as usize)
            .saturating_add(metadata_len);
        self.write_with_deadline_within_cap(
            "reconciling containment edges",
            Some(incoming),
            move |conn| reconcile_contains_parents_on(conn, &namespace, &child, &keep),
        )
        .await
    }

    async fn reconcile_declared_edges(
        &self,
        namespace: &str,
        id: &str,
        rel_type: &str,
        keep: &[String],
    ) -> Result<usize> {
        reject_quarantine_namespace(namespace, "declared-edge reconciliation")?;
        reject_embedded_namespace(namespace, "declared-edge reconciliation")?;
        let namespace = namespace.to_string();
        let id = id.to_string();
        let rel_type = rel_type.to_string();
        let keep = keep.to_vec();
        // A reconcile rewrites provenance metadata and can re-add retained
        // bindings; pay for every edge before the write (#453 follow-up).
        // The rewrite serializes the row's whole metadata column, so the
        // existing metadata length pays too, not only the edge targets.
        let incoming = estimate_edge_targets_bytes(&rel_type, &id, keep.iter().map(String::as_str))
            .saturating_add(self.metadata_len_for_estimate(&namespace, &id).await?);
        self.write_with_deadline_within_cap(
            "reconciling declared edges",
            Some(incoming),
            move |conn| reconcile_declared_edges_on(conn, &namespace, &id, &rel_type, &keep),
        )
        .await
    }

    async fn rebind_declared_edges(
        &self,
        namespace: &str,
        id: &str,
        rel_type: &str,
        declared: &[String],
        keep: &[String],
    ) -> Result<usize> {
        reject_quarantine_namespace(namespace, "declared-edge rebinding")?;
        reject_embedded_namespace(namespace, "declared-edge rebinding")?;
        if !is_valid_relation_name(rel_type) {
            anyhow::bail!("invalid relation name for edge rebind: {rel_type}");
        }
        let namespace = namespace.to_string();
        let id = id.to_string();
        let rel_type = rel_type.to_string();
        let keep_owned = keep.to_vec();
        let declared_owned = declared.to_vec();
        // Rebinding and stale-edge reconciliation are ONE admitted write: a
        // refused second phase must not leave the first phase's edges behind.
        // Both phases rewrite the row's metadata column in full (the
        // rebind adds provenance; the reconcile can rewrite it again), so
        // the existing metadata length is charged twice, once per rewrite.
        let metadata_len = self.metadata_len_for_estimate(&namespace, &id).await?;
        let incoming = estimate_edge_targets_bytes(&rel_type, &id, keep.iter().map(String::as_str))
            .saturating_add(estimate_edge_targets_bytes(
                &rel_type,
                &id,
                keep.iter().map(String::as_str),
            ))
            .saturating_add(estimate_maintenance_wal_bytes(
                &[&namespace, &id, &rel_type],
                1,
            ))
            .saturating_add(metadata_len.saturating_mul(2));
        let created = self
            .write_with_deadline_within_cap(
                "rebinding declared edges",
                Some(incoming),
                move |conn| {
                    if keep_owned.is_empty() {
                        reconcile_declared_edges_on(conn, &namespace, &id, &rel_type, &keep_owned)?;
                        return Ok(0);
                    }
                    let safe_ns = escape_ladybug_string(&namespace);
                    let safe_id = escape_ladybug_string(&id);
                    let targets = keep_owned
                        .iter()
                        .map(|target| format!("'{}'", escape_ladybug_string(target)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    // Existing targets are not churn: only a genuinely new binding
                    // is reported as materialised.
                    let existing_query = format!(
                        "MATCH (a:Memory {{id: '{safe_id}'}})-[r:{rel_type}]->(b:Memory) \
                     WHERE a.namespace = '{safe_ns}' AND b.id IN [{targets}] RETURN b.id"
                    );
                    let mut existing = std::collections::HashSet::new();
                    for row in conn.query(&existing_query)? {
                        let row = row.row_result()?;
                        existing.insert(format!("{}", row[0]));
                    }
                    // The unchanged head is the provenance source: its stored
                    // coordinates are what `upsert` would have stamped had the
                    // declaration reached it on this pass.
                    let source = {
                        let query = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_id}' \
                         RETURN m.metadata, m.location, m.location_lines, m.content"
                    );
                        let mut rows = conn.query(&query)?;
                        rows.next()
                            .map(|row| row.row_result())
                            .transpose()?
                            .map(|row| {
                                let metadata = match &row[0] {
                                    lbug::Value::String(raw) => serde_json::from_str(raw)
                                        .unwrap_or_else(|_| serde_json::json!({})),
                                    _ => serde_json::json!({}),
                                };
                                EdgeProvenanceSource::from_row(
                                    &metadata,
                                    &format!("{}", row[1]),
                                    &format!("{}", row[2]),
                                    &format!("{}", row[3]),
                                )
                            })
                    };
                    let now = chrono::Utc::now().timestamp();
                    let mut created = 0usize;
                    let mut fresh_entries: Vec<Value> = Vec::new();
                    for (index, target) in keep_owned.iter().enumerate() {
                        if existing.contains(target) {
                            continue;
                        }
                        let declared_target = declared_owned
                            .get(index)
                            .map(String::as_str)
                            .unwrap_or(target.as_str());
                        let (evidence_id, entry) = match &source {
                            Some(source) => {
                                let (evidence_id, entry) = edge_provenance_entry(
                                    &id,
                                    &rel_type,
                                    index,
                                    declared_target,
                                    target,
                                    "self_to_target",
                                    source,
                                );
                                (evidence_id, Some(entry))
                            }
                            None => (id.clone(), None),
                        };
                        let safe_target = escape_ladybug_string(target);
                        let safe_evidence = escape_ladybug_string(&evidence_id);
                        // Both endpoints must belong to the namespace; a global
                        // MATCH on a repeated id would otherwise bridge namespaces.
                        let query = format!(
                        "MATCH (a:Memory {{id: '{safe_id}'}}), (b:Memory {{id: '{safe_target}'}}) \
                         WHERE a.namespace = '{safe_ns}' AND b.namespace = '{safe_ns}' \
                         MERGE (a)-[r:{rel_type}]->(b) ON CREATE SET r.source = '{safe_ns}', \
                         r.valid_from = {now}, r.valid_to = 0, r.generation = 0, \
                         r.extractor = 'upsert', r.confidence = 1.0, \
                         r.evidence_id = '{safe_evidence}', r.origin = 'local' RETURN r"
                    );
                        // A target that vanished between planning and this write
                        // binds nothing, exactly like upsert, and reports no edge.
                        for _row in conn.query(&query)? {
                            created += 1;
                            if let Some(entry) = entry.clone() {
                                fresh_entries.push(entry);
                            }
                        }
                    }
                    if !fresh_entries.is_empty() {
                        let read_q = format!(
                        "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.id = '{safe_id}' \
                         RETURN m.metadata"
                    );
                        let mut rows = conn.query(&read_q)?;
                        if let Some(row) = rows.next().map(|r| r.row_result()).transpose()? {
                            if let lbug::Value::String(meta_str) = &row[0] {
                                if let Ok(mut meta) = serde_json::from_str::<Value>(meta_str) {
                                    if let Some(obj) = meta.as_object_mut() {
                                        let sources = obj
                                            .entry("edge_sources".to_string())
                                            .or_insert_with(|| serde_json::json!([]));
                                        if !sources.is_array() {
                                            *sources = serde_json::json!([]);
                                        }
                                        let sources = sources.as_array_mut().expect("array");
                                        for entry in fresh_entries {
                                            // One citation per live binding: only
                                            // the entry for this binding is
                                            // replaced, so retained declarations
                                            // and earlier rebinds keep theirs.
                                            sources.retain(|existing| {
                                                !(existing.get("rel_type") == entry.get("rel_type")
                                                    && existing.get("extractor")
                                                        == entry.get("extractor")
                                                    && existing.get("resolved_target")
                                                        == entry.get("resolved_target"))
                                            });
                                            sources.push(entry);
                                        }
                                        if let Ok(new_meta) = serde_json::to_string(&meta) {
                                            let update_q = format!(
                                                "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' \
                                             AND m.id = '{safe_id}' SET m.metadata = '{}'",
                                                escape_ladybug_string(&new_meta)
                                            );
                                            conn.query(&update_q)?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    reconcile_declared_edges_on(conn, &namespace, &id, &rel_type, &keep_owned)?;
                    Ok(created)
                },
            )
            .await?;
        Ok(created)
    }

    async fn relink_edges(&self, namespace: &str, source_key: &str) -> Result<usize> {
        reject_quarantine_namespace(namespace, "edge relinking")?;
        reject_embedded_namespace(namespace, "edge relinking")?;
        // Declarations live in each memory's metadata, which survives ingestion;
        // only the edges themselves are lost with the nodes. Replaying them is
        // therefore a read of what is already stored, not a guess.
        // Read the generation FIRST, then build the plan. Reversing these two
        // reads let a publication land in between: the plan would describe the
        // old tree while `active_gen` named the new one, and the in-turn guard
        // below would accept its own stale plan. A publication landing after
        // the plan is built is caught by that same guard.
        let active_gen = self.active_generation(namespace, source_key).await?;
        let memories = self.list(namespace, None, None).await?;

        // Source-scoped rows: mention detection and the mention-relink gate use
        // only the requested source's rows, so a legacy unscoped source (or a
        // different source) cannot enable or influence mention relinking (#587).
        let source_memories: Vec<&SearchResult> = memories
            .iter()
            .filter(|m| {
                row_source_key(&m.payload.metadata)
                    .map(|sk| sk == source_key)
                    .unwrap_or(false)
            })
            .collect();

        // The published generation's logical paths, namespace-wide. A stub
        // materialised before the file was ingested is a placeholder; once the
        // real node arrives it must be retired so the placeholder never shadows
        // the real tree.
        let active_paths: std::collections::HashSet<String> = memories
            .iter()
            .filter_map(|m| match crate::parser::ingest::split_scoped_id(&m.id) {
                Some((_, gen, _)) if gen == active_gen => {
                    Some(crate::parser::ingest::logical_path_of(&m.id).to_string())
                }
                _ => None,
            })
            .collect();
        // #487 + #587: mention relinking is gated on the *requested source*
        // having an active symbol index. Only ingested symbol rows form that
        // index: a source-scoped rule, task, file or doc section at the active
        // generation is not a symbol, so it must not arm mention rediscovery or
        // cleanup (#632). `symbol` is canonical; `code_ast` is its stored alias.
        // A legacy store has no source-scoped rows, so this is empty and
        // mention rediscovery/cleanup is skipped; another source's rows must
        // never enable it for this source.
        let mention_active_paths: std::collections::HashSet<String> = source_memories
            .iter()
            .filter(|m| {
                m.payload.user_id == "auto-ingestor"
                    && matches!(m.payload.memory_type.as_str(), "symbol" | "code_ast")
            })
            .filter_map(|m| match crate::parser::ingest::split_scoped_id(&m.id) {
                Some((_, gen, _)) if gen == active_gen => {
                    Some(crate::parser::ingest::logical_path_of(&m.id).to_string())
                }
                _ => None,
            })
            .collect();
        let mention_relink_enabled = !mention_active_paths.is_empty();

        // Ids stored before node ids became repository-relative are absolute, so
        // a rule written to match them declares C:/proj/src/foo.rs and matches
        // nothing now. Resolve those by path suffix against the ids that do
        // exist, and leave an ambiguous suffix alone rather than guess. Only the
        // active generation's nodes are reachable: a rule always re-attaches to
        // this source's published tree, never to a superseded one. Rows stamped
        // with another source's key are excluded (#632): generation numbers are
        // per source, so a namespace-wide index would let another source's rows
        // at the same generation number satisfy this source's declarations.
        // Legacy unscoped rows stay in scope, as they always were -- a store
        // written before rows carried a source key still relinks.
        //
        // F0160: relink deliberately stays source-scoped
        // (`GenerationScope::SourceActive`) over rows filtered to this source
        // (plus legacy unscoped rows). Generation pointers are per source, so
        // a citation or declaration relinked for one source must bind only to
        // that source's published generation, never to another source's row
        // that happens to share the namespace or a generation number. Doctor
        // classification deliberately pins namespace-wide live generations
        // (`GenerationScope::NamespacePinned`); both scopes share construction
        // through `KnownIds::for_scope`.
        let known = KnownIds::active(
            memories
                .iter()
                .filter(|m| row_source_key(&m.payload.metadata).is_none_or(|sk| sk == source_key))
                .map(|m| m.id.as_str()),
            active_gen,
        );
        // The mention candidate index is scoped to the requested source (#587):
        // a rule relinked under one source resolves mentions only against that
        // source's published symbols.
        let mention_known =
            KnownIds::active(source_memories.iter().map(|m| m.id.as_str()), active_gen);
        // Cache warm-up for the mention pass below: derives the candidate
        // map once; every `detect_mentions` call thereafter reads the
        // memoized map instead of rebuilding it per memory.
        let _ = mention_known.mention_candidates();
        // Mention ownership (#587): rows explicitly stamped with another
        // source's key are never rewritten or cleaned by this source's mention
        // pass. Unscoped normative rows stay in scope, as they always were.
        // Ingested symbol rows are not owners either: they never carry mention
        // edges and are excluded from rediscovery above, so treating them as
        // cleanup owners would delete legacy edges nothing regenerates (#632).
        let mention_scope_ids: std::collections::HashSet<String> = memories
            .iter()
            .filter(|m| m.payload.user_id != "auto-ingestor")
            .filter(|m| row_source_key(&m.payload.metadata).is_none_or(|sk| sk == source_key))
            .map(|m| m.id.clone())
            .collect();

        let namespace_ids: std::collections::HashSet<&str> =
            memories.iter().map(|m| m.id.as_str()).collect();

        // Grouped by relationship because the type is part of the statement and
        // cannot be a value in it: three groups, so three statements, whatever
        // the edge count.
        let mut wanted: std::collections::HashMap<&'static str, Vec<(String, String)>> =
            std::collections::HashMap::new();
        // Vault declarations are replayed under the same ownership as their
        // materialisation (`upsert`), so a later reconcile can retire them.
        let mut vault_wanted: std::collections::HashMap<&'static str, Vec<(String, String)>> =
            std::collections::HashMap::new();
        let mut vault_citations: EdgeCitations = std::collections::HashMap::new();
        // The resolved outgoing binding set replay owns per declarer. It is
        // recorded before resolution so a declaration whose target is absent
        // still retires the alias binding it replaced.
        let mut vault_keep: std::collections::HashMap<(String, &'static str), Vec<String>> =
            std::collections::HashMap::new();
        let mut by_suffix = 0usize;
        let mut mention_pairs: Vec<(String, String)> = Vec::new();
        let mut mention_updates: Vec<(String, String)> = Vec::new();

        for memory in &memories {
            // A retired memory no longer governs anything. Replaying its
            // declarations would give the corrected-away wording its edges back.
            // Its id stays among the known targets above, though: something live
            // may still point at it.
            if is_retired(&memory.payload.metadata) {
                continue;
            }
            // An ingested node from a superseded generation must not have its
            // structural (`contained_by`) edges replayed: only this source's
            // active generation is live. Rules, facts and tasks (never
            // generation-scoped) are always live.
            if memory.payload.user_id == "auto-ingestor" {
                match crate::parser::ingest::split_scoped_id(&memory.id) {
                    Some((_, gen, _)) if gen == active_gen => {}
                    _ => continue,
                }
            }
            // Emit any shape warnings from this memory's metadata.
            let warnings = write_shape_warnings(&memory.payload);
            for w in &warnings {
                emit_write_shape_warning(namespace, &memory.id, w);
            }
            // A vault declaration names an exact id. Replay binds it verbatim
            // in this namespace, and a target not written yet stays deferred:
            // path or symbol inference would relink a colliding ingested node.
            let exact_edge_targets = has_exact_edge_targets(&memory.payload.metadata);
            let specs = edge_specs(&memory.payload.metadata);
            // Built once per flagged declarer: the evidence id hashes the
            // content, and every declaration on the row shares the same
            // coordinates.
            let provenance_source = (exact_edge_targets && !specs.is_empty()).then(|| {
                EdgeProvenanceSource::from_row(
                    &memory.payload.metadata,
                    &memory.payload.location,
                    &memory.payload.location_lines,
                    &memory.payload.content,
                )
            });
            for edge in specs {
                if exact_edge_targets && edge.points_at_target {
                    vault_keep
                        .entry((memory.id.clone(), edge.rel_type))
                        .or_default();
                }
                let target = if exact_edge_targets {
                    match crate::parser::ingest::exact_target_match(
                        namespace,
                        &edge.target_id,
                        |candidate| namespace_ids.contains(candidate),
                    ) {
                        Some(found) => found.to_string(),
                        None => continue,
                    }
                } else {
                    match known.resolve(&edge.target_id) {
                        Some(resolved) => {
                            if resolved != edge.target_id {
                                by_suffix += 1;
                            }
                            resolved
                        }
                        // Kept as declared rather than dropped: it names nothing this
                        // namespace holds, but the match is not namespaced, so it can
                        // still land on a node another namespace ingested -- which is
                        // what the statement-per-edge loop did.
                        None => edge.target_id.clone(),
                    }
                };
                let pair = if edge.points_at_target {
                    (memory.id.clone(), target)
                } else {
                    (target, memory.id.clone())
                };
                if exact_edge_targets && edge.points_at_target {
                    vault_keep
                        .entry((memory.id.clone(), edge.rel_type))
                        .or_default()
                        .push(pair.1.clone());
                }
                if let Some(source) = provenance_source.as_ref() {
                    let orientation = if edge.points_at_target {
                        "self_to_target"
                    } else {
                        "target_to_self"
                    };
                    let resolved_target = if edge.points_at_target {
                        &pair.1
                    } else {
                        &pair.0
                    };
                    let (_, entry) = edge_provenance_entry(
                        &memory.id,
                        edge.rel_type,
                        edge.declaration_index,
                        &edge.target_id,
                        resolved_target,
                        orientation,
                        source,
                    );
                    vault_citations
                        .entry(edge.rel_type)
                        .or_default()
                        .insert(pair.clone(), (memory.id.clone(), entry));
                    vault_wanted.entry(edge.rel_type).or_default().push(pair);
                } else {
                    wanted.entry(edge.rel_type).or_default().push(pair);
                }
            }

            // Mention linking (OxiRS §1.8): rediscover mentions against new index.
            if mention_relink_enabled
                && memory.payload.user_id != "auto-ingestor"
                && row_source_key(&memory.payload.metadata).is_none_or(|sk| sk == source_key)
            {
                let mut mentions = crate::mention::detect_mentions(
                    &memory.payload.content,
                    &memory.payload.location,
                    &mention_known,
                );
                mentions.retain(|m| m != &memory.id);
                if let Some(arr) = memory
                    .payload
                    .metadata
                    .get("related_to")
                    .and_then(|v| v.as_array())
                {
                    let declared: std::collections::HashSet<String> = arr
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect();
                    mentions.retain(|m| !declared.contains(m));
                }
                let mut meta = memory.payload.metadata.clone();
                if mentions.is_empty() {
                    if let Some(obj) = meta.as_object_mut() {
                        obj.remove("mentions");
                    }
                } else {
                    if let Some(obj) = meta.as_object_mut() {
                        obj.insert("mentions".to_string(), serde_json::json!(mentions));
                    }
                    for m in &mentions {
                        mention_pairs.push((memory.id.clone(), m.clone()));
                    }
                }
                if meta != memory.payload.metadata {
                    mention_updates.push((memory.id.clone(), meta.to_string()));
                }
            }
        }

        if wanted.is_empty()
            && vault_wanted.is_empty()
            && vault_keep.is_empty()
            && active_paths.is_empty()
            && mention_pairs.is_empty()
            && mention_updates.is_empty()
        {
            // No work is still a successful relink: the pending marker must be
            // cleared so a later ingest does not replay recovery for this
            // generation forever. Use the same active-generation and lease
            // guard as the normal completion path.
            self.clear_pending_relink_if_active(namespace, source_key, active_gen)
                .await?;
            return Ok(0);
        }

        if by_suffix > 0 {
            println!(
                "Relinked {} edge(s) whose declared target was an older absolute path",
                by_suffix
            );
        }

        let namespace_owned = namespace.to_string();
        // Replay writes every retained binding and every mention edge, plus
        // the metadata rows carrying their provenance. Account for all of it
        // before the write, not just for the declarer (#453 follow-up).
        let incoming = wanted
            .iter()
            .chain(vault_wanted.iter())
            .fold(0u64, |total, (rel, pairs)| {
                total.saturating_add(estimate_edge_pairs_bytes(
                    rel,
                    pairs
                        .iter()
                        .map(|(source, target)| (source.as_str(), target.as_str())),
                ))
            })
            .saturating_add(estimate_edge_pairs_bytes(
                "RELATES_TO",
                mention_pairs
                    .iter()
                    .map(|(source, target)| (source.as_str(), target.as_str())),
            ))
            .saturating_add(mention_updates.iter().fold(0u64, |total, (_, meta)| {
                total
                    .saturating_add(meta.len() as u64)
                    .saturating_add(ROW_OVERHEAD_BYTES)
            }));
        let source_key_owned = source_key.to_string();
        let pointer_id = escape_ladybug_string(&crate::parser::ingest::generation_key(
            namespace, source_key,
        ));
        let lease = escape_ladybug_string(&crate::parser::generation::stage_lease_id(
            namespace, source_key, active_gen,
        ));
        self.write_with_deadline_within_cap("relinking the graph", Some(incoming), move |conn| {
            // One transaction: a later statement failing must not leave an
            // earlier mentions rewrite, stub retirement or edge replay
            // committed against a pointer the caller is about to roll back.
            conn.query("BEGIN TRANSACTION")?;
            // Re-check inside the write turn. The plan was built from an
            // active-generation snapshot taken before this turn; a newer
            // publication may have landed in between, and applying the stale
            // plan (or clearing its pending marker) would strand the newer
            // tree with missing edges.
            let active_read = format!(
                "MATCH (g:IngestGeneration) WHERE g.id = '{pointer_id}' RETURN g.active_generation, g.namespace, g.source_key"
            );
            let owner = conn
                .query(&active_read)?
                .next()
                .map(|row| row.row_result())
                .transpose()?;
            let current = owner
                .as_ref()
                .map(|row| format!("{}", row[0]).parse::<i64>().unwrap_or(0).max(0) as u64)
                .unwrap_or(0);
            let owner_matches = owner.as_ref().is_none_or(|row| {
                format!("{}", row[1]) == namespace_owned && format!("{}", row[2]) == source_key_owned
            });
            if current != active_gen || !owner_matches {
                return Err(rollback_or_report(
                    conn,
                    anyhow::anyhow!(
                        "stale relink plan: generation {active_gen} no longer owns this pointer; refusing to apply its edges"
                    ),
                ));
            }
            let inner: Result<usize> = (|| {
            // Update only mentions metadata rows that actually changed, batched
            // via UNWIND to avoid a separate write transaction per memory.
            for chunk in mention_updates.chunks(100) {
                let list = chunk
                    .iter()
                    .map(|(id, meta)| {
                        format!(
                            "{{id: '{}', meta: '{}'}}",
                            escape_ladybug_string(id),
                            escape_ladybug_string(meta)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let batch_q = format!(
                    "UNWIND [{}] AS u MATCH (m:Memory {{id: u.id}}) WHERE m.namespace = '{}' SET m.metadata = u.meta",
                    list,
                    escape_ladybug_string(&namespace_owned)
                );
                if let Err(e) = conn.query(&batch_q) {
                    tracing::warn!("relink: mentions metadata batch write failed ({e}), falling back to per-row");
                    for (id, meta) in chunk {
                        let q = format!(
                            "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' SET m.metadata = '{}'",
                            escape_ladybug_string(&namespace_owned),
                            escape_ladybug_string(id),
                            escape_ladybug_string(meta)
                        );
                        conn.query(&q).map_err(|e| {
                            anyhow::anyhow!("relink: mentions metadata write failed for {id}: {e}")
                        })?;
                    }
                }
            }
            // Retire stubs before replaying edges: the replayed declaration
            // then points at the real node, not the placeholder it replaced.
            let _ = retire_replaced_stubs(conn, &namespace_owned, &active_paths)?;
            let mut created = 0usize;
            let relink_now = chrono::Utc::now().timestamp();
            // Vault declarations first: a pair declared by both a flagged row
            // and an ordinary row belongs to reconciliation.
            let vault_replay = EdgeReplay {
                namespace: &namespace_owned,
                generation: active_gen,
                now: relink_now,
                extractor: "upsert",
                citations: Some(&vault_citations),
            };
            for (rel_type, pairs) in &vault_wanted {
                created += create_missing_edges(conn, rel_type, pairs, &vault_replay)?;
            }
            // Replay owns the exact binding set, so retire what the preferred
            // targets replaced before ordinary declarations replay: a pair
            // both declare is then re-created under its own owner.
            for ((declarer, rel_type), keep) in &vault_keep {
                reconcile_declared_edges_on(
                    conn,
                    &namespace_owned,
                    declarer,
                    rel_type,
                    keep,
                )?;
            }
            let relink_replay = EdgeReplay {
                namespace: &namespace_owned,
                generation: active_gen,
                now: relink_now,
                extractor: "relink",
                citations: None,
            };
            for (rel_type, pairs) in &wanted {
                created += create_missing_edges(conn, rel_type, pairs, &relink_replay)?;
            }
            // Only delete existing mention-detector edges if any are stale
            // (not present in the current mention_pairs set). Skip entirely when
            // mention relink is disabled (#487: legacy unscoped stores have no
            // active-generation symbol index to rediscover against).
            if mention_relink_enabled {
                let wanted_mention_set: std::collections::HashSet<&(String, String)> =
                    mention_pairs.iter().collect();
                let existing_mention_q = format!(
                    "MATCH (a:Memory)-[r:RELATES_TO]->(b:Memory) WHERE a.namespace = '{}' AND r.extractor = 'mention-detector' RETURN a.id, b.id",
                    escape_ladybug_string(&namespace_owned)
                );
                // Only edges owned by this source's rows (or unscoped rows)
                // are candidates: another source's mention edges belong to
                // its own relink (#587).
                let mut stale_mention_pairs: Vec<(String, String)> = Vec::new();
                for row in conn.query(&existing_mention_q)? {
                    let row = row.row_result()?;
                    let pair = (format!("{}", row[0]), format!("{}", row[1]));
                    if mention_scope_ids.contains(&pair.0) && !wanted_mention_set.contains(&pair) {
                        stale_mention_pairs.push(pair);
                    }
                }
                // Delete only the stale pairs, batched: a namespace-wide wipe
                // would also strip another source's mention edges (#587).
                for chunk in stale_mention_pairs.chunks(100) {
                    let list = chunk
                        .iter()
                        .map(|(a, b)| {
                            format!(
                                "{{a: '{}', b: '{}'}}",
                                escape_ladybug_string(a),
                                escape_ladybug_string(b)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    let del_q = format!(
                        "UNWIND [{}] AS u MATCH (a:Memory {{id: u.a}})-[r:RELATES_TO]->(b:Memory {{id: u.b}}) WHERE a.namespace = '{}' AND r.extractor = 'mention-detector' AND {} DELETE r",
                        list,
                        escape_ladybug_string(&namespace_owned),
                        non_quarantine_predicate("b")
                    );
                    conn.query(&del_q).map_err(|e| {
                        anyhow::anyhow!("relink: mention-detector edge cleanup failed: {e}")
                    })?;
                }
                if !mention_pairs.is_empty() {
                    created += create_missing_edges(
                        conn,
                        "RELATES_TO",
                        &mention_pairs,
                        &EdgeReplay {
                            namespace: &namespace_owned,
                            generation: active_gen,
                            now: relink_now,
                            extractor: "mention-detector",
                            citations: None,
                        },
                    )?;
                }
            }
            Ok(created)
            })();
            match inner {
                Ok(created) => {
                    // Clear only the marker this relink completed, and only
                    // while the pointer still names its generation. Another
                    // publication must keep its own pending recovery. A failed
                    // clear rolls the transaction back so the caller can retry
                    // rather than reporting a complete graph with a stale marker.
                    let clear = format!(
                        "MATCH (g:IngestGeneration) WHERE g.id = '{pointer_id}' AND g.active_generation = {active_gen} AND (g.stage_lease_id = '{lease}' OR (g.stage_lease_id = '' AND g.namespace = '{}' AND g.source_key = '{}')) SET g.relink_pending = false",
                        escape_ladybug_string(&namespace_owned),
                        escape_ladybug_string(&source_key_owned)
                    );
                    conn.query(&clear).map_err(|e| {
                        anyhow::anyhow!("relink: could not clear the pending marker: {e}")
                    })?;
                    conn.query("COMMIT")?;
                    Ok(created)
                }
                Err(e) => {
                    Err(rollback_or_report(conn, e))
                }
            }
        })
        .await
    }

    async fn clear_ingested(&self, namespace: &str) -> Result<()> {
        reject_quarantine_namespace(namespace, "clearing ingested rows")?;
        reject_embedded_namespace(namespace, "clearing ingested rows")?;
        let namespace = namespace.to_string();
        let index_namespace = namespace.clone();
        let safe_ns = escape_ladybug_string(&namespace);
        let predicate = format!("m.namespace = '{safe_ns}' AND m.user_id = 'auto-ingestor'");
        let (rows, edges) = self.count_delete_targets(&predicate).await?;
        // Strict admission: bulk ingest deletion is not a remedy for a full
        // store. Only raising the cap or a specific-id delete is supported.
        let incoming = estimate_bulk_delete_bytes(&[&namespace], rows, edges);
        let outcome = self.write_with_deadline_within_cap(
            "clearing the ingested rows",
            Some(incoming),
            move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);

            // Every row the ingester owns: the AST symbols and the directory/file
            // nodes too, since ingestion rebuilds the whole structure for a namespace
            let query = format!("MATCH (m:Memory) WHERE m.namespace = '{}' AND m.user_id = 'auto-ingestor' DETACH DELETE m", safe_ns);
            conn.query(&query)?;
            Ok(())
            },
        )
        .await;
        if outcome.is_ok() {
            self.lexical_remove_where(&index_namespace, |doc| doc.user_id == "auto-ingestor");
        }
        outcome
    }

    async fn begin_generation(&self, namespace: &str, source_key: &str) -> Result<u64> {
        reject_quarantine_namespace(namespace, "beginning a generation")?;
        reject_embedded_namespace(namespace, "beginning a generation")?;
        let namespace = namespace.to_string();
        let source_key = source_key.to_string();
        // #453: a begin creates the generation and pointer rows, so it is a
        // growing write subject to the byte cap.
        let incoming = estimate_field_row_bytes(&[&namespace, &source_key]).saturating_mul(3);
        self.write_with_deadline_within_cap(
            "beginning a staging generation",
            Some(incoming),
            move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);
            let safe_sk = escape_ladybug_string(&source_key);

            // Read the current counter (default 0), then write counter + 1 in
            // the same write turn. The single-writer lock serialises this
            // against every other store write, so the read and the bump are one
            // atomic step and no two begins hand out the same generation. The
            // counter is shared across sources (keyed by namespace alone), so a
            // generation number never collides between two worktrees.
            let read = format!(
                "MATCH (g:IngestGeneration) WHERE g.id = '{}' RETURN g.counter",
                safe_ns
            );
            let mut current: i64 = 0;
            let mut rows = conn.query(&read)?;
            if let Some(row) = rows.next().map(|r| r.row_result()).transpose()? {
                current = format!("{}", row[0]).parse::<i64>().unwrap_or(0);
            }
            let next = (current.max(0) as u64).saturating_add(1);

            let write = format!(
                "MERGE (g:IngestGeneration {{id: '{}'}}) ON CREATE SET g.namespace = '{}', g.source_key = '', g.counter = {}, g.active_generation = 0 ON MATCH SET g.counter = {}",
                safe_ns, safe_ns, next, next
            );
            conn.query(&write)?;

            // Ensure this source has a pointer row. Its active generation is
            // left untouched here: it stays on the last published generation
            // until `publish_generation` flips it.
            let pointer = format!(
                "MERGE (g:IngestGeneration {{id: '{}'}}) ON CREATE SET g.namespace = '{}', g.source_key = '{}', g.counter = 0, g.active_generation = 0",
                escape_ladybug_string(&crate::parser::ingest::generation_key(
                    &namespace,
                    &source_key
                )),
                safe_ns,
                safe_sk
            );
            conn.query(&pointer)?;

            // Each overlapping ingest gets its own staging row; retention
            // protects them all until each publishes or aborts. The base (the
            // active generation this ingest will carry forward from) is
            // protected too: another ingest can publish newer generations
            // before this one finishes, and carry-forward still reads the base.
            let pointer_id = escape_ladybug_string(&crate::parser::ingest::generation_key(
                &namespace,
                &source_key,
            ));
            let read_active = format!(
                "MATCH (g:IngestGeneration) WHERE g.id = '{pointer_id}' RETURN g.active_generation"
            );
            let base = conn
                .query(&read_active)?
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .map(|row| format!("{}", row[0]).parse::<i64>().unwrap_or(0).max(0) as u64)
                .unwrap_or(0);
            let staging_id = format!(
                "{}::{}",
                crate::parser::ingest::generation_key(&namespace, &source_key),
                next
            );
            let staging = format!(
                "MERGE (s:StagingGeneration {{id: '{}'}}) SET s.namespace = '{}', s.source_key = '{}', s.generation = {}, s.base_generation = {}, s.created_at = {}",
                escape_ladybug_string(&staging_id),
                safe_ns,
                safe_sk,
                next,
                base,
                chrono::Utc::now().timestamp()
            );
            conn.query(&staging)?;

            Ok(next)
        },
        )
        .await
    }

    async fn publish_generation(
        &self,
        namespace: &str,
        source_key: &str,
        generation: u64,
    ) -> Result<()> {
        reject_quarantine_namespace(namespace, "publishing a generation")?;
        reject_embedded_namespace(namespace, "publishing a generation")?;
        #[cfg(test)]
        publication_phase_barrier("staged", generation);
        let namespace = namespace.to_string();
        let refresh_ns = namespace.clone();
        let source_key = source_key.to_string();
        // Record who owns this pending relink. The pointer key alone is not
        // enough: `::` is legal inside a namespace, so lookalike owners share
        // one row and only an unambiguous lease id can attribute the marker.
        let lease = crate::parser::generation::stage_lease_id(&namespace, &source_key, generation);
        let safe_lease = escape_ladybug_string(&lease);
        // The flip MERGEs one pointer row; the namespace/source strings are
        // the only fields it can grow (#453 follow-up).
        let pointer_id_est = crate::parser::ingest::generation_key(&namespace, &source_key);
        let incoming = estimate_field_row_bytes(&[&pointer_id_est, &namespace, &source_key]);
        self.write_with_deadline_within_cap(
            "publishing a staging generation",
            Some(incoming),
            move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);
            let safe_sk = escape_ladybug_string(&source_key);
            let pointer_id = escape_ladybug_string(&crate::parser::ingest::generation_key(
                &namespace,
                &source_key,
            ));

            // What this attempt changes, and the pointer it must put back if
            // reconciliation fails after the flip (#1). A failed publication
            // must leave the previous generation exactly as it was.
            let mut journal = PublicationJournal::default();
            let mut previous = 0u64;
            let mut prior_previous = 0u64;
            let mut flipped = false;
            let outcome = (|| -> Result<()> {
                // Persist the phase before the pointer flip so a crash midway is
                // resumed on the next open instead of leaving stale aliases.
                mark_publication(conn, &namespace, &source_key, generation)?;
                // The flip is one statement on this source's pointer row: the
                // active pointer moves to `generation` and the previous
                // generation's rows stay as history. Another source's pointer
                // is untouched. The pair (active, previous) is read and written
                // in the same turn, so the rollback target is exact.
                let read_active = format!(
                    "MATCH (g:IngestGeneration) WHERE g.id = '{pointer_id}' RETURN g.active_generation, g.previous_generation, g.namespace, g.source_key"
                );
                if let Some(row) = conn.query(&read_active)?.next().map(|r| r.row_result()).transpose()? {
                    let parse = |cell: Option<&lbug::Value>| {
                        cell.map(|value| format!("{value}").parse::<i64>().unwrap_or(0).max(0) as u64)
                            .unwrap_or(0)
                    };
                    previous = parse(row.first());
                    prior_previous = parse(row.get(1));
                    let stored_ns = row.get(2).map(|v| format!("{v}")).unwrap_or_default();
                    let stored_sk = row.get(3).map(|v| format!("{v}")).unwrap_or_default();
                    // A lookalike `(namespace, source_key)` derives the same pointer
                    // id. The unconditional method may replace its own generation,
                    // but it must never take over a different owner's row.
                    if !stored_ns.is_empty() && (stored_ns != namespace || stored_sk != source_key) {
                        anyhow::bail!(
                            "lease provenance mismatch: '{namespace}'/'{source_key}' cannot publish over pointer owned by '{stored_ns}'/'{stored_sk}'"
                        );
                    }
                }
                let write = format!(
                    "MERGE (g:IngestGeneration {{id: '{pointer_id}'}}) ON CREATE SET g.namespace = '{safe_ns}', g.source_key = '{safe_sk}', g.counter = 0, g.active_generation = {generation}, g.previous_generation = {previous}, g.relink_pending = true, g.stage_lease_id = '{safe_lease}', g.publication_version = 1 ON MATCH SET g.active_generation = {generation}, g.previous_generation = {previous}, g.relink_pending = true, g.stage_lease_id = '{safe_lease}', g.publication_version = coalesce(g.publication_version, 0) + 1"
                );
                conn.query(&write)?;
                flipped = true;

                // Archive only unprotected bare rows, repoint the canonical
                // alias at the published scoped row, and clear this
                // generation's marker. The whole sequence is replayable from
                // the persisted phase above.
                reconcile_publication_journaled(
                    conn,
                    &namespace,
                    &source_key,
                    generation,
                    Some(&mut journal),
                )?;
                clear_publication_marker(conn, &namespace, &source_key, generation)?;
                Ok(())
            })();

            if let Err(original) = outcome {
                // Roll back the rows and aliases this attempt touched FIRST.
                // A failed journal rollback must not move the pointer or remove
                // the marker: the store is left in a state startup recovery can
                // complete forward from, and it reports both failures (#M1).
                if let Err(rollback_error) = journal.rollback(conn) {
                    return Err(anyhow::anyhow!(
                        "{original}; publication rollback failed and the reconciling marker \
                         and pointer were left for startup recovery: {rollback_error}"
                    ));
                }
                if !flipped {
                    // The pointer never moved, so nothing durable needs undoing;
                    // the only residue is the phase marker. If even that cannot
                    // be removed, report it and let recovery publish forward —
                    // the rows are intact, so that is safe.
                    if let Err(clear_error) =
                        clear_publication_marker(conn, &namespace, &source_key, generation)
                    {
                        return Err(anyhow::anyhow!(
                            "{original}; publication never repointed generation {generation} \
                             but its marker could not be cleared: {clear_error}"
                        ));
                    }
                    return Err(original);
                }
                // The durable commit point for the rollback: `rolled_back` and
                // the pointer restore are ONE statement, so a crash or failure
                // can never leave a restored `rolled_back` marker with a pointer
                // still on the failed generation (#M1, closes F1).
                let marker_id = escape_ladybug_string(&publication_marker_id(
                    &namespace,
                    &source_key,
                    generation,
                ));
                let restore = format!(
                    "MATCH (p:{PUBLICATION_STATE_TABLE} {{id: '{marker_id}'}}), \
                     (g:IngestGeneration {{id: '{pointer_id}'}}) \
                     WHERE g.active_generation = {generation} \
                     SET p.phase = 'rolled_back', \
                     g.active_generation = {previous}, g.previous_generation = {prior_previous}, \
                     g.publication_version = coalesce(g.publication_version, 0) + 1 \
                     RETURN g.active_generation"
                );
                let restored = if fault_injected!(AtomicRollbackCommit) {
                    Err(anyhow::anyhow!(
                        "injected atomic rollback commit failure for generation {generation}"
                    ))
                } else {
                    conn.query(&restore)
                        .map_err(anyhow::Error::from)
                        .and_then(|mut rows| {
                            if rows.next().map(|r| r.row_result()).transpose()?.is_some() {
                                Ok(())
                            } else {
                                Err(anyhow::anyhow!(
                                    "atomic publication rollback updated no row: the pointer \
                                     for {pointer_id} no longer named generation {generation}"
                                ))
                            }
                        })
                };
                if let Err(commit_error) = restored {
                    // The pointer (guarded by `active_generation`) and the
                    // marker are untouched, so the `reconciling` phase survives
                    // and recovery reconciles this generation forward.
                    return Err(anyhow::anyhow!(
                        "{original}; publication rollback could not persist its rolled_back \
                         phase: {commit_error}"
                    ));
                }
                // Only a committed rollback may clear the marker. If this fails
                // the `rolled_back` marker stays, which recovery only uses to
                // clean up — never to reconcile or advance this generation.
                if fault_injected!(MarkerClearAfterRollback) {
                    return Err(anyhow::anyhow!(
                        "{original}; publication rolled back to generation {previous} but its \
                         marker could not be cleared: injected marker clear failure"
                    ));
                }
                if let Err(clear_error) =
                    clear_publication_marker(conn, &namespace, &source_key, generation)
                {
                    return Err(anyhow::anyhow!(
                        "{original}; publication rolled back to generation {previous} but its \
                         marker could not be cleared: {clear_error}"
                    ));
                }
                return Err(original);
            }
            Ok(())
            },
        )
        .await?;
        self.invalidate_legacy_aliases();
        self.refresh_lexical_after_pointer_change(&refresh_ns).await;
        // Crash-fixture barrier: publication is complete, including the
        // lexical refresh.
        #[cfg(test)]
        publication_phase_barrier("postcommit", generation);
        Ok(())
    }

    async fn supports_atomic_publication(&self) -> bool {
        true
    }

    async fn publish_generation_cas(
        &self,
        namespace: &str,
        source_key: &str,
        expected: u64,
        target: u64,
        pending: bool,
    ) -> Result<Option<u64>> {
        let published = self
            .publish_generation_cas_versioned(namespace, source_key, expected, 0, target, pending)
            .await?;
        Ok(published.map(|(displaced, _)| displaced))
    }

    async fn publish_generation_cas_versioned(
        &self,
        namespace: &str,
        source_key: &str,
        expected: u64,
        expected_version: u64,
        target: u64,
        pending: bool,
    ) -> Result<Option<(u64, u64)>> {
        reject_quarantine_namespace(namespace, "publishing a generation")?;
        reject_embedded_namespace(namespace, "publishing a generation")?;
        #[cfg(test)]
        publication_phase_barrier("staged", target);
        let namespace = namespace.to_string();
        let source_key = source_key.to_string();
        let refresh_ns = namespace.clone();
        let safe_ns = escape_ladybug_string(&namespace);
        let safe_sk = escape_ladybug_string(&source_key);
        let pointer_id = escape_ladybug_string(&crate::parser::ingest::generation_key(
            &namespace,
            &source_key,
        ));
        let lease = if pending {
            escape_ladybug_string(&crate::parser::generation::stage_lease_id(
                &namespace,
                &source_key,
                target,
            ))
        } else {
            String::new()
        };
        // For an existing pointer the comparison and the flip are ONE
        // conditional write: a second process cannot slip a publication
        // between the read and the write, and the WHERE binds the row to its
        // stored owner so colliding key pairs cannot overwrite each other.
        // A rollback binds to the stamp its own publish returned. Without this
        // guard a delayed rollback can satisfy a restored generation number
        // after a later publication moved the pointer away and back (ABA).
        let version_guard = if expected_version == 0 {
            String::new()
        } else {
            format!(" AND coalesce(g.publication_version, 0) = {expected_version}")
        };
        let conditional = format!(
            "MATCH (g:IngestGeneration {{id: '{pointer_id}'}}) WHERE g.namespace = '{safe_ns}' AND g.source_key = '{safe_sk}' AND g.active_generation = {expected}{version_guard} SET g.active_generation = {target}, g.previous_generation = {expected}, g.relink_pending = {pending}, g.stage_lease_id = '{lease}', g.publication_version = coalesce(g.publication_version, 0) + 1 RETURN g.active_generation AS active, g.publication_version AS version"
        );
        // A first publish has no row to compare against. MERGE creates one
        // only while it is still absent; ON MATCH deliberately does nothing,
        // so a concurrent creator's tree is never overwritten.
        let create = format!(
            "MERGE (g:IngestGeneration {{id: '{pointer_id}'}}) ON CREATE SET g.namespace = '{safe_ns}', g.source_key = '{safe_sk}', g.counter = 0, g.active_generation = {target}, g.previous_generation = 0, g.relink_pending = {pending}, g.stage_lease_id = '{lease}', g.publication_version = 1 RETURN g.active_generation AS active, g.namespace AS owner_ns, g.source_key AS owner_sk, g.relink_pending AS pending, g.publication_version AS version"
        );
        let clear_staging = format!(
            "MATCH (s:StagingGeneration) WHERE s.namespace = '{safe_ns}' AND s.source_key = '{safe_sk}' AND s.generation = {target} DELETE s"
        );
        let displaced = self
            .write_with_deadline("conditionally publishing a generation", move |conn| {
                // Crash barriers live on the CAS path too: it is the path
                // production ingest uses, so the fixture must exercise it.
                #[cfg(test)]
                publication_phase_barrier("precommit", target);
                if let Some(row) = conn.query(&conditional)?.next().map(|r| r.row_result()).transpose()? {
                    let version = publication_version_of(&row[1]);
                    conn.query(&clear_staging)?;
                    return Ok(Some((expected, version)));
                }
                if expected != 0 {
                    // Either a newer publication landed first or a lookalike
                    // owner holds the row. Neither may be replaced by a stale
                    // publish, so no further write is attempted here.
                    return Ok(None);
                }
                let Some(row) = conn.query(&create)?.next().map(|r| r.row_result()).transpose()? else {
                    return Ok(None);
                };
                let stored_ns = format!("{}", row[1]);
                let stored_sk = format!("{}", row[2]);
                if stored_ns != namespace || stored_sk != source_key {
                    anyhow::bail!(
                        "lease provenance mismatch: '{namespace}'/'{source_key}' cannot publish over pointer owned by '{stored_ns}'/'{stored_sk}'"
                    );
                }
                let active = format!("{}", row[0]).parse::<i64>().unwrap_or(0).max(0) as u64;
                let marked = format!("{}", row[3]).eq_ignore_ascii_case("true");
                if active != target || marked != pending {
                    return Ok(None);
                }
                let version = publication_version_of(&row[4]);
                conn.query(&clear_staging)?;
                Ok(Some((0, version)))
            })
            .await?;
        if displaced.is_some() {
            #[cfg(test)]
            publication_phase_barrier("after-flip", target);
            self.refresh_lexical_after_pointer_change(&refresh_ns).await;
            #[cfg(test)]
            publication_phase_barrier("postcommit", target);
        }
        Ok(displaced)
    }

    async fn relink_committed_for(
        &self,
        namespace: &str,
        source_key: &str,
        generation: u64,
    ) -> Result<bool> {
        let pointer_id = escape_ladybug_string(&crate::parser::ingest::generation_key(
            namespace, source_key,
        ));
        let namespace = namespace.to_string();
        let source_key = source_key.to_string();
        // A relink that timed out may still own the writer turn in its blocking
        // worker. An unbounded read here would hang the ingest behind it, so
        // the status probe shares the write deadline and reports an error when
        // the answer cannot be obtained.
        bounded(
            "checking whether a relink committed",
            write_timeout(),
            true,
            self.with_conn(move |conn| {
                let read = format!(
                    "MATCH (g:IngestGeneration) WHERE g.id = '{pointer_id}' RETURN g.relink_pending, g.stage_lease_id, g.namespace, g.source_key"
                );
                let Some(row) = conn.query(&read)?.next().map(|r| r.row_result()).transpose()? else {
                    return Ok(false);
                };
                if format!("{}", row[2]) != namespace || format!("{}", row[3]) != source_key {
                    anyhow::bail!(
                        "lease provenance mismatch: '{namespace}'/'{source_key}' cannot read the relink status of a pointer owned by '{}'/'{}'",
                        row[2],
                        row[3]
                    );
                }
                if format!("{}", row[0]).eq_ignore_ascii_case("true") {
                    return Ok(false);
                }
                // A pre-lease pointer carries NULL in the added column; its
                // owner columns are the only provenance it has.
                if matches!(row[1], lbug::Value::Null(_)) {
                    return Ok(false);
                }
                let expected = crate::parser::generation::stage_lease_id(
                    &namespace, &source_key, generation,
                );
                Ok(format!("{}", row[1]) == expected)
            }),
        )
        .await
    }

    async fn recover_pending_relink(&self, namespace: &str, source_key: &str) -> Result<usize> {
        reject_quarantine_namespace(namespace, "recovering a pending relink")?;
        reject_embedded_namespace(namespace, "recovering a pending relink")?;
        let namespace = namespace.to_string();
        let source_key = source_key.to_string();
        let pointer_id = escape_ladybug_string(&crate::parser::ingest::generation_key(
            &namespace,
            &source_key,
        ));
        let read_ns = namespace.clone();
        let read_sk = source_key.clone();
        let pending = self
            .with_conn(move |conn| {
                let read = format!(
                    "MATCH (g:IngestGeneration) WHERE g.id = '{pointer_id}' RETURN g.relink_pending, g.stage_lease_id, g.active_generation, g.namespace, g.source_key"
                );
                let Some(row) = conn.query(&read)?.next().map(|r| r.row_result()).transpose()? else {
                    return Ok(false);
                };
                // An added lease column reads as NULL on rows created before
                // it existed; that is the same legacy case as an empty lease.
                let stored_lease = if matches!(row[1], lbug::Value::Null(_)) {
                    String::new()
                } else {
                    format!("{}", row[1])
                };
                let stored_ns = format!("{}", row[3]);
                let stored_sk = format!("{}", row[4]);
                // Validate the owner on EVERY use, not just when the marker is
                // pending. A lookalike pair shares the pointer key and would
                // otherwise publish over the real owner's tree as soon as a
                // relink happened to leave the marker clear.
                if stored_ns.is_empty() && stored_sk.is_empty() && stored_lease.is_empty() {
                    // A pre-lease, unattributed pointer has no work to recover.
                    return Ok(false);
                }
                if stored_ns != read_ns || stored_sk != read_sk {
                    anyhow::bail!(
                        "lease provenance mismatch: '{read_ns}'/'{read_sk}' cannot recover a pending relink owned by '{stored_ns}'/'{stored_sk}'"
                    );
                }
                // A clear marker means the last relink completed. An older
                // writer may have published a new generation without touching
                // the lease column; with matching owner columns that row is
                // compatible and has no pending work to replay.
                if !format!("{}", row[0]).eq_ignore_ascii_case("true") {
                    return Ok(false);
                }
                if stored_lease.is_empty() {
                    // A pre-lease pointer: owner columns are its provenance.
                    return Ok(true);
                }
                let active = format!("{}", row[2]).parse::<i64>().unwrap_or(0).max(0) as u64;
                let expected = crate::parser::generation::stage_lease_id(
                    &read_ns, &read_sk, active,
                );
                if stored_lease != expected {
                    anyhow::bail!(
                        "lease provenance mismatch: stage lease does not belong to the active generation for '{read_ns}'/'{read_sk}'"
                    );
                }
                Ok(true)
            })
            .await?;
        if !pending {
            return Ok(0);
        }
        // A crash after publication but before relinking leaves the marker set.
        // Replay the declarations against the now-active generation before any
        // new ingest stages rows over them.
        self.relink_edges(&namespace, &source_key).await
    }

    async fn abort_generation(
        &self,
        namespace: &str,
        source_key: &str,
        generation: u64,
    ) -> Result<()> {
        reject_quarantine_namespace(namespace, "aborting a generation")?;
        reject_embedded_namespace(namespace, "aborting a generation")?;
        let namespace = namespace.to_string();
        let refresh_ns = namespace.clone();
        let source_key = source_key.to_string();
        let safe_ns_for_estimate = escape_ladybug_string(&namespace);
        let prefix = crate::parser::ingest::generation_scoped_id(&namespace, generation, "");
        let safe_prefix = escape_ladybug_string(&prefix);
        let predicate =
            format!("m.namespace = '{safe_ns_for_estimate}' AND m.id STARTS WITH '{safe_prefix}'");
        let (rows, edges) = self.count_delete_targets(&predicate).await?;
        let incoming = estimate_bulk_delete_bytes(&[&namespace, &prefix], rows, edges);
        self.write_with_deadline_recovery("aborting a staging generation", incoming, move |conn| {
            // A publication marker means the durable state of this generation

            // is owned by recovery: its rows may be half-reconciled and a
            // failed rollback may already have left a `reconciling` phase for
            // startup to finish forward. Deleting rows or clearing the marker
            // here would strand that recovery, so refuse and change nothing
            // (#M1).
            if publication_marker_exists(conn, &namespace, &source_key, generation)? {
                anyhow::bail!(
                    "refusing to abort generation {generation} of source {source_key} in \
                     namespace {namespace}: a publication marker owns its state and startup \
                     recovery must finish it"
                );
            }
            let pointer_id = escape_ladybug_string(&crate::parser::ingest::generation_key(
                &namespace,
                &source_key,
            ));
            // Defensive: if this source's pointer somehow already names the
            // aborted generation (abort is normally pre-publish), restore the
            // generation it replaced instead of hardcoding zero — a failed
            // publication flips the pointer first, and dropping back to zero
            // would hide the previous generation (#1). This runs BEFORE any row
            // is deleted: a pointer restore that fails must not leave an empty
            // generation active (#M1).
            if fault_injected!(AbortPointerRestore) {
                anyhow::bail!(
                    "injected pointer restore failure while aborting generation {generation}; \
                     no row was deleted"
                );
            }
            let clear = format!(
                "MATCH (g:IngestGeneration) WHERE g.id = '{pointer_id}' AND g.active_generation = {generation} SET g.active_generation = COALESCE(g.previous_generation, 0), g.publication_version = coalesce(g.publication_version, 0) + 1"
            );
            conn.query(&clear)?;

            // Durable closure BEFORE discarding the staging evidence (#12).
            //
            // `write_with_deadline` runs each statement in its own committed
            // turn, so this ordering is what makes the abort recoverable: a
            // failure here leaves the marker and every staged row intact (a
            // fresh marker keeps a retried scoped write on its own id), while a
            // success means `generation_is_closed` durably sees
            // `counter >= generation` even if the deletes below then fail.
            //
            // An aborted generation must stay closed even when
            // `begin_generation` never wrote the namespace counter row (a
            // store whose generation was allocated by an older binary). Record
            // the allocation high-water mark so a later qualified write cannot
            // resolve through a legacy alias onto the live bare row (#12).
            if fault_injected!(AbortCounterRecord) {
                anyhow::bail!(
                    "injected counter record failure while aborting generation {generation}; \
                     staging marker preserved"
                );
            }
            let safe_counter_ns = escape_ladybug_string(&namespace);
            let counter_query = format!(
                "MATCH (g:IngestGeneration) WHERE g.id = '{safe_counter_ns}' RETURN g.counter"
            );
            let current_counter = conn
                .query(&counter_query)?
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| format!("{}", row[0]).parse::<i64>().ok())
                .unwrap_or(0);
            if current_counter < generation as i64 {
                let record = format!(
                    "MERGE (g:IngestGeneration {{id: '{safe_counter_ns}'}}) \
                     ON CREATE SET g.namespace = '{safe_counter_ns}', g.source_key = '', \
                     g.counter = {generation}, g.active_generation = 0 \
                     ON MATCH SET g.counter = {generation}"
                );
                conn.query(&record)?;
            }

            // A staged node's id is `ns::<generation>::<path>`, so every row of
            // this generation shares the prefix. The namespace predicate keeps
            // a foreign row whose id happens to start with that prefix (a
            // namespace containing the separator, a corrupt import) out of the
            // delete. The previous generation is untouched.
            let prefix = crate::parser::ingest::generation_scoped_id(&namespace, generation, "");
            let query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id STARTS WITH '{}' DETACH DELETE m",
                escape_ladybug_string(&namespace),
                escape_ladybug_string(&prefix)
            );
            conn.query(&query)?;


            // Remove this generation's staging row (and only that one), so
            // retention is free to prune the discarded rows. This is the last
            // step: the marker is the recovery handle a failed abort needs.
            let clear_staging = format!(
                "MATCH (s:StagingGeneration) WHERE s.namespace = '{}' AND s.source_key = '{}' AND s.generation = {} DELETE s",
                escape_ladybug_string(&namespace),
                escape_ladybug_string(&source_key),
                generation
            );
            conn.query(&clear_staging)?;

            Ok(())
        })
        .await?;
        self.refresh_lexical_after_pointer_change(&refresh_ns).await;
        Ok(())
    }

    async fn active_generation(&self, namespace: &str, source_key: &str) -> Result<u64> {
        // `#8`: quarantine has no ingest pointers.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(0);
        }
        let namespace = namespace.to_string();
        let source_key = source_key.to_string();
        self.with_conn(move |conn| Ok(active_generation_of_source(conn, &namespace, &source_key)))
            .await
    }

    async fn active_generations(&self, namespace: &str) -> Result<std::collections::HashSet<u64>> {
        self.active_generations_public(namespace).await
    }

    async fn active_generation_snapshot(&self, namespace: &str) -> Result<Vec<(String, u64, u64)>> {
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        let namespace = namespace.to_string();
        self.read_with_turn_within(
            "reading active generation snapshot",
            READ_TURN_BUDGET,
            move |conn| active_generation_snapshot_of(conn, &namespace),
        )
        .await
    }

    async fn generation_nodes(&self, namespace: &str, generation: u64) -> Result<Vec<String>> {
        // `#8`: quarantine has no generations.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        let namespace = namespace.to_string();
        self.with_conn(move |conn| {
            let prefix = crate::parser::ingest::generation_scoped_id(&namespace, generation, "");
            let query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id STARTS WITH '{}' RETURN m.id",
                escape_ladybug_string(&namespace),
                escape_ladybug_string(&prefix)
            );
            let rows = conn.query(&query)?;
            let mut ids = Vec::new();
            for row in rows {
                let row = row.row_result()?;
                ids.push(format!("{}", row[0]));
            }
            Ok(ids)
        })
        .await
    }

    /// One generation's rows, narrowed by id prefix in the engine and reduced
    /// to what ingest reads. Same reachability rule as `list` (a row of a
    /// superseded generation or another namespace is skipped), but the row's
    /// content is never fetched and its metadata is parsed, summarised and
    /// dropped one row at a time. Separate from `list_rows` on purpose: that
    /// one backs `list` and `list_pinned` and must keep returning full rows.
    async fn generation_summary(
        &self,
        namespace: &str,
        generation: u64,
    ) -> Result<Vec<crate::traits::GenerationRow>> {
        // `#8`: quarantine has no generations.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        let namespace = namespace.to_string();
        self.with_conn(move |conn| {
            let active = ActiveGenerations::read_checked(conn, &namespace)?;
            let prefix = crate::parser::ingest::generation_scoped_id(&namespace, generation, "");
            let query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id STARTS WITH '{}' RETURN m.id, m.memory_type, m.location, m.metadata",
                escape_ladybug_string(&namespace),
                escape_ladybug_string(&prefix)
            );
            let result = conn.query(&query)?;
            let mut out = Vec::new();
            for row in result {
                let row = row.row_result()?;
                let id: String = format!("{}", row[0]);
                let memory_type: String = format!("{}", row[1]);
                let location: String = format!("{}", row[2]);
                let metadata_str: String = format!("{}", row[3]);
                // The same warning `list` gives for a row whose metadata does not
                // parse; the row is then read as having none.
                let metadata: Value = parse_metadata_or_warn(&metadata_str, "metadata");
                if !active.reaches(&id, &namespace, &memory_type, &metadata) {
                    continue;
                }
                out.push(crate::traits::GenerationRow::from_parts(id, memory_type, location, &metadata));
            }
            Ok(out)
        })
        .await
    }

    async fn list(
        &self,
        namespace: &str,
        user_id: Option<&str>,
        memory_type: Option<&str>,
    ) -> Result<Vec<SearchResult>> {
        self.list_rows(namespace, user_id, memory_type, None).await
    }

    async fn list_pinned(&self, namespace: &str) -> Result<Vec<SearchResult>> {
        self.list_rows(namespace, None, None, Some("pinned")).await
    }

    async fn list_metadata_containing(
        &self,
        namespace: &str,
        needle: &str,
    ) -> Result<Vec<SearchResult>> {
        self.list_rows(namespace, None, None, Some(needle)).await
    }

    async fn list_marked_registry_rows(
        &self,
        namespace: &str,
        limit: usize,
    ) -> Result<Vec<SearchResult>> {
        let namespace = namespace.to_string();
        let lim = limit.saturating_add(1).max(2) as i64;
        self.with_conn(move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);
            let query = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.metadata CONTAINS '\"domain_registry\"' RETURN m.id, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata ORDER BY m.id LIMIT {lim}"
            );
            let rows = conn.query(&query).map_err(|e| anyhow::anyhow!("{e}"))?;
            let mut out = Vec::new();
            for row in rows {
                let r = row.row_result().map_err(|e| anyhow::anyhow!("{e}"))?;
                let id = r.first().map(|v| format!("{v}")).unwrap_or_default();
                let payload = memory_payload_from_row(&r[1..]);
                out.push(crate::traits::SearchResult {
                    id,
                    score: 0.0,
                    payload,
                    evidence: None,
                });
            }
            Ok(out)
        })
        .await
    }

    /// F0342 (#746): two bounded queries instead of listing the namespace.
    /// The target row is fetched by id (so its presence is decided without a
    /// scan), then at most `limit` other task rows, ordered by id so the
    /// candidate set is deterministic. Candidates only: `related_rulings`
    /// still filters retirement, archive and relevance in Rust.
    async fn list_task_row_candidates(
        &self,
        namespace: &str,
        keep_id: &str,
        limit: usize,
    ) -> Result<Vec<SearchResult>> {
        let namespace = namespace.to_string();
        let keep_id = keep_id.to_string();
        let lim = limit.max(1) as i64;
        self.with_conn(move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);
            let safe_keep = escape_ladybug_string(&keep_id);
            let select = "m.id, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata";
            let queries = [
                format!(
                    "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.memory_type = 'task' AND m.id = '{safe_keep}' RETURN {select} LIMIT 1"
                ),
                format!(
                    "MATCH (m:Memory) WHERE m.namespace = '{safe_ns}' AND m.memory_type = 'task' AND m.id <> '{safe_keep}' RETURN {select} ORDER BY m.id LIMIT {lim}"
                ),
            ];
            let mut out = Vec::new();
            for query in queries {
                let rows = conn.query(&query).map_err(|e| anyhow::anyhow!("{e}"))?;
                for row in rows {
                    let r = row.row_result().map_err(|e| anyhow::anyhow!("{e}"))?;
                    let id = r.first().map(|v| format!("{v}")).unwrap_or_default();
                    let payload = memory_payload_from_row(&r[1..]);
                    out.push(crate::traits::SearchResult {
                        id,
                        score: 0.0,
                        payload,
                        evidence: None,
                    });
                }
            }
            Ok(out)
        })
        .await
    }

    /// One query, at most one row back. Metadata is stored as the
    /// `serde_json` text of the row's metadata, which writes object keys
    /// unescaped, so a key's name is a substring of that text; `list_pinned`
    /// relies on the same property.
    #[cfg(test)]
    async fn any_metadata_contains(
        &self,
        namespaces: &[&str],
        memory_types: &[&str],
        needle: &str,
    ) -> Result<Option<bool>> {
        if namespaces.is_empty() || memory_types.is_empty() {
            return Ok(Some(false));
        }
        let quoted = |values: &[&str]| {
            values
                .iter()
                .map(|v| format!("'{}'", escape_ladybug_string(v)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let query = format!(
            "MATCH (m:Memory) WHERE m.namespace IN [{}] AND m.memory_type IN [{}] AND m.metadata CONTAINS '{}' RETURN m.id LIMIT 1",
            quoted(namespaces),
            quoted(memory_types),
            escape_ladybug_string(needle)
        );
        self.with_conn(move |conn| {
            let mut rows = conn.query(&query)?;
            Ok(Some(
                rows.next().map(|r| r.row_result()).transpose()?.is_some(),
            ))
        })
        .await
    }

    async fn list_excluding_types(
        &self,
        namespace: &str,
        exclude: &[&str],
        unless_metadata_mentions: &[&str],
    ) -> Result<Vec<SearchResult>> {
        if exclude.is_empty() {
            return self.list_rows_where(namespace, Vec::new()).await;
        }
        let types = exclude
            .iter()
            .map(|t| format!("'{}'", escape_ladybug_string(t)))
            .collect::<Vec<_>>()
            .join(", ");
        // A NULL type would make the NOT itself NULL and drop the row, where
        // the in-memory default keeps it.
        let mut keep = vec![format!(
            "m.memory_type IS NULL OR NOT (m.memory_type IN [{}])",
            types
        )];
        for needle in unless_metadata_mentions {
            keep.push(format!(
                "m.metadata CONTAINS '{}'",
                escape_ladybug_string(needle)
            ));
        }
        // One scan with one predicate, so the rows keep the relative order the
        // unfiltered list would give them.
        self.list_rows_where(namespace, vec![format!("({})", keep.join(" OR "))])
            .await
    }

    async fn list_unqualified_ingested(&self, namespace: &str) -> Result<Vec<SearchResult>> {
        let prefix = crate::parser::ingest::qualified_id(namespace, "");
        self.list_rows_where(
            namespace,
            vec![
                "m.user_id = 'auto-ingestor'".to_string(),
                format!(
                    "NOT (m.id STARTS WITH '{}')",
                    escape_ladybug_string(&prefix)
                ),
            ],
        )
        .await
    }

    async fn get(&self, namespace: &str, id: &str) -> Result<Option<(Vec<f32>, MemoryPayload)>> {
        self.get_row(namespace, id, false).await
    }

    async fn get_many(
        &self,
        namespaces: &[&str],
        ids: &[String],
    ) -> Result<Vec<(String, MemoryPayload)>> {
        // The reserved `__neurostrata_migration_quarantine_408_b76e9591`
        // namespace is not bulk-readable by ordinary callers.
        let namespaces: Vec<&str> = namespaces
            .iter()
            .copied()
            .filter(|namespace| *namespace != QUARANTINE_NAMESPACE)
            .collect();
        if namespaces.is_empty() || ids.is_empty() {
            return Ok(Vec::new());
        }
        let quoted = |items: Vec<&str>| {
            items
                .iter()
                .map(|s| format!("'{}'", escape_ladybug_string(s)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        // Include both the requested qualified ids and their legacy bare
        // identities so a caller reading by qualified id sees the row its
        // qualified upsert actually wrote.
        let mut lookup_ids = ids.to_vec();
        // Keep the caller's qualified id as the identity of the result: a
        // qualified request resolved onto a legacy bare row must still come
        // back under the id the caller asked for, or task cleanup cannot
        // correlate the row with its task-block entry.
        let mut requested_for: HashMap<String, String> = HashMap::new();
        for id in ids {
            for namespace in &namespaces {
                match self.resolve_legacy_alias(namespace, id).await {
                    Ok(Some(aliased)) if aliased != *id => {
                        requested_for.insert(aliased.clone(), id.clone());
                        lookup_ids.push(aliased);
                    }
                    Ok(_) => {}
                    Err(error) => tracing::warn!("legacy alias lookup failed in get_many: {error}"),
                }
            }
        }
        let mut seen = HashSet::new();
        lookup_ids.retain(|id| seen.insert(id.clone()));
        let query = format!(
            "MATCH (m:Memory) WHERE m.namespace IN [{}] AND m.id IN [{}] RETURN m.id, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata",
            quoted(namespaces),
            quoted(lookup_ids.iter().map(String::as_str).collect()),
        );
        self.with_conn(move |conn| {
            let mut out = Vec::new();
            for row in conn.query(&query)? {
                let row = row.row_result()?;
                let metadata_str = format!("{}", row[7]);
                let metadata = parse_metadata_or_warn(&metadata_str, "metadata");
                let stored_id = format!("{}", row[0]);
                let returned_id = requested_for.get(&stored_id).cloned().unwrap_or(stored_id);
                out.push((
                    returned_id,
                    MemoryPayload {
                        content: format!("{}", row[1]),
                        user_id: format!("{}", row[2]),
                        memory_type: format!("{}", row[3]),
                        agent_name: Some(format!("{}", row[4])),
                        location: format!("{}", row[5]),
                        location_lines: format!("{}", row[6]),
                        metadata,
                    },
                ));
            }
            Ok(out)
        })
        .await
    }

    async fn list_namespaces(&self) -> Result<Vec<String>> {
        self.with_conn(move |conn| {
            let query = "MATCH (m:Memory) RETURN DISTINCT m.namespace AS ns;";
            let result = conn.query(query)?;

            let mut namespaces = Vec::new();
            for row in result {
                let row = row.row_result()?;
                if let lbug::Value::String(ns) = row[0].clone() {
                    // Reserved migration namespace: never advertised to
                    // ordinary callers as a tenant namespace.
                    if ns != QUARANTINE_NAMESPACE {
                        namespaces.push(ns);
                    }
                }
            }

            Ok(namespaces)
        })
        .await
    }

    async fn export_graph(
        &self,
        include_retired: bool,
        include_archived: bool,
        project_contexts: &std::collections::HashMap<String, std::path::PathBuf>,
        anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
    ) -> Result<serde_json::Value> {
        let project_contexts = project_contexts.clone();
        let anchor_override = anchor_override.cloned();
        self.with_conn(move |conn| {
            let now = chrono::Utc::now().timestamp();

            // 1. Fetch all nodes. Generation-scoped nodes from a superseded
            //    generation are dropped against the live `(namespace, gen)`
            //    set read once below, matching `list`'s superseded filter.
            let mut nodes = Vec::new();
            let mut retired_ids = std::collections::HashSet::new();
            // Every id actually pushed into `nodes`: edges must never dangle
            // toward an unexported, superseded, archived or conflicting row.
            let mut exported_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
            let active_gens = all_active_generations(conn);
            let query_nodes = "MATCH (n:Memory) RETURN n.id, n.namespace, n.memory_type, n.content, n.location, n.metadata;";
            let result_nodes = conn.query(query_nodes)?;

            for row in result_nodes {
                let row = row.row_result()?;
                let id = if let lbug::Value::String(s) = &row[0] { s.clone() } else { continue };
                let namespace = if let lbug::Value::String(s) = &row[1] { s.clone() } else { "global".to_string() };
                // Recovery-only rows are never exported: their owner could not
                // be established, so exposing them as tenant graph data is
                // wrong even when `include_archived` is requested.
                if namespace == QUARANTINE_NAMESPACE {
                    continue;
                }
                let memory_type = if let lbug::Value::String(s) = &row[2] { s.clone() } else { "unknown".to_string() };
                let content = if let lbug::Value::String(s) = &row[3] { s.clone() } else { "".to_string() };
                let location = if let lbug::Value::String(s) = &row[4] { s.clone() } else { "".to_string() };

                // A generation-scoped node whose `(namespace, generation)` is not
                // live was superseded: excluded from the export and its edges
                // dropped below (via `retired_ids`), exactly as `list` does.
                if let Some((_, gen, _)) = crate::parser::ingest::split_scoped_id(&id) {
                    if !active_gens.contains(&(namespace.clone(), gen)) {
                        retired_ids.insert(id.clone());
                        continue;
                    }
                }

                let mut absolute_path = "".to_string();
                let mut domain = None;
                let mut retired = false;
                let mut full_metadata = serde_json::json!({});
                let mut superseded_by = serde_json::Value::Null;

                if let lbug::Value::String(metadata_str) = &row[5] {
                    if let Ok(metadata_val) = serde_json::from_str::<serde_json::Value>(metadata_str) {
                        retired = is_retired_at(&metadata_val, now);
                        if let Some(abs_path) = metadata_val.get("absolute_path").and_then(|v| v.as_str()) {
                            absolute_path = abs_path.to_string();
                        }
                        if let Some(d) = metadata_val.get("domain").and_then(|v| v.as_str()) {
                            domain = Some(d.to_string());
                        }
                        superseded_by = metadata_val.get("superseded_by").cloned().unwrap_or(serde_json::Value::Null);
                        full_metadata = metadata_val;
                    }
                }

                // Track retired ids so edges can be filtered below.
                if retired {
                    retired_ids.insert(id.clone());
                }

                absolute_path = crate::source_context::export_absolute_path(
                    &location,
                    &absolute_path,
                    &full_metadata,
                    &project_contexts,
                    anchor_override.as_ref(),
                );

                if !include_retired && retired {
                    continue;
                }
                // The tombstone filter mirrors the read surfaces: by default
                // an archived row stays out of the export, with the same
                // escape hatch the operator gets in search/snapshot. Edges
                // incident on an excluded node are dropped below.
                let archived = full_metadata
                    .get("archived")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !include_archived && archived {
                    retired_ids.insert(id.clone());
                    continue;
                }
                // Conflicting mesh rows are suppressed from the effective view
                // (spec §"Concurrent merge policy"): the same shared helper the
                // search/snapshot read paths ask, so the three surfaces can
                // never disagree. No escape hatch — an unresolved conflict is
                // never served until it is resolved.
                if crate::synaptic_mesh::conflict::is_conflicting_metadata(&full_metadata) {
                    retired_ids.insert(id.clone());
                    continue;
                }

                exported_ids.insert(id.clone());
                nodes.push(serde_json::json!({
                    "id": id,
                    "namespace": namespace,
                    "memory_type": memory_type,
                    "content": content,
                    "location": location,
                    "absolute_path": absolute_path,
                    "domain": domain,
                    // The graph is not a text dump: the declarative anchors and
                    // the lineage marker travel with the node (guinea-pig BUG-6
                    // and BUG-7). `superseded` is the live-layer concept that
                    // search already hides by; `superseded_by` names the row
                    // that replaced it.
                    "metadata": full_metadata,
                    "superseded": retired,
                    "superseded_by": superseded_by,
                }));
            }

            // 2. Fetch all edges, filtering out any incident on a retired node
            //    in active view.
            let mut links = Vec::new();

            // RELATES_TO
            let query_relates = "MATCH (a:Memory)-[r:RELATES_TO]->(b:Memory) RETURN a.id, b.id;";
            let res_relates = conn.query(query_relates)?;
            for row in res_relates {
                let row = row.row_result()?;
                let source = if let lbug::Value::String(s) = &row[0] { s.clone() } else { continue };
                let target = if let lbug::Value::String(s) = &row[1] { s.clone() } else { continue };
                if !include_retired && (retired_ids.contains(&source) || retired_ids.contains(&target)) {
                    continue;
                }
                if !exported_ids.contains(&source) || !exported_ids.contains(&target) {
                    continue;
                }
                links.push(serde_json::json!({
                    "source": source,
                    "target": target,
                    "type": "RELATES_TO"
                }));
            }

            // CONTAINS
            let query_contains = "MATCH (a:Memory)-[r:CONTAINS]->(b:Memory) RETURN a.id, b.id;";
            let res_contains = conn.query(query_contains)?;
            for row in res_contains {
                let row = row.row_result()?;
                let source = if let lbug::Value::String(s) = &row[0] { s.clone() } else { continue };
                let target = if let lbug::Value::String(s) = &row[1] { s.clone() } else { continue };
                if !include_retired && (retired_ids.contains(&source) || retired_ids.contains(&target)) {
                    continue;
                }
                if !exported_ids.contains(&source) || !exported_ids.contains(&target) {
                    continue;
                }
                links.push(serde_json::json!({
                    "source": source,
                    "target": target,
                    "type": "CONTAINS"
                }));
            }

            // GOVERNS
            let query_governs = "MATCH (a:Memory)-[r:GOVERNS]->(b:Memory) RETURN a.id, b.id;";
            let res_governs = conn.query(query_governs)?;
            for row in res_governs {
                let row = row.row_result()?;
                let source = if let lbug::Value::String(s) = &row[0] { s.clone() } else { continue };
                let target = if let lbug::Value::String(s) = &row[1] { s.clone() } else { continue };
                if !include_retired && (retired_ids.contains(&source) || retired_ids.contains(&target)) {
                    continue;
                }
                if !exported_ids.contains(&source) || !exported_ids.contains(&target) {
                    continue;
                }
                links.push(serde_json::json!({
                    "source": source,
                    "target": target,
                    "type": "GOVERNS"
                }));
            }

            // EXTRACTED_FROM (vocabulary v10): the consolidation edge a completed
            // task left behind. Without it the export loses the very link the
            // done-funnel exists to create.
            let query_extracted = "MATCH (a:Memory)-[r:EXTRACTED_FROM]->(b:Memory) RETURN a.id, b.id;";
            let res_extracted = conn.query(query_extracted)?;
            for row in res_extracted {
                let row = row.row_result()?;
                let source = if let lbug::Value::String(s) = &row[0] { s.clone() } else { continue };
                let target = if let lbug::Value::String(s) = &row[1] { s.clone() } else { continue };
                if !include_retired && (retired_ids.contains(&source) || retired_ids.contains(&target)) {
                    continue;
                }
                if !exported_ids.contains(&source) || !exported_ids.contains(&target) {
                    continue;
                }
                links.push(serde_json::json!({
                    "source": source,
                    "target": target,
                    "type": "EXTRACTED_FROM"
                }));
            }

            // DEPENDS_ON (vocabulary v10): module dependency edges.
            let query_depends = "MATCH (a:Memory)-[r:DEPENDS_ON]->(b:Memory) RETURN a.id, b.id;";
            let res_depends = conn.query(query_depends)?;
            for row in res_depends {
                let row = row.row_result()?;
                let source = if let lbug::Value::String(s) = &row[0] { s.clone() } else { continue };
                let target = if let lbug::Value::String(s) = &row[1] { s.clone() } else { continue };
                if !include_retired && (retired_ids.contains(&source) || retired_ids.contains(&target)) {
                    continue;
                }
                if !exported_ids.contains(&source) || !exported_ids.contains(&target) {
                    continue;
                }
                links.push(serde_json::json!({
                    "source": source,
                    "target": target,
                    "type": "DEPENDS_ON"
                }));
            }

            Ok(serde_json::json!({
                "nodes": nodes,
                "links": links
            }))
        })
        .await
    }

    /// Retrieval bumps a counter, so it has to cost about what a counter costs.
    /// Routing it through get() and upsert() rewrote the entire row -- its
    /// 768-float embedding included -- and re-ran every edge MERGE, five times
    /// per search, fire and forget. Later writes queued behind that burst: a
    /// delete issued with no pause after a search took 154s where an idle one
    /// takes none (bead neurostrata-3fi.6). Touch one column instead.
    async fn increment_access_count(&self, namespace: &str, id: &str) -> Result<()> {
        reject_quarantine_namespace(namespace, "an access-count increment")?;
        reject_embedded_namespace(namespace, "an access-count increment")?;
        let namespace = namespace.to_string();
        let id = id.to_string();
        // #453: retrieval rewrites a metadata column, so this is a metered
        // write too -- it cannot bypass the store cap as maintenance.
        let metadata_len = self.metadata_len_for_estimate(&namespace, &id).await?;
        let incoming = estimate_field_row_bytes(&[&namespace, &id]).saturating_add(metadata_len);
        self.write_with_deadline_within_cap("counting a read", Some(incoming), move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);
            let safe_id = escape_ladybug_string(&id);

            let read = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' RETURN m.metadata",
                safe_ns, safe_id
            );
            let mut result = conn.query(&read)?;
            let current = match result.next() {
                Some(row) => match row.row_result() {
                    Ok(row) => format!("{}", row[0]),
                    Err(e) => return Err(e),
                },
                None => return Ok(()),
            };

            let write = format!(
                "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' SET m.metadata = '{}'",
                safe_ns,
                safe_id,
                escape_ladybug_string(&bump_access_count(&current))
            );
            conn.query(&write)?;
            Ok(())
        })
        .await
    }
}
