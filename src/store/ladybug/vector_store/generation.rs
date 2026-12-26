#[cfg(test)]
use crate::store::ladybug::fault_injection;
#[cfg(test)]
use crate::store::ladybug::publication_phase_barrier;
use crate::store::ladybug::{
    clear_publication_marker, escape_ladybug_string, estimate_bulk_delete_bytes,
    estimate_field_row_bytes, mark_publication, publication_marker_exists, publication_marker_id,
    publication_version_of, reconcile_publication_journaled, reject_embedded_namespace,
    reject_quarantine_namespace, LadybugStore, PublicationJournal, RowResult,
    PUBLICATION_STATE_TABLE,
};
use anyhow::Result;

impl LadybugStore {
    pub(super) async fn begin_generation_body(
        &self,
        namespace: &str,
        source_key: &str,
    ) -> Result<u64> {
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

    pub(super) async fn publish_generation_body(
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

    pub(super) async fn publish_generation_cas_versioned_body(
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

    pub(super) async fn abort_generation_body(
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
}
