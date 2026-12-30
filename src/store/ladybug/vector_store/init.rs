use crate::store::ladybug::{
    Arc, CachedStoreState, LadybugStore, LegacyPrimaryKeyMigrationError, MigrationReport,
    STORE_IDENTITY_DDL, current_store_bytes_at, estimate_maintenance_wal_bytes,
    has_pending_rebuild_artifacts, legacy_primary_key_error, memory_table_ddl,
    migrate_legacy_store, migration_report_needs_retry, reconcile_empty_locked_unknown_width,
    reconcile_pristine_embedding_width, recover_interrupted_publications,
    recover_interrupted_rebuild,
};
use anyhow::Result;

impl LadybugStore {
    pub(super) async fn init_body(&self, namespace: &str) -> Result<()> {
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
                            crate::util::stderr_line(format_args!("[neurostrata:schema] edge provenance migration failed for {}.{}: {}", table, col, msg));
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
}
