use super::audit_row_identity_page;
use super::bounded;
use super::classify_row_identity;
use super::configured_embedding_descriptor_in;
use super::db_alias_key;
use super::db_supplied_path;
use super::estimate_field_row_bytes;
use super::inspect_memory_embedding_and_count;
use super::log_row_identity_audit;
use super::memory_row_count;
use super::memory_table_ddl;
use super::read_store_identity_marker;
use super::read_store_state_for_path;
use super::store_has_real_vector;
use super::write_timeout;
use super::AuditInFlight;
use super::CachedStoreState;
use super::EmbeddingIdentityRefusal;
use super::FirstWriteFlip;
use super::FirstWriteMarker;
use super::LadybugStore;
use super::LockedUnknownMigration;
use super::LockedUnknownStamp;
use super::RestartToApplyError;
use super::RowIdentityAudit;
use super::RowIdentityMismatch;
use super::RowIdentityMismatchKind;
use super::StoreIdentityAdoption;
use super::StoreIdentityMarker;
use super::VectorIdentityGate;
use super::ROW_IDENTITY_AUDIT_BUDGET;
use super::ROW_IDENTITY_AUDIT_LOG_SAMPLE;
use super::ROW_IDENTITY_AUDIT_PAGE_SIZE;
use anyhow::Result;
use std::sync::Arc;

/// Active-generation symbol ids for mention detection, keyed by namespace.
pub(super) type MentionSymbolIdCache = std::sync::Arc<
    tokio::sync::RwLock<
        std::collections::HashMap<
            String,
            (std::collections::HashSet<u64>, std::sync::Arc<Vec<String>>),
        >,
    >,
>;

impl LadybugStore {
    /// Bind (or replace) the serving descriptor after construction,
    /// for processes that build their embedder only after the store
    /// exists — the fallback CLI arms — and must
    /// call it before the first vector operation, so the store-state
    /// guard family and the data-bearing identity check key on the
    /// model that will actually produce this process's vectors.
    pub fn set_serving_descriptor(&self, descriptor: Option<crate::traits::EmbeddingDescriptor>) {
        *self
            .serving_descriptor
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = descriptor;
    }

    /// The embedding-space descriptor of the *configured* model: resolved
    /// from `embedders.json` through the same effective resolution the
    /// loader uses (`embed::configured_model_in` — the env-named entry
    /// when acceptable, otherwise the first entry), never the
    /// env-or-placeholder shortcut `store_embedding_descriptor` falls back
    /// to. The shape mirrors the descriptor of the embedder
    /// `build_embedder` would construct from the entry —
    /// `FastEmbedder::embedding_descriptor` for a local entry, the
    /// remote shape for an entry with both `base_url` and
    /// `api_key_env`; the
    /// width is this store's, because every production path opens the
    /// store with the configured model's width and the store's
    /// FLOAT[width] column is the width its vectors actually have.
    pub(super) fn configured_embedding_descriptor(
        &self,
    ) -> Result<crate::traits::EmbeddingDescriptor> {
        configured_embedding_descriptor_in(&self.embed_config_dir, self.dimensions)
    }

    /// The conn-local identity gate handle for this store.
    pub(super) fn identity_gate(&self) -> VectorIdentityGate {
        VectorIdentityGate {
            store_state: Arc::clone(&self.store_state),
            local_path: self.local_path.clone(),
            serving: self.serving_descriptor(),
            embed_config_dir: self.embed_config_dir.clone(),
            dimensions: self.dimensions,
        }
    }

    /// The first-write marker handle for this store (see
    /// [`FirstWriteMarker`]): the serving descriptor this process writes
    /// under plus the configured-descriptor inputs.
    pub(super) fn first_write_marker(&self, skip_identity: bool) -> FirstWriteMarker {
        let provenance = match self.cached_store_state() {
            CachedStoreState::Recorded(recorded) => Some(recorded.descriptor),
            _ => None,
        };
        FirstWriteMarker {
            serving: self.serving_descriptor(),
            embed_config_dir: self.embed_config_dir.clone(),
            dimensions: self.dimensions,
            provenance,
            skip_identity,
            #[cfg(test)]
            fail_write: Arc::clone(&self.store_identity_write_failure),
        }
    }

    /// Test-only: make the next marker write fail, proving a failed marker
    /// refuses the upsert before any vector lands (#409).
    #[cfg(test)]
    pub fn fail_store_identity_write_for_test(&self) {
        self.store_identity_write_failure
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The most recent row-identity audit this process ran on its first
    /// `init`, or `None` before that audit (or if it could not run).
    #[cfg(test)]
    pub fn last_row_identity_audit(&self) -> Option<RowIdentityAudit> {
        self.last_row_identity_audit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The store's own persisted embedding marker (#409), read fresh from the
    /// database (never cached: another process may have written it).
    pub(crate) async fn read_store_identity_marker(&self) -> Result<Option<StoreIdentityMarker>> {
        self.with_conn(read_store_identity_marker).await
    }

    /// The marker read used on write paths. The turn-lock wait and the query
    /// are bounded by the write deadline, so a stuck engine releases the
    /// caller with the normal busy/deadline error instead of leaving every
    /// later write waiting on an unbounded read (#409 re-review).
    async fn read_store_identity_marker_bounded(&self) -> Result<Option<StoreIdentityMarker>> {
        bounded(
            "reading the persisted embedding marker",
            write_timeout(),
            false,
            self.read_store_identity_marker(),
        )
        .await
    }

    /// Refuse vector work when the store's persisted marker disagrees with
    /// this process's serving descriptor, or when the marker and the
    /// store-state sidecar both name an identity and disagree. Unlike
    /// [`LadybugStore::check_data_bearing_identity`] this check needs no
    /// sidecar: the DB copy alone carries the identity.
    pub(super) async fn check_embedding_marker_identity(&self) -> Result<()> {
        let gate = self.identity_gate();
        bounded(
            "checking the persisted embedding marker",
            write_timeout(),
            true,
            self.with_conn(move |conn| gate.check(conn, false)),
        )
        .await
    }

    /// Record an adoption marker for a data-bearing legacy store on a verified
    /// open (#409). Best effort: the caller logs and the next open retries.
    pub(super) async fn adopt_store_identity_marker(&self) -> Result<bool> {
        if !self.open_provenance.is_verified() {
            return Ok(false);
        }
        let adoption = StoreIdentityAdoption {
            store_state: Arc::clone(&self.store_state),
            local_path: self.local_path.clone(),
            #[cfg(test)]
            fail_write: Arc::clone(&self.store_identity_write_failure),
        };
        self.write_with_deadline("adopting the store's embedding marker", move |conn| {
            adoption.adopt(conn)
        })
        .await
    }

    /// Run the bounded, report-only row-identity audit once per process, on
    /// the first successful `init` (#409). Failures are logged; the open has
    /// already succeeded and is never undone by the audit.
    pub(super) async fn audit_row_identity_at_init(&self) {
        // A completed audit is the only permanent reason to skip. An
        // in-flight audit suppresses a concurrent duplicate, but the guard
        // releases it on cancellation so a later init can retry (#457
        // re-review).
        if self
            .last_row_identity_audit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return;
        }
        if self
            .audit_running
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        let _in_flight = AuditInFlight(&self.audit_running);
        let started = std::time::Instant::now();
        let mut audit = RowIdentityAudit {
            started_at: chrono::Utc::now().to_rfc3339(),
            elapsed_ms: 0,
            budget_ms: ROW_IDENTITY_AUDIT_BUDGET.as_millis() as u64,
            scanned: 0,
            truncated: false,
            mismatches: Vec::new(),
            mismatch_counts: std::collections::BTreeMap::new(),
            mismatches_truncated: false,
            concurrent_writes: false,
        };
        // Keyset pagination has no snapshot. A row count before and after the
        // walk is a cheap witness: if it changed, an insert or delete landed
        // mid-survey and the result cannot be an all-clear (#457 re-review).
        // A balanced insert+delete cancels the count delta, so the write
        // generation is sampled too: it moves on every write turn (even one
        // that leaves COUNT(*) equal) and cannot be fooled that way (#579).
        let start_write_gen = self
            .write_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        let start_remaining = ROW_IDENTITY_AUDIT_BUDGET.saturating_sub(started.elapsed());
        let start_count = if start_remaining.is_zero() {
            None
        } else {
            bounded(
                "a row identity audit start count",
                start_remaining,
                true,
                self.with_conn(memory_row_count),
            )
            .await
            .ok()
            .flatten()
        };
        let mut after_id: Option<String> = None;
        let mut retained: std::collections::BTreeMap<RowIdentityMismatchKind, usize> =
            std::collections::BTreeMap::new();
        loop {
            let remaining = ROW_IDENTITY_AUDIT_BUDGET.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                audit.truncated = true;
                break;
            }
            let cursor = after_id.clone();
            // Each page is its own store turn. A page that outlives the
            // deadline releases that turn when its blocking task finishes;
            // no further page is issued after the budget expires, so the
            // audit cannot keep later work queued behind it.
            let page = match bounded(
                "a row identity audit page",
                remaining,
                true,
                self.with_conn(move |conn| audit_row_identity_page(conn, cursor.as_deref())),
            )
            .await
            {
                Ok(page) => page,
                Err(e) => {
                    tracing::warn!(
                        "row identity audit stopped early; the store opened unchanged: {e}"
                    );
                    audit.truncated = true;
                    break;
                }
            };
            let page_len = page.len();
            let mut last_id: Option<String> = None;
            let mut classified = 0usize;
            for (id, namespace, user_id) in page {
                if started.elapsed() >= ROW_IDENTITY_AUDIT_BUDGET {
                    audit.truncated = true;
                    break;
                }
                classified += 1;
                last_id = Some(id.clone());
                if let Some(kind) = classify_row_identity(&id, &namespace, &user_id) {
                    *audit.mismatch_counts.entry(kind).or_insert(0) += 1;
                    let kept = retained.entry(kind).or_insert(0);
                    if *kept < ROW_IDENTITY_AUDIT_LOG_SAMPLE {
                        *kept += 1;
                        audit.mismatches.push(RowIdentityMismatch {
                            id,
                            namespace,
                            kind,
                        });
                    }
                }
            }
            // Only rows actually classified count as surveyed, not every row
            // fetched in a page the budget cut short (#457 re-review).
            audit.scanned += classified;
            audit.mismatches_truncated =
                audit.mismatch_counts.values().sum::<usize>() > audit.mismatches.len();
            if audit.truncated || page_len < ROW_IDENTITY_AUDIT_PAGE_SIZE {
                break;
            }
            match last_id {
                Some(id) => after_id = Some(id),
                None => break,
            }
        }
        let end_remaining = ROW_IDENTITY_AUDIT_BUDGET.saturating_sub(started.elapsed());
        let end_count = if end_remaining.is_zero() {
            None
        } else {
            bounded(
                "a row identity audit end count",
                end_remaining,
                true,
                self.with_conn(memory_row_count),
            )
            .await
            .ok()
            .flatten()
        };
        let end_write_gen = self
            .write_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        audit.concurrent_writes = match (start_count, end_count) {
            // The count witness catches unbalanced writes; the generation
            // witness catches balanced ones (a replacement or delete+insert
            // that leaves COUNT(*) equal) and any write that started after
            // the start count but committed before the end count.
            (Some(before), Some(after)) => before != after || start_write_gen != end_write_gen,
            // Without a witness, conservatively report the walk as
            // potentially incomplete rather than claim an all-clear.
            _ => true,
        };
        audit.elapsed_ms = started.elapsed().as_millis() as u64;
        log_row_identity_audit(&audit);
        *self
            .last_row_identity_audit
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(audit);
    }

    /// The first-write flip handle for this store (see [`FirstWriteFlip`]):
    /// a snapshot of the flip's inputs taken at upsert entry — the shared
    /// store-state cache, the sidecar path, the serving descriptor this
    /// process writes under, and the configured-descriptor inputs.
    pub(super) fn first_write_flip(&self, skip_identity: bool) -> FirstWriteFlip {
        FirstWriteFlip {
            store_state: Arc::clone(&self.store_state),
            local_path: self.local_path.clone(),
            serving: self.serving_descriptor(),
            embed_config_dir: self.embed_config_dir.clone(),
            dimensions: self.dimensions,
            skip_identity,
        }
    }

    /// The LockedUnknown stamp handle for this store (see
    /// [`LockedUnknownStamp`]): a snapshot of the stamp's inputs
    /// taken at stamp-step entry — the shared store-state cache, the
    /// sidecar path, the serving descriptor this process is bound
    /// with, and the configured-descriptor inputs.
    pub(super) fn locked_unknown_stamp(&self) -> LockedUnknownStamp {
        LockedUnknownStamp {
            store_state: Arc::clone(&self.store_state),
            local_path: self.local_path.clone(),
            serving: self.serving_descriptor(),
            embed_config_dir: self.embed_config_dir.clone(),
            dimensions: self.dimensions,
        }
    }

    /// Load (once per process) this store's view of the store-state
    /// sidecar. Pure filesystem reads against a store this process
    /// already holds open; never opens another store.
    pub(super) fn cached_store_state(&self) -> CachedStoreState {
        let mut cache = self.store_state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = &*cache {
            return state.clone();
        }
        let state = match read_store_state_for_path(&self.local_path) {
            crate::model_choice::StoreStateRead::Recorded(recorded) => {
                CachedStoreState::Recorded(recorded)
            }
            crate::model_choice::StoreStateRead::Unparseable(reason) => {
                CachedStoreState::Unparseable(reason)
            }
            crate::model_choice::StoreStateRead::Absent
                if !self.db_preexisting
                    && !crate::model_choice::store_state_path(&db_alias_key(&self.local_path))
                        .exists()
                    && !crate::model_choice::store_state_path(&db_supplied_path(
                        &self.local_path,
                    ))
                    .exists() =>
            {
                CachedStoreState::FreshUnrecorded
            }
            crate::model_choice::StoreStateRead::Absent => {
                // A pre-sidecar store opens
                // exactly as it always has — no refusal can key on a
                // descriptor that was never recorded — but the Phase B
                // population should be visible in the logs. Warn only;
                // no behavior change. (This resolution is cached, so
                // the warning fires once per store per process.)
                if self.db_preexisting {
                    tracing::warn!(
                        "store at {} has no readable store-state sidecar: it predates the recorded-identity feature, so its embedding identity is unknown and it opens without an identity check; establishing its identity is Phase B migration work",
                        self.local_path.display()
                    );
                }
                CachedStoreState::LockedUnknown
            }
        };
        *cache = Some(state.clone());
        state
    }

    fn set_cached_store_state(&self, state: CachedStoreState) {
        let mut cache = self.store_state.lock().unwrap_or_else(|e| e.into_inner());
        *cache = Some(state);
    }

    /// Maintain the sidecar at a successful `init`, keyed on the
    /// *serving* descriptor: the
    /// recorded descriptor is created or rewritten only from the
    /// serving embedder's own descriptor, only while the store is
    /// pristine, and only when serving and configured agree at this
    /// init — the signature of a freshly (re)started process. A config
    /// re-read never creates, adopts, or rewrites the record: a
    /// long-lived process that started before a setup pick landed
    /// adopts nothing, on any number of repeated inits, and a process
    /// with no serving embedder never moves the record in either
    /// direction. Data-bearing and pre-fix stores are never written
    /// here. Best effort: a sidecar failure must not fail init for
    /// stores the feature never touches, so errors are logged, not
    /// propagated.
    ///
    /// The recorded-pristine adoption never runs on a non-verified
    /// open (`open_provenance`): the recorded descriptor is only
    /// rewritten from evidence a verified open produced, and on a
    /// recovery open the sidecar's `has_data=false` claim is the
    /// sole basis for adoption while the engine's view of the store
    /// is unauthenticated — WAL-only rows can present as absent —
    /// so the record stays exactly as found and a later verified
    /// open adopts as today (overseer panel condition 1, findings
    /// AC-F1/SA-F2). The gate lives here, inside the function, so
    /// both `init` call sites (the schema-ready fast path and the
    /// post-closure call) are covered.
    pub(super) async fn maintain_store_state(&self) {
        let marker = match self.read_store_identity_marker_bounded().await {
            Ok(marker) => marker,
            Err(error) => {
                // Without the marker we cannot tell whether rewriting the
                // sidecar would create a marker/sidecar disagreement. Leave
                // both records exactly as found; a later verified open retries.
                tracing::warn!(
                    "store-state sidecar maintenance skipped: the identity marker is unreadable: {error}"
                );
                return;
            }
        };
        // A stale pristine sidecar over data-bearing rows is exactly the
        // state a failed adoption leaves behind. Rewriting it to this
        // process's serving model would overwrite the rows' real identity
        // before the next open can retry adoption (#409 re-review).
        let data_bearing_without_marker = if marker.is_none() {
            match bounded(
                "checking whether the store is data-bearing",
                write_timeout(),
                true,
                self.with_conn(|conn| {
                    let facts = inspect_memory_embedding_and_count(conn)?;
                    Ok(facts.row_count().unwrap_or(0) > 0 && store_has_real_vector(conn)?)
                }),
            )
            .await
            {
                Ok(has_rows) => has_rows,
                Err(error) => {
                    tracing::warn!(
                        "store-state sidecar maintenance skipped: cannot attest whether the store holds rows: {error}"
                    );
                    return;
                }
            }
        } else {
            false
        };
        match self.cached_store_state() {
            CachedStoreState::Recorded(recorded)
                if !recorded.has_data
                    && self.open_provenance.is_verified()
                    && !data_bearing_without_marker =>
            {
                if let Some(serving) = self.serving_descriptor() {
                    // A persisted marker already names the vectors' producer.
                    // Rewriting a pristine sidecar to a different serving
                    // model here would poison the store: the write gate then
                    // sees marker != sidecar and refuses every later write,
                    // including a reopen under the marker's own model.
                    let marker_disagrees = marker
                        .as_ref()
                        .is_some_and(|marker| !marker.descriptor().compatible(&serving));
                    if serving != recorded.descriptor
                        && self.serving_matches_configured(&serving)
                        && !marker_disagrees
                    {
                        let state = crate::model_choice::StoreState::new(false, serving.clone());
                        match crate::model_choice::write_store_state_identity(
                            &db_alias_key(&self.local_path),
                            &state,
                        ) {
                            Ok(()) => self.set_cached_store_state(CachedStoreState::Recorded(
                                Box::new(state),
                            )),
                            Err(e) => {
                                tracing::warn!("store-state sidecar update failed: {e}")
                            }
                        }
                    }
                }
            }
            CachedStoreState::FreshUnrecorded if !data_bearing_without_marker => {
                if let Some(serving) = self.serving_descriptor() {
                    if self.serving_matches_configured(&serving) {
                        let state = crate::model_choice::StoreState::new(false, serving.clone());
                        match crate::model_choice::write_store_state_identity(
                            &db_alias_key(&self.local_path),
                            &state,
                        ) {
                            Ok(()) => self.set_cached_store_state(CachedStoreState::Recorded(
                                Box::new(state),
                            )),
                            Err(e) => {
                                tracing::warn!("store-state sidecar write failed: {e}")
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// The stamp step of the #74 LockedUnknown provenance upgrade:
    /// emptiness is attested and the pristine sidecar is stamped as
    /// one unit inside a single writer's turn (overseer panel
    /// condition 3, findings SA-F1 + N1, and the split-turn follow-up
    /// finding).
    ///
    /// The first attestation happens inside `init`'s schema closure,
    /// under that instance's writer's turn; a write landing after it
    /// — from a primed non-canonical writer in this instance, or,
    /// needing no priming at all, from a second `LadybugStore`
    /// instance on the same database, whose `write_lock` is a
    /// different per-Self lock — must never be stamped over as if
    /// the store were pristine. An earlier shape of this step
    /// re-attested inside a fresh writer's turn but executed the
    /// stamp itself after `.await` returned, with the turn already
    /// released: a queued write could commit after the empty check
    /// but before the stamp, its first-write flip no-ops on
    /// `LockedUnknown`, and the stamp then recorded `has_data: false`
    /// over the populated store. The step now hands the whole
    /// decision-and-transition to
    /// [`LockedUnknownStamp::attest_and_stamp`], which the
    /// `write_with_deadline` closure executes inside the turn, so no
    /// writer turn of this instance ends between the attestation and
    /// the stamp, and the stamp is never consumed from a result
    /// parked across the turn boundary. That guarantee is scoped to
    /// writers sharing this instance's turn: `write_lock` is
    /// per-`Self`, so a second `LadybugStore` instance co-open on
    /// the same database is outside it. Whether co-open is possible
    /// at all is unproven in-tree; the cross-instance residual is
    /// tracked in #92 (probe-first).
    ///
    /// The helper's width leg is safe both ways: for a still-empty
    /// store the width was already reconciled by the first
    /// attestation, so the physical width already matches and
    /// nothing is dropped; if rows landed in the window, the
    /// helper's row-count check returns `false` before any
    /// drop/recreate is considered.
    ///
    /// Fail-closed and best-effort, matching the stamp's contract: a
    /// false attestation or a failed turn stamps nothing, a sidecar
    /// failure is logged inside the stamp and never propagated, and
    /// `init` still succeeds — the store stays LockedUnknown. That
    /// is not a retry promise for this instance: `schema_ready`
    /// latched before this step ran and the fast path never
    /// re-enters it, so only a fresh process or instance, with no
    /// intervening write, can retry the upgrade (#91).
    pub(super) async fn reattest_and_upgrade_empty_locked_unknown_store_state(
        &self,
        dimensions: usize,
    ) {
        let (create_node_table, create_rel_tables) = memory_table_ddl(dimensions);
        let stamp = self.locked_unknown_stamp();
        let _ = self
            .write_with_deadline_unmetered(
                "re-attesting an empty LockedUnknown store",
                move |conn| {
                    stamp.attest_and_stamp(conn, dimensions, &create_node_table, &create_rel_tables)
                },
            )
            .await;
    }

    /// Phase B explicit migration for a data-bearing `LockedUnknown`
    /// store (#77): a legacy store whose sidecar was never recorded,
    /// whose table holds rows, whose physical embedding width equals
    /// the width this process serves, and whose serving descriptor
    /// matches the configured one, records a `has_data: true`
    /// identity so the store enters `Recorded` data-bearing
    /// protection instead of opening unverified forever.
    ///
    /// Gated on a `Verified` open (`open_provenance.is_verified()`):
    /// a recovery open's engine view is unauthenticated, so it
    /// attests nothing (panel condition 1). The gate and the whole
    /// decision-and-transition run inside one writer's turn — the
    /// attestation (`rows > 0` AND physical `FLOAT[width] ==
    /// self.dimensions`) and the sidecar write are a single unit, so
    /// no writer of this instance can land between them. A
    /// `LockedUnknown` store with an empty table, a width mismatch,
    /// an unbound or configuration-mismatched serving descriptor, or
    /// a non-`Verified` open is left exactly as found with
    /// `Ok(false)`; only the writer's turn itself fails outward. A
    /// sidecar write failure is logged and reads as `Ok(false)`.
    pub async fn migrate_locked_unknown_data_bearing_store_state(&self) -> Result<bool> {
        if !self.open_provenance.is_verified() {
            return Ok(false);
        }
        if !matches!(self.cached_store_state(), CachedStoreState::LockedUnknown) {
            return Ok(false);
        }
        let Some(serving) = self.serving_descriptor() else {
            return Ok(false);
        };
        if !self.serving_matches_configured(&serving) {
            return Ok(false);
        }
        // The migration writes an identity sidecar and can grow the WAL;
        // an under-cap store must refuse it rather than cross the cap.
        let incoming = estimate_field_row_bytes(&[
            &self.local_path.to_string_lossy(),
            &format!("{serving:?}"),
            &self.dimensions.to_string(),
        ]);
        let migration = LockedUnknownMigration {
            store_state: Arc::clone(&self.store_state),
            local_path: self.local_path.clone(),
            serving,
            dimensions: self.dimensions,
        };
        let outcome = self
            .write_with_deadline_within_cap(
                "migrating a data-bearing LockedUnknown store",
                Some(incoming),
                move |conn| migration.migrate_data_bearing(conn),
            )
            .await?;
        Ok(outcome)
    }

    /// Whether the serving descriptor equals the currently configured
    /// descriptor (a fresh `embedders.json` re-read). A resolution
    /// failure is logged and reads as "no match": adoption is opt-in on
    /// a positive equality, never on an unknown.
    pub(super) fn serving_matches_configured(
        &self,
        serving: &crate::traits::EmbeddingDescriptor,
    ) -> bool {
        match self.configured_embedding_descriptor() {
            Ok(configured) => configured == *serving,
            Err(e) => {
                tracing::warn!("configured model did not resolve for the store-state sidecar: {e}");
                false
            }
        }
    }

    /// The upsert race guard, keyed on the serving descriptor:
    /// while the store is pristine with a
    /// recorded descriptor, a write may only land under the model this
    /// process serves. With a serving descriptor bound, the write
    /// proceeds iff serving == configured and serving == recorded: a
    /// setup pick persisted while this process was running moves the
    /// configured model away from the serving one and is refused with
    /// the restart-to-apply error, and a recorded descriptor that
    /// disagrees with the serving one is refused, never healed at write
    /// time. Without a serving descriptor, the guard falls back
    /// to the configured-vs-recorded comparison. A fresh store with no
    /// record yet (`FreshUnrecorded`) is in the same window: no
    /// recorded descriptor exists to compare against, but a serving
    /// descriptor that disagrees with the configured one is the same
    /// stale-serving hazard — the first write would commit vectors
    /// under the stale model and the flip would record that model as
    /// the data-bearing identity — so the serving-vs-configured check
    /// applies there too. Stores with data, and
    /// stores whose state is unknown, are outside the window this
    /// guard protects. Every refusal is a [`RestartToApplyError`], so
    /// callers can surface it verbatim.
    pub(super) fn guard_first_write(&self) -> Result<()> {
        if let CachedStoreState::Recorded(recorded) = self.cached_store_state() {
            if !recorded.has_data {
                match self.serving_descriptor() {
                    Some(serving) => {
                        let current = self.configured_embedding_descriptor()?;
                        if current != serving {
                            return Err(RestartToApplyError::new(format!(
                                "refusing to store data: this process serves embedding model '{}', but the configured model is now '{}' (a setup-time model choice was persisted while this process was running). Restart the daemon (or this process) so the store is opened under the new model before the first write; data is never stored under a model different from the one producing it.",
                                serving.model,
                                current.model
                            ))
                            .into());
                        }
                        if serving != recorded.descriptor {
                            return Err(RestartToApplyError::new(format!(
                                "refusing to store data: this store's recorded embedding model is '{}', but this process serves '{}'. Restart the daemon (or this process) so the store's record and the serving model agree before the first write.",
                                recorded.descriptor.model,
                                serving.model
                            ))
                            .into());
                        }
                    }
                    None => {
                        let current = self.configured_embedding_descriptor()?;
                        if current != recorded.descriptor {
                            return Err(RestartToApplyError::new(format!(
                                "refusing to store data: this store was opened under embedding model '{}', but the configured model is now '{}' (a setup-time model choice was persisted while this process was running). Restart the daemon (or this process) so the store is opened under the new model before the first write; data is never stored under a model different from the one the store will next be opened with.",
                                recorded.descriptor.model,
                                current.model
                            ))
                            .into());
                        }
                    }
                }
            }
        }
        if let CachedStoreState::FreshUnrecorded = self.cached_store_state() {
            // No sidecar exists yet — `maintain_store_state` could not
            // write the pristine record at init because serving and
            // configured disagreed (the first-start window: the daemon
            // is still loading the default model while a setup pick
            // persists a different one). There is no recorded
            // descriptor to protect, but the stale-serving hazard is
            // identical: a write now would commit vectors under the
            // serving model and the first-write flip would record that
            // model as the store's data-bearing identity, so the
            // restart the setup flow demands would then refuse to open
            // the store. Refuse with the same restart-to-apply
            // guidance as the recorded-pristine case above. Without a
            // serving descriptor there is no serving identity to be
            // stale, and the write proceeds as before.
            if let Some(serving) = self.serving_descriptor() {
                let current = self.configured_embedding_descriptor()?;
                if current != serving {
                    return Err(RestartToApplyError::new(format!(
                        "refusing to store data: this process serves embedding model '{}', but the configured model is now '{}' (a setup-time model choice was persisted while this process was running). Restart the daemon (or this process) so the store is opened under the new model before the first write; data is never stored under a model different from the one producing it.",
                        serving.model,
                        current.model
                    ))
                    .into());
                }
            }
        }
        Ok(())
    }

    /// The data-bearing identity check: a store
    /// whose sidecar records data under descriptor R refuses any
    /// vector operation this process would perform under a different
    /// serving descriptor S — full-struct inequality, same-width model
    /// changes included. The refusal keys on S only, never on the
    /// configured descriptor C: C is a config re-read, not the identity
    /// of the embedder that produced this process's vectors, and can
    /// legitimately differ from the model actually loaded when the
    /// configured name falls back. When
    /// no serving descriptor is bound there is no serving identity to
    /// compare, and the check passes: the unbound production paths
    /// (backup, restore-verify, reports, export, metadata recycling)
    /// embed nothing. Pristine and pre-sidecar stores are likewise
    /// outside this check: pristine identity is the first-write
    /// guard's window, and a pre-sidecar store has no R to key on.
    /// A present-but-unparseable sidecar is the one state that
    /// refuses even unbound here: no R can be read from it, yet one
    /// was recorded, so this check — the funnel every
    /// identity-consulting entry point passes through — fails closed
    /// instead of treating the store as unrecorded. Paths that never
    /// call this check consult no recorded identity and are unaffected.
    pub(super) fn check_data_bearing_identity(&self) -> Result<()> {
        // A present-but-unparseable sidecar refuses regardless of the
        // bound serving descriptor and regardless of has_data — both
        // are unknowable — before any other identity reasoning.
        if let CachedStoreState::Unparseable(reason) = self.cached_store_state() {
            return Err(crate::model_choice::store_state_unparseable_error(
                &self.local_path,
                &reason,
            ));
        }
        if let CachedStoreState::Recorded(recorded) = self.cached_store_state() {
            if recorded.has_data {
                if let Some(serving) = self.serving_descriptor() {
                    if serving != recorded.descriptor {
                        return Err(EmbeddingIdentityRefusal::between(
                            &recorded.descriptor,
                            &serving,
                        )
                        .into());
                    }
                }
            }
        }
        Ok(())
    }

    /// The descriptor `init` records in the embedding registry, by
    /// precedence: the serving descriptor S when
    /// bound (the embedder's own descriptor is the provenance-correct
    /// record); else the sidecar's recorded descriptor R (an unbound
    /// open of a recorded store seeds the registry from the store's
    /// authoritative identity, not from this process's configuration);
    /// else the configured descriptor C when it resolves (fresh and
    /// pre-sidecar stores opened unbound); else the legacy placeholder.
    /// In the canonical local flow adoption already required S == C
    /// before R was written, so the three coincide; where they
    /// diverge, S is the truthful record.
    pub(super) fn effective_embedding_descriptor(&self) -> crate::traits::EmbeddingDescriptor {
        if let Some(serving) = self.serving_descriptor() {
            return serving;
        }
        if let CachedStoreState::Recorded(recorded) = self.cached_store_state() {
            return recorded.descriptor;
        }
        if let Ok(configured) = self.configured_embedding_descriptor() {
            return configured;
        }
        self.store_embedding_descriptor()
    }

    /// The legacy placeholder identity: the last
    /// resort of `effective_embedding_descriptor`, reached only when
    /// neither a serving descriptor, a recorded descriptor, nor a
    /// resolvable configured descriptor exists. It describes no real
    /// model — provider "store-registered", model from the
    /// `NEUROSTRATA_MODEL` env var or "local-fastembed" — and must
    /// never again be the identity recorded for a store this feature
    /// created: those always have a serving or recorded descriptor.
    fn store_embedding_descriptor(&self) -> crate::traits::EmbeddingDescriptor {
        crate::traits::EmbeddingDescriptor {
            provider: "store-registered".into(),
            model: std::env::var("NEUROSTRATA_MODEL").unwrap_or_else(|_| "local-fastembed".into()),
            revision: "store-lifetime".into(),
            dims: self.dimensions,
            normalization: "unknown".into(),
            preprocessing: "unknown".into(),
            distance_metric: "cosine".into(),
        }
    }

    /// Composite Recommendation #11: verify or record the embedding-space
    /// identity for a namespace. The first descriptor recorded in this
    /// process is authoritative for the store's lifetime; a later descriptor
    /// that is not `compatible` (different dimensions, model, or metric) is
    /// rejected so incompatible embedding spaces are never mixed through
    /// this store.
    pub fn verify_or_record_embedding_descriptor(
        &self,
        namespace: &str,
        desc: &crate::traits::EmbeddingDescriptor,
    ) -> Result<()> {
        let mut registry = self.embedding_registry.lock().unwrap_or_else(|e| {
            tracing::warn!("embedding registry lock poisoned: {e}");
            e.into_inner()
        });
        if let Some(existing) = registry.get(namespace) {
            if !existing.compatible(desc) {
                anyhow::bail!(
                    "embedding descriptor mismatch for namespace '{}': recorded provider='{}' model='{}' dims={} vs active provider='{}' model='{}' dims={}",
                    namespace,
                    existing.provider,
                    existing.model,
                    existing.dims,
                    desc.provider,
                    desc.model,
                    desc.dims
                );
            }
            return Ok(());
        }
        registry.insert(namespace.to_string(), desc.clone());
        Ok(())
    }
}
