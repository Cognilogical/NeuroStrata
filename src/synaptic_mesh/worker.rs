//! The mesh-worker — drains the durable outbox into the mesh checkout.
//!
//! See `docs/superpowers/specs/2026-10-10-synaptic-mesh-design.md`
//! §"Durable mutation → mesh handoff". The worker is the *only* thing that
//! writes mesh files or commits them; the subscriber only appends outbox
//! entries, and this module never touches the network (no push, no pull — a
//! configured-but-unreachable remote is irrelevant to a drain).
//!
//! [`drain_once`] is a **pure, synchronous** function: it reads pending outbox
//! entries in stable order, builds a [`MeshRecord`] for each, atomically
//! replaces `memories/<id>.json` / `procedures/<id>.json`, commits once per
//! drain, then marks the entries committed. Everything it needs is in the
//! outbox entry or the mesh checkout — it never reads the LadybugDB store,
//! which is why it can run without the daemon's async runtime (and why the
//! in-file tests can drive it directly).

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use uuid::Uuid;

use super::manifest::Trust;
use super::outbox::{
    is_shareable_memory_type, Outbox, OutboxEntry, OP_ARCHIVED, OP_CREATED, OP_SUPERSEDED,
};
use super::record::{
    AppliedOrigin, Lifecycle, LifecycleState, MeshRecord, RdfBlock, Relationship,
    MESH_RECORD_SCHEMA_VERSION,
};
use super::storage::MeshStorage;
use crate::rdf::build_mesh_canonical_nquads;
use crate::rdf::dataset_canonical::MeshOrderingMeta;

/// What one drain did. Fielded so the daemon's loop can log it and the tests
/// can assert on it without parsing a sentence.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct DrainReport {
    /// Entries read from the WAL this drain.
    pub pending_seen: usize,
    /// Records whose file this drain wrote (or replaced).
    pub applied: usize,
    /// Entries consumed without writing a file: foreign-origin, a
    /// non-shareable type, not eligible under policy, an unknown op, or a
    /// non-UUID id.
    pub skipped: usize,
    /// Entries skipped because their capture-time epoch predates the mesh
    /// manifest's CURRENT epoch — a pre-purge entry re-presenting into a new
    /// epoch. Unlike `skipped` (consumed as a decision), these stay PENDING:
    /// the worker neither writes their file nor marks them committed, so the
    /// operator can inspect the old outbox (spec §"Deletion & erasure").
    pub quarantined: usize,
    /// One flattened line per quarantined entry, naming the entry's epoch and
    /// the current manifest epoch — the operator-facing surface.
    pub quarantined_entries: Vec<String>,
    /// Entries whose target file already carried the same `update_id` — an
    /// idempotent retry after a crash between the file rename and the
    /// mark-committed step. Not a write, not a skip, and never a second commit.
    pub already_applied: usize,
    /// Entries that collided at export time with an already-present foreign
    /// record at the same derived mesh UUID (e.g. two nodes independently
    /// authoring `thesis` v1 or the same `concept` slug+version before
    /// syncing). The existing mesh file is left untouched and the incoming
    /// record is preserved in the `.conflicts` overlay.
    pub conflicted: usize,
    /// The mesh UUIDs preserved as export conflicts during this drain.
    pub conflicted_ids: Vec<String>,
    /// Whether `commit_all` recorded a new commit this drain.
    pub committed: bool,
    /// The flattened error when this drain's opt-in compressed-bundle
    /// write failed. `None` when no bundle was attempted or the write
    /// succeeded. A bundle write is best-effort — the failure never
    /// fails the drain — so this field is the operator-facing surface
    /// for it (the daemon warns on it).
    pub bundle_error: Option<String>,
}

/// The outcome of applying one entry. Skip reasons are a decision, never an
/// error; I/O failures are an error and abort the drain so the entries stay
/// pending for the next attempt. A quarantine carries the flattened reason
/// line and, unlike a skip, leaves the entry pending.
enum ApplyOutcome {
    Applied,
    AlreadyApplied,
    Skipped,
    Conflicted(String),
    Quarantined(String),
}

/// Drain the outbox once. One batched `git commit` per call, authored as
/// `node_id`, message `"synaptic-mesh: N record(s)"`.
///
/// An I/O error mid-batch aborts *before* the commit and before any
/// mark-committed, so nothing is half-acknowledged: the files already written
/// are idempotently re-applied on the next drain.
pub fn drain_once(
    outbox: &Outbox,
    mesh: &MeshStorage,
    node_id: &str,
) -> Result<DrainReport, String> {
    let entries = outbox.pending()?;
    let mut report = DrainReport {
        pending_seen: entries.len(),
        ..DrainReport::default()
    };
    if entries.is_empty() {
        return Ok(report);
    }

    let policy = mesh.manifest().policy.clone();
    let epoch = mesh.manifest().epoch;
    let mut committed_ids: Vec<Uuid> = Vec::with_capacity(entries.len());
    // The MeshRecords this drain actually wrote (Applied only) — the
    // compressed-bundle opt-in (NEUROSTRATA_MESH_BUNDLE_ZSTD) serializes
    // exactly these.
    let mut committed_records: Vec<MeshRecord> = Vec::with_capacity(entries.len());

    for entry in &entries {
        let (outcome, written) = apply_one(entry, mesh, node_id, &policy, epoch)?;
        match outcome {
            ApplyOutcome::Applied => {
                report.applied += 1;
                committed_ids.push(entry.stable_op_id);
                if let Some(record) = written {
                    committed_records.push(record);
                }
            }
            ApplyOutcome::AlreadyApplied => {
                report.already_applied += 1;
                committed_ids.push(entry.stable_op_id);
            }
            ApplyOutcome::Skipped => {
                report.skipped += 1;
                committed_ids.push(entry.stable_op_id);
            }
            ApplyOutcome::Conflicted(id) => {
                report.conflicted += 1;
                report.conflicted_ids.push(id);
                committed_ids.push(entry.stable_op_id);
            }
            // A quarantine is NOT a consume: the entry stays pending (never
            // pushed onto `committed_ids`) so the operator inspects it rather
            // than the drain silently dropping it on every tick.
            ApplyOutcome::Quarantined(line) => {
                report.quarantined += 1;
                report.quarantined_entries.push(line);
            }
        }
    }

    // ONE commit per drain, not per record. Author = node_id (the same node
    // id the manifest's created_by carries).
    if report.applied > 0 || report.already_applied > 0 {
        let n = report.applied + report.already_applied;
        let message = format!("synaptic-mesh: {} record(s)", n);
        match mesh.commit_all(&message, node_id) {
            Ok(did_commit) => report.committed = did_commit,
            Err(e) => return Err(format!("mesh commit failed: {e}")),
        }
    }

    // Compressed-bundle opt-in (spec: NEUROSTRATA_MESH_BUNDLE_ZSTD): the
    // drained records also land in `<root>/bundles/drain-<ts>.bundle.zst`.
    // Best-effort — a bundle write failure never fails the drain.
    //
    // The bundle is a lagging duplicate replay source, NOT the drain's
    // publication channel: records reach peers as the committed `.json`
    // files written above via `commit_all`. Bundles are local-only
    // artifacts, kept out of history by the checkout's ignore rules
    // (storage.rs `ensure_bundles_ignored`). A write failure is reported
    // in `report.bundle_error` and warned on by the daemon, and it is
    // not reconciled — a missed bundle is never regenerated by a later
    // drain.
    if !committed_records.is_empty()
        && std::env::var("NEUROSTRATA_MESH_BUNDLE_ZSTD")
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false)
    {
        if let Err(e) = write_compressed_bundle(
            &mesh.root().join("bundles"),
            &format!("drain-{}", Utc::now().timestamp_millis()),
            &committed_records,
        ) {
            report.bundle_error = Some(e.clone());
            tracing::warn!("SynapticMesh compressed bundle write failed: {e}");
        }
    }

    // Mark committed AFTER the commit: a crash before this line leaves the
    // entries pending, and the worker's idempotent apply makes the retry a
    // no-op (AlreadyApplied), never a duplicate commit.
    outbox.mark_committed(&committed_ids)?;

    Ok(report)
}

/// Fixed probe payload for the signing-key gate in [`apply_one`]: the
/// gate signs exactly this with the gated keypair through
/// `crate::did::sign`, so any key that operation would reject fails the
/// gate, whatever the payload. The probe signature is discarded.
const SIGNABILITY_PROBE_PAYLOAD: &[u8] = b"neurostrata-mesh signing-key signability probe";

/// Apply one entry: classify (skip) or build + atomically write the record.
/// On success returns the written record (only for `Applied` — a written
/// file); the record is `None` for skip/already-applied/quarantine
/// outcomes and is consumed by the caller's bundle tracking.
/// The newest lifecycle timestamp on a stored record, in unix seconds. Events
/// from independent outboxes are ordered by event time, because their sequence
/// numbers are separate counters.
fn newest_lifecycle_timestamp(record: &MeshRecord) -> i64 {
    let mut newest = record.lifecycle.created_at.timestamp();
    for at in [record.lifecycle.archived_at, record.lifecycle.tombstoned_at]
        .into_iter()
        .flatten()
    {
        newest = newest.max(at.timestamp());
    }
    newest
}

/// The newest event time this record has accepted, across every origin's
/// applied watermark and its lifecycle timestamps.
///
/// A supersession leaves `created_at` untouched and carries no retirement
/// timestamp of its own, so the lifecycle fields alone under-report how recent
/// the stored state is. The watermark is written on every apply, so it holds
/// the event time of that supersession even though the record does not. The
/// latest revision's own identity is a candidate too: a legacy entry without a
/// generation leaves no watermark to compare against.
fn newest_applied_time(record: &MeshRecord) -> i64 {
    let lifecycle = newest_lifecycle_timestamp(record);
    record
        .applied_origins
        .values()
        .flat_map(|watermark| {
            std::iter::once(watermark.at).chain(watermark.origins.values().map(|o| o.at))
        })
        .chain(std::iter::once(lifecycle))
        .max()
        .unwrap_or(lifecycle)
}

/// Whether the stored and incoming revisions come from one outbox counter.
///
/// A generation match is necessary but not sufficient: the per-origin
/// watermark must attribute that generation to `node_id`. A legacy aggregate
/// watermark (no per-origin attribution) cannot vouch for any named origin, or
/// a generation-reused record would be read as that origin's history and
/// suppress its first delivery (K5/F0139).
///
/// A record written before the origin was recorded cannot be told apart from
/// another outbox by its number alone, so the no-generation case falls back to
/// the author: a foreign writer's sequence is not comparable, and treating it
/// as comparable is what dropped its lifecycle update.
fn same_origin_counter(existing: &MeshRecord, record: &MeshRecord, node_id: &str) -> bool {
    match (existing.bus_generation, record.bus_generation) {
        (Some(committed), Some(incoming)) if committed == incoming => existing
            .applied_origins
            .get(&incoming)
            .is_some_and(|watermark| watermark.for_origin(node_id).is_some()),
        (Some(_), Some(_)) => false,
        _ => existing.lifecycle.created_by == node_id,
    }
}

fn apply_one(
    entry: &OutboxEntry,
    mesh: &MeshStorage,
    node_id: &str,
    policy: &super::manifest::MeshPolicy,
    epoch: u32,
) -> Result<(ApplyOutcome, Option<MeshRecord>), String> {
    // ---- publish-side epoch quarantine (spec §"Deletion & erasure") ----
    // A record captured in an older epoch than the mesh's current one is from
    // a pre-purge outbox and must not be replayed into the new epoch. This is
    // the publish-side twin of `import::epoch_gate`: the entry is skipped AND
    // left pending (quarantined) rather than consumed, so the operator can
    // inspect the old outbox. It is checked FIRST — an old-epoch entry is
    // quarantined whatever its other classifications would say.
    if entry.epoch < epoch {
        return Ok((
            ApplyOutcome::Quarantined(format!(
                "{}: old-epoch entry (epoch {} < manifest epoch {}); quarantined, not replayed",
                entry.id, entry.epoch, epoch
            )),
            None,
        ));
    }
    // ---- classification: a skip is a decision, never an error ----
    // Feedback guard: a row that already carries a `mesh` provenance marker was
    // imported FROM the mesh (slice 4 writes it) and must never be re-exported.
    if entry.metadata.get("mesh").is_some() {
        return Ok((ApplyOutcome::Skipped, None));
    }
    // Unknown op: defensive — an op this worker doesn't recognise is skipped,
    // never exported as if it were a fresh `created`.
    if !matches!(entry.op.as_str(), OP_CREATED | OP_SUPERSEDED | OP_ARCHIVED) {
        return Ok((ApplyOutcome::Skipped, None));
    }
    // Defensive re-check of the type filter the subscriber already applied.
    if !is_shareable_memory_type(&entry.memory_type) {
        return Ok((ApplyOutcome::Skipped, None));
    }
    // Sharing boundary: when the policy requires it (default), only
    // `eligibility: shareable` records are published. Absent or `private`
    // reads as private.
    if policy.require_record_eligibility && !is_eligible(&entry.metadata) {
        return Ok((ApplyOutcome::Skipped, None));
    }
    // ReBAC mesh boundary: restricted memories (`visible_to` without `*` or
    // matching mesh peer principal) stay local and are never published.
    let peer_principals: Vec<String> = mesh
        .manifest()
        .signers
        .iter()
        .map(|s| s.did.clone())
        .collect();
    if !crate::rebac::can_publish_to_mesh(&entry.metadata, &peer_principals) {
        return Ok((ApplyOutcome::Skipped, None));
    }
    let id = match parse_or_derive_mesh_uuid(&entry.namespace, &entry.memory_type, &entry.id) {
        Some(id) => id,
        None => return Ok((ApplyOutcome::Skipped, None)),
    };
    let superseded_by = match entry.op.as_str() {
        OP_SUPERSEDED => match entry
            .superseded_by
            .as_deref()
            .and_then(|s| parse_or_derive_mesh_uuid(&entry.namespace, &entry.memory_type, s))
        {
            Some(target) => Some(target),
            None => return Ok((ApplyOutcome::Skipped, None)),
        },
        _ => None,
    };

    // ---- build + write ----
    let mut record = build_record(entry, id, superseded_by, node_id, epoch);

    // Auto-sign if a local Ed25519 signing key exists. Signing is the
    // final seal on the stored form, so it happens AFTER lifecycle
    // preservation and the RDF rebuild below — never before them: a
    // signature taken here would cover bytes that are not what gets
    // stored and exported, and receivers verifying the stored record
    // would see a mismatch whenever preservation changed a signed field.
    let signing_key_path = std::env::var("NEUROSTRATA_MESH_SIGNING_KEY")
        .ok()
        .filter(|p| std::path::Path::new(p).exists())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| mesh.root().join(".neurostrata-mesh").join("signing.key"));
    // The signing keypair, loaded ONCE here when a key is present and
    // threaded to the seal below — no second load anywhere in this apply
    // path, so the seal can never sign under a key the gate did not
    // validate (a key deleted between two loads would make the second
    // load generate and write a brand-new key; a key rotated between
    // two loads would seal under a different DID than the gated one).
    let signing_keypair = if signing_key_path.exists() {
        // Signing doubles as an early failure gate, and that gate must
        // keep its pre-reorder placement: validate the key NOW, before
        // `load_existing` and the `AlreadyApplied` early return, so a
        // bad key still fails the drain even when every entry would
        // otherwise be consumed as already applied. A signing failure
        // with the key present is a real fault; committing an unsigned
        // record silently would downgrade the mesh's trust surface, so
        // fail the drain.
        let keypair = match crate::did::load_or_generate_keypair(&signing_key_path) {
            Ok(keypair) => keypair,
            Err(e) => {
                return Err(format!("SynapticMesh record signing failed: {e}"));
            }
        };
        // Loadability is not signability: the loader accepts any
        // parseable PEM private key with no algorithm check, so a key
        // such as X25519 — parseable, with an extractable raw public
        // key, but rejected by the signing operation ("operation not
        // supported for this keytype") — would pass a load-only gate
        // and then never be exercised on an `AlreadyApplied`-only
        // drain. Exercise the exact signing path the seal uses
        // (`crate::did::sign`: `Signer::new_without_digest` +
        // `sign_oneshot`) on a fixed probe payload, so the gate fails
        // for precisely the keys the seal would fail for, with the
        // signing operation's own error.
        if let Err(e) = crate::did::sign(SIGNABILITY_PROBE_PAYLOAD, &keypair.0) {
            return Err(format!("SynapticMesh record signing failed: {e}"));
        }
        Some(keypair)
    } else {
        None
    };

    let path = record_path(mesh, &record);

    // The existing record's RDF block, when there is one, is the source of
    // truth for every field the rebuild does not recompute. Captured out of
    // the block below so the rebuild can run after the ordering watermark is
    // stamped.
    let mut existing_rdf: Option<RdfBlock> = None;

    if let Some(existing) = load_existing(&path)? {
        if existing.update_id == record.update_id {
            // Byte-identical apply already landed (crash between rename and
            // mark-committed). Idempotent: nothing to write, nothing to commit.
            return Ok((ApplyOutcome::AlreadyApplied, None));
        }
        // Guard against silent overwrite of independently authored records
        // that map to the same deterministic UUID (#249):
        // - If the on-disk record was created by a different node (`created_by != node_id`)
        //   and this entry is an `OP_CREATED` or a taxonomy record (`thesis`/`concept`),
        //   or if a taxonomy `OP_CREATED` arrives for an already-existing record with
        //   different content, this is a concurrent independent definition, not a
        //   same-lineage lifecycle transition. Preserve the candidate in `.conflicts`
        //   and leave the first author's file untouched.
        let is_taxonomy = matches!(entry.memory_type.as_str(), "thesis" | "concept");
        let foreign_author = existing.lifecycle.created_by != node_id;
        // Sequences are per-outbox counters, not a global clock: two nodes'
        // outboxes, and a recreated outbox on one node, each number their own
        // events from 1. Compare sequences only when both sides name the same
        // origin; a record written before the origin was recorded keeps the
        // previous global comparison. A generation number alone is NOT origin
        // identity (J7): two nodes can draw the same generation, and the
        // per-origin watermark says who actually delivered what.
        let same_origin = same_origin_counter(&existing, &record, node_id);
        let independent_collision = (foreign_author && (entry.op == OP_CREATED || is_taxonomy))
            // A definition is content AND its structured metadata: a taxonomy
            // record can repeat its summary text while changing e.g.
            // `metadata.concept.broader`, which is excluded from `content`.
            // Comparing content alone would overwrite the accepted definition.
            || (is_taxonomy
                && entry.op == OP_CREATED
                && (existing.content != record.content || existing.metadata != record.metadata))
            // A different origin re-defining the same deterministic id is a
            // concurrent definition when either half of the definition differs:
            // a recreated outbox re-emitting the same record is a duplicate, not
            // a conflict for an operator to resolve.
            || (!same_origin
                && entry.op == OP_CREATED
                && (existing.content != record.content || existing.metadata != record.metadata));

        // Durable revision ids are UUIDv5 derived from a bus key: they carry
        // NO chronological ordering. Order by the durable event's sequence;
        // fall back to UUIDv7 ordering only for local/legacy revisions that
        // have no bus sequence. An older replay must be consumed as a no-op
        // instead of rolling a newer lifecycle back. Do not let an unrelated
        // outbox history suppress an independent collision before conflict
        // handling can preserve it.
        //
        // A replay from an origin this record has already accepted is stale
        // even when the record's latest revision came from a DIFFERENT origin:
        // that is the crash window between the record commit and the outbox
        // mark-committed, retried after an intervened event from another
        // generation landed. The per-origin watermark, not the latest
        // revision's sequence, is what remembers it.
        //
        // The watermark is keyed by generation alone, and a recreated outbox
        // can reuse a generation number while restarting its counter. A
        // sequence is therefore only a replay signal while the event is also
        // no newer than what that origin already delivered: a later event
        // time means a new incarnation of the counter, not an old replay.
        // The watermark is attributed per origin: a generation reused by a
        // different outbox must not be read as this origin's history. A
        // recreated outbox on the SAME node still shares the key, so the event
        // time guard stays: a sequence is only a replay signal while the event
        // is also no newer than what that origin already delivered.
        let newest_time = newest_applied_time(&existing);
        let origin_watermark = record.bus_generation.and_then(|generation| {
            existing
                .applied_origins
                .get(&generation)
                .and_then(|watermark| watermark.for_origin(node_id))
        });
        let replayed = match (record.bus_generation, record.bus_seq) {
            (Some(_), Some(seq)) => origin_watermark
                .is_some_and(|watermark| seq <= watermark.seq && entry.ts <= watermark.at),
            _ => false,
        };
        let stale = replayed
            || if !same_origin {
                // Two independent counters, so the sequence carries no order
                // across origins: comparing them would rank a generation-2
                // event against a generation-1 one by an arbitrary origin
                // label (J4/J6). Event time is the only shared clock; equal
                // seconds are broken by the durable revision id, symmetrically
                // on both sides, never by arrival order or counter values.
                (entry.ts, entry.stable_op_id) < (newest_time, existing.update_id)
            } else {
                match (existing.bus_seq, record.bus_seq) {
                    // Same origin: sequences are causal. The event-time
                    // guard above only relaxes the comparison when a reused
                    // generation restarted the counter.
                    (Some(committed), Some(incoming)) => {
                        incoming <= committed && entry.ts <= newest_time
                    }
                    (None, None) => existing.update_id > record.update_id,
                    // One side has no durable identity: the durable/live operation
                    // is the later mutation, never a stale replay of a durable one.
                    (Some(_), None) | (None, Some(_)) => false,
                }
            };
        if stale && !independent_collision {
            return Ok((ApplyOutcome::AlreadyApplied, None));
        }
        if independent_collision {
            if let Some((pkey, did, pubkey)) = &signing_keypair {
                if let Err(e) = sign_record_with_keypair(&mut record, pkey, did, pubkey) {
                    return Err(format!("SynapticMesh record signing failed: {e}"));
                }
            }
            let reason = format!(
                "independent {} record collision at {} (existing author '{}', incoming author '{}')",
                record.memory_type, record.id, existing.lifecycle.created_by, node_id
            );
            super::conflict::register_conflict(
                mesh.root(),
                &record.namespace,
                &record.id.to_string(),
                &record.update_id.to_string(),
                &reason,
                super::conflict::ConflictKind::Unresolved,
                &record,
            )
            .map_err(|e| format!("conflict overlay write failed for {}: {e}", record.id))?;
            return Ok((ApplyOutcome::Conflicted(record.id.to_string()), None));
        }

        // A lifecycle transition (superseded/archived) re-exports the SAME
        // record: preserve the origin fields that must not drift with each
        // revision. The applied watermarks are history, not a field of the
        // latest revision, so every origin the record has heard from survives
        // an origin change.
        record.lifecycle.created_at = existing.lifecycle.created_at;
        record.lifecycle.created_by = existing.lifecycle.created_by.clone();
        record.origin_mesh_epoch = existing.origin_mesh_epoch;
        record.applied_origins = existing.applied_origins.clone();

        // The canonical RDF block is rebuilt AFTER the applied watermark is
        // stamped below: the ordering quads are part of the signed projection,
        // so a rebuild that ran before the stamp would export watermarks that
        // disagree with the record.
        existing_rdf = existing.rdf.clone();
    }

    // Remember what this origin has delivered. Sequences are per-origin
    // counters, and the lifecycle fields do not record a supersession (it
    // keeps the original `created_at` and stamps no retirement time), so the
    // watermark is this record's memory of its own mutation history: the next
    // event from a different origin is ordered against it by time, and a
    // replay from this origin is recognised by its sequence.
    if let (Some(generation), Some(seq)) = (record.bus_generation, record.bus_seq) {
        let at = newest_lifecycle_timestamp(&record).max(entry.ts);
        record
            .applied_origins
            .entry(generation)
            .or_insert_with(|| AppliedOrigin::new(seq, at))
            .record(node_id, seq, at);
    }

    // Rebuild the canonical RDF block from the post-mutation record so the
    // exported quads reflect the new lifecycle state (spec §5.2c) AND the
    // ordering watermark stamped above. The existing block is the source of
    // truth for every other field. For a first-apply record the initial RDF
    // was built before the watermark stamp (J7), so rebuild from the record's
    // own RDF block when there was no prior on-disk record.
    let rdf_template = existing_rdf.as_ref().or(record.rdf.as_ref());
    if let Some(template) = rdf_template {
        if let Some(new_rdf) = rebuild_rdf_block(&record, template) {
            record.rdf = Some(new_rdf);
        }
    }

    // Seal the final stored form: every mutation above (lifecycle
    // preservation, RDF rebuild) is already reflected in `record`, so the
    // signature covers exactly what is written and exported below. The
    // seal uses the SAME keypair the gate loaded and probed — it does
    // not load the key a second time.
    if let Some((pkey, did, pubkey)) = &signing_keypair {
        if let Err(e) = sign_record_with_keypair(&mut record, pkey, did, pubkey) {
            return Err(format!("SynapticMesh record signing failed: {e}"));
        }
    }

    // Oversized-record size cap: refuse records larger than 1 MiB to keep
    // mesh files bounded and reviewable.
    let serialized = serde_json::to_vec(&record).map_err(|e| e.to_string())?;
    if serialized.len() > 1_048_576 {
        return Err(format!(
            "mesh record exceeds 1 MiB size cap ({} bytes)",
            serialized.len()
        ));
    }
    write_record(&path, &record)?;

    // RDF patch sidecar (spec: NEUROSTRATA_MESH_RDF_PATCH opt-in): rebuild a
    // Stream from the record's canonical N-Quads block and write its patch
    // serialization next to the record file. Fail-soft.
    if let Some(ref rdf_block) = record.rdf {
        if std::env::var("NEUROSTRATA_MESH_RDF_PATCH").is_ok() {
            if let Ok(stream) = crate::streaming::Stream::from_nquads(
                &rdf_block.quads,
                crate::streaming::PatchOp::Add,
            ) {
                if !stream.is_empty() {
                    let patch_path = path.with_extension("rdfpatch");
                    match std::fs::write(&patch_path, stream.to_patch()) {
                        Ok(()) => tracing::debug!(
                            "SynapticMesh RDF patch ({} quads) written to {}",
                            stream.len(),
                            patch_path.display()
                        ),
                        Err(e) => tracing::warn!(
                            "SynapticMesh RDF patch write to {} failed: {e}",
                            patch_path.display()
                        ),
                    }
                }
            }
        }
    }

    Ok((ApplyOutcome::Applied, Some(record)))
}

/// The record's eligibility gate: only a literal `eligibility: "shareable"`.
fn is_eligible(metadata: &Value) -> bool {
    metadata.get("eligibility").and_then(|v| v.as_str()) == Some("shareable")
}

/// Build the mesh record for one entry. Pure — everything comes from the entry
/// or the passed-in epoch/node id.
fn build_record(
    entry: &OutboxEntry,
    id: Uuid,
    superseded_by: Option<Uuid>,
    node_id: &str,
    epoch: u32,
) -> MeshRecord {
    let (state, archived_at) = match entry.op.as_str() {
        OP_SUPERSEDED => (LifecycleState::Superseded, None),
        OP_ARCHIVED => (LifecycleState::Archived, archived_at(entry)),
        _ => (LifecycleState::Active, None),
    };

    let content = if entry.memory_type == "procedure" {
        procedure_definition(entry)
    } else {
        Value::String(entry.content.clone())
    };

    let mut relationships: Vec<Relationship> = Vec::new();
    if let Some(supersedes) = entry.metadata.get("supersedes").and_then(|v| v.as_str()) {
        if let Some(target) =
            parse_or_derive_mesh_uuid(&entry.namespace, &entry.memory_type, supersedes)
        {
            relationships.push(Relationship {
                kind: "supersedes".to_string(),
                target,
            });
        }
    }

    // Build canonical RDF block (Phase 1 dual-write: always emit canonical payload)
    let created_at_str = created_at(entry).to_rfc3339();
    let archived_at_str = archived_at.as_ref().map(|dt| dt.to_rfc3339());
    // Tombstone: not set on creation; an archive operation IS the tombstoning
    // event, so an archived record carries the archive timestamp forward as
    // its tombstone time (the publish-time update stamp).
    let tombstoned_at = if matches!(state, LifecycleState::Archived) {
        archived_at
    } else {
        None
    };
    let tombstoned_at_str = tombstoned_at.as_ref().map(|dt| dt.to_rfc3339());
    let superseded_by_str = superseded_by.as_ref().map(|u| u.to_string());
    let update_id_str = entry.stable_op_id.to_string();
    let trust_val = trust_from(&entry.metadata).to_string();

    // Extract curated metadata
    let eligibility = entry.metadata.get("eligibility").and_then(|v| v.as_str());
    let source = entry.metadata.get("source").and_then(|v| v.as_str());
    let tags: Vec<String> = entry
        .metadata
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let concept_iri = entry.metadata.get("concept_iri").and_then(|v| v.as_str());

    // Extract procedure definition fields (owned Strings so they outlive any
    // further borrow; the def is dropped at the end of its if-block).
    let (trigger, initial_fires, valid_to, rehearsal_script) = if entry.memory_type == "procedure" {
        let def = procedure_definition(entry);
        let trig = def
            .get("trigger")
            .and_then(|v| v.as_str())
            .map(String::from);
        let fires = def.get("remaining_fires_initial").and_then(|v| v.as_i64());
        let vt = def
            .get("valid_to")
            .and_then(|v| v.as_str())
            .map(String::from);
        let rs = def
            .get("rehearsal_script")
            .and_then(|v| v.as_str())
            .map(String::from);
        (trig, fires, vt, rs)
    } else {
        (None, None, None, None)
    };

    // Build relationships vec for RDF
    let rdf_relationships: Vec<(String, String)> = relationships
        .iter()
        .map(|r| (r.kind.clone(), r.target.to_string()))
        .collect();

    // Content string for RDF (stringified JSON for procedure, plain text for memory)
    let content_str = match &content {
        Value::String(s) => s.clone(),
        _ => serde_json::to_string(&content).unwrap_or_default(),
    };

    let (nquads_text, digest_str) = build_mesh_canonical_nquads(
        &id.to_string(),
        &entry.namespace,
        &entry.memory_type,
        &format!("{:?}", state).to_lowercase(),
        &created_at_str,
        node_id,
        superseded_by_str.as_deref(),
        archived_at_str.as_deref(),
        tombstoned_at_str.as_deref(),
        &content_str,
        eligibility,
        source,
        &tags,
        concept_iri,
        &rdf_relationships,
        &update_id_str,
        epoch,
        &trust_val,
        trigger.as_deref(),
        initial_fires,
        valid_to.as_deref(),
        rehearsal_script.as_deref(),
        MeshOrderingMeta {
            bus_generation: entry.bus_generation(),
            bus_seq: entry.bus_seq,
            applied_origins: &Default::default(),
        },
    );

    let patch_op = if matches!(state, LifecycleState::Archived | LifecycleState::Tombstoned) {
        crate::streaming::PatchOp::Delete
    } else {
        crate::streaming::PatchOp::Add
    };
    let patch = match crate::streaming::Stream::from_nquads(&nquads_text, patch_op) {
        Ok(stream) if !stream.is_empty() => Some(stream),
        Ok(_) => None,
        Err(e) => {
            tracing::warn!("SynapticMesh RDF patch build failed for update {update_id_str}: {e}");
            None
        }
    };

    MeshRecord {
        schema_version: MESH_RECORD_SCHEMA_VERSION.to_string(),
        id,
        namespace: entry.namespace.clone(),
        memory_type: entry.memory_type.clone(),
        lifecycle: Lifecycle {
            state,
            created_at: created_at(entry),
            created_by: node_id.to_string(),
            superseded_by,
            archived_at,
            tombstoned_at,
        },
        content,
        metadata: projected_metadata(&entry.metadata),
        rdf: Some(RdfBlock {
            schema: "neurostrata-rdf-record/v1".to_string(),
            format: "n-quads".to_string(),
            canonical_hash: digest_str,
            quads: nquads_text,
        }),
        relationships,
        // The record's revision id IS the outbox entry's idempotency key, so
        // re-applying an entry produces byte-identical output.
        update_id: entry.stable_op_id,
        bus_seq: entry.bus_seq,
        bus_generation: entry.bus_generation(),
        applied_origins: Default::default(),
        origin_mesh_epoch: epoch,
        trust: trust_from(&entry.metadata),
        signature_scheme: None,
        signature: None,
        signer_did: None,
        public_key: None,
        patch,
    }
}

/// Sign a [`MeshRecord`] in place using the Ed25519 keypair at `key_path`.
///
/// Test-only since the seal moved: [`apply_one`] signs with the keypair
/// its gate already loaded and probe-signed with, so this path-loading
/// wrapper has no non-test caller left.
///
/// The signature always covers the canonical-JSON payload — the whole
/// record, with the RDF block included as one of its fields. The RDF
/// payload (quads + `update_id` + epoch) covers only the lossy RDF
/// projection, so it is no longer produced here; signatures in that
/// legacy scheme remain verifiable on import, labelled as RDF-only.
#[cfg(test)]
pub fn sign_record(record: &mut MeshRecord, key_path: &Path) -> Result<(), String> {
    let (pkey, did, pubkey) = crate::did::load_or_generate_keypair(key_path)?;
    sign_record_with_keypair(record, &pkey, &did, &pubkey)
}

/// Sign a [`MeshRecord`] in place with an already-loaded keypair — the
/// seal [`apply_one`] applies with the keypair its early gate loaded and
/// probe-signed with, so the gate and the seal always act on the same
/// key. Behaviour is identical to a fresh load of that keypair in
/// `sign_record`.
fn sign_record_with_keypair(
    record: &mut MeshRecord,
    pkey: &openssl::pkey::PKey<openssl::pkey::Private>,
    did: &str,
    pubkey: &[u8],
) -> Result<(), String> {
    record.signer_did = Some(did.to_string());
    record.public_key = Some(hex::encode(pubkey));
    record.signature = None;
    // Stamp the scheme BEFORE computing the payload: the field is part of the
    // signed bytes, so a v2 record cannot be downgraded by stripping it (or
    // the ordering metadata it protects) without breaking verification.
    record.signature_scheme = Some(super::record::SIGNATURE_SCHEME_WHOLE_RECORD_V2);
    let val = signing_value(record)?;
    let payload = crate::did::canonical_signing_bytes(&val)?;
    let sig = crate::did::sign(&payload, pkey)?;
    record.signature = Some(crate::did::encode_base64(&sig));
    Ok(())
}

/// The canonical-JSON value a mesh signature covers: the whole record,
/// ordering metadata (`bus_generation`, `applied_origins`) included.
///
/// Those two fields were excluded from the v1 scheme so a peer running the
/// previous implementation could still verify a record: it drops unknown
/// fields on deserialize and reconstructs the payload without them. The cost
/// was that neither field was authenticated, so a tampered generation or
/// watermark rode along under a valid signature. They are covered now;
/// [`legacy_signing_value`] survives only to verify old signatures.
pub(crate) fn signing_value(record: &MeshRecord) -> Result<serde_json::Value, String> {
    serde_json::to_value(record).map_err(|e| e.to_string())
}

/// The pre-hardening v1 signing value: `bus_generation`,
/// `applied_origins`, and `signature_scheme` removed.
///
/// Verification may fall back to it only for records that are not stamped
/// `signature_scheme: 2`, and the outcome is labelled
/// [`crate::synaptic_mesh::import::SignatureDisposition::VerifiedLegacyV1`]:
/// the stripped fields are unauthenticated legacy hints. Never sign with it.
pub(crate) fn legacy_signing_value(record: &MeshRecord) -> Result<serde_json::Value, String> {
    // J4: an unknown scheme must never be offered the legacy payload.
    if let Some(scheme) = record.signature_scheme {
        if scheme != crate::synaptic_mesh::record::SIGNATURE_SCHEME_WHOLE_RECORD_V2
            && scheme != crate::synaptic_mesh::record::SIGNATURE_SCHEME_LEGACY_V1
        {
            return Err(format!("unknown signature_scheme {scheme}"));
        }
    }
    let mut val = serde_json::to_value(record).map_err(|e| e.to_string())?;
    if let Some(object) = val.as_object_mut() {
        object.remove("bus_generation");
        object.remove("applied_origins");
        // A record explicitly stamped v1 serialises the stamp; the original v1
        // signer had no such field, so it must be stripped to reproduce its
        // payload.
        object.remove("signature_scheme");
    }
    Ok(val)
}

/// Compress a batch of mesh records with zstd for bundle transport.
/// Used by `write_compressed_bundle` under the drain-time
/// `NEUROSTRATA_MESH_BUNDLE_ZSTD` opt-in and the bundle round-trip tests.
pub fn compress_record_bundle(records: &[MeshRecord], level: i32) -> Result<Vec<u8>, String> {
    let json_bytes = serde_json::to_vec(records).map_err(|e| e.to_string())?;
    crate::compression::zstd::compress_mesh_bundle_with_level(&json_bytes, level)
        .map_err(|e| e.to_string())
}

/// Write a compressed bundle to `<bundles_dir>/<bundle_name>.bundle.zst`.
/// `bundles_dir` is the target directory directly (the mesh worker passes
/// `<mesh_root>/bundles`).
pub fn write_compressed_bundle(
    bundles_dir: &Path,
    bundle_name: &str,
    records: &[MeshRecord],
) -> Result<PathBuf, String> {
    let bytes = compress_record_bundle(records, 3)?;
    std::fs::create_dir_all(bundles_dir).map_err(|e| e.to_string())?;
    let path = bundles_dir.join(format!("{}.bundle.zst", bundle_name));
    std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Rebuild the canonical RDF block from a MeshRecord after lifecycle mutation.
/// Uses the existing block only to preserve content/relationships (all come
/// from the record itself); the lifecycle fields are taken from the record.
pub(super) fn rebuild_rdf_block(record: &MeshRecord, existing: &RdfBlock) -> Option<RdfBlock> {
    let id_str = record.id.to_string();
    let namespace = &record.namespace;
    let memory_type = &record.memory_type;
    let state_str = format!("{:?}", record.lifecycle.state).to_lowercase();
    let created_at_str = record.lifecycle.created_at.to_rfc3339();
    let created_by = &record.lifecycle.created_by;
    let superseded_by_str = record
        .lifecycle
        .superseded_by
        .as_ref()
        .map(|u| u.to_string());
    let archived_at_str = record
        .lifecycle
        .archived_at
        .as_ref()
        .map(|dt| dt.to_rfc3339());
    // Tombstone the update stamp for an archive: the archive op IS the
    // tombstoning event (the update timestamp), and an already-present
    // tombstone wins.
    let tombstoned_at = if record.lifecycle.state == LifecycleState::Archived {
        record
            .lifecycle
            .archived_at
            .or(record.lifecycle.tombstoned_at)
    } else {
        record.lifecycle.tombstoned_at
    };
    let tombstoned_at_str = tombstoned_at.as_ref().map(|dt| dt.to_rfc3339());
    let content_str = match &record.content {
        Value::String(s) => s.clone(),
        _ => serde_json::to_string(&record.content).unwrap_or_default(),
    };
    let eligibility = record.metadata.get("eligibility").and_then(|v| v.as_str());
    let source = record.metadata.get("source").and_then(|v| v.as_str());
    let tags: Vec<String> = record
        .metadata
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let concept_iri = record.metadata.get("concept_iri").and_then(|v| v.as_str());
    let rdf_relationships: Vec<(String, String)> = record
        .relationships
        .iter()
        .map(|r| (r.kind.clone(), r.target.to_string()))
        .collect();
    let update_id_str = record.update_id.to_string();
    let epoch = record.origin_mesh_epoch;
    let trust_val = format!("{:?}", record.trust).to_lowercase();
    // Procedure fields: read from content definition if procedure
    let (trigger, initial_fires, valid_to, rehearsal_script) = if record.memory_type == "procedure"
    {
        if let Some(def) = record.content.as_object() {
            let trig = def
                .get("trigger")
                .and_then(|v| v.as_str())
                .map(String::from);
            let fires = def.get("remaining_fires_initial").and_then(|v| v.as_i64());
            let vt = def
                .get("valid_to")
                .and_then(|v| v.as_str())
                .map(String::from);
            let rs = def
                .get("rehearsal_script")
                .and_then(|v| v.as_str())
                .map(String::from);
            (trig, fires, vt, rs)
        } else {
            (None, None, None, None)
        }
    } else {
        (None, None, None, None)
    };

    let (nquads_text, digest_str) = build_mesh_canonical_nquads(
        &id_str,
        namespace,
        memory_type,
        &state_str,
        &created_at_str,
        created_by,
        superseded_by_str.as_deref(),
        archived_at_str.as_deref(),
        tombstoned_at_str.as_deref(),
        &content_str,
        eligibility,
        source,
        &tags,
        concept_iri,
        &rdf_relationships,
        &update_id_str,
        epoch,
        &trust_val,
        trigger.as_deref(),
        initial_fires,
        valid_to.as_deref(),
        rehearsal_script.as_deref(),
        MeshOrderingMeta {
            bus_generation: record.bus_generation,
            bus_seq: record.bus_seq,
            applied_origins: &record.applied_origins,
        },
    );
    Some(RdfBlock {
        // The rebuilt block retains the existing block's schema/format
        // identifiers — a rebuilt block is the same projection, refreshed.
        schema: existing.schema.clone(),
        format: existing.format.clone(),
        canonical_hash: digest_str,
        quads: nquads_text,
    })
}

/// Resolve a record's UUID for SynapticMesh storage. Plain UUIDs parse directly;
/// deterministic non-UUID taxonomy row IDs (`thesis-v*`, `concept-*-v*`) map
/// deterministically via UUIDv5 over `neurostrata:taxonomy:{namespace}:{raw_id}`.
pub fn parse_or_derive_mesh_uuid(namespace: &str, memory_type: &str, raw_id: &str) -> Option<Uuid> {
    let trimmed = raw_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(u) = Uuid::parse_str(trimmed) {
        Some(u)
    } else if matches!(memory_type, "thesis" | "concept") {
        Some(Uuid::new_v5(
            &Uuid::NAMESPACE_OID,
            format!("neurostrata:taxonomy:{namespace}:{trimmed}").as_bytes(),
        ))
    } else {
        None
    }
}

/// The record's `metadata` object: the spec's curated subset. Eligibility is
/// always present (defaulting to `private`); `source` and `tags` are carried
/// through when the memory declares them. Everything else — runtime counters,
/// structural pointers, access counts — stays local.
fn projected_metadata(metadata: &Value) -> Value {
    let mut out = serde_json::Map::new();
    let eligibility = metadata
        .get("eligibility")
        .and_then(|v| v.as_str())
        .unwrap_or("private");
    out.insert("eligibility".to_string(), json!(eligibility));
    if let Some(source) = metadata.get("source") {
        out.insert("source".to_string(), source.clone());
    }
    if let Some(tags) = metadata.get("tags") {
        out.insert("tags".to_string(), tags.clone());
    }
    // concept_iri is shareable (alignment across namespaces); domain/aliases stay private.
    if let Some(concept_iri) = metadata.get("concept_iri") {
        out.insert("concept_iri".to_string(), concept_iri.clone());
    }
    // Carry structured Project Thesis and SKOS Concept payloads when explicitly shareable.
    let is_taxonomy = metadata.get("thesis").is_some() || metadata.get("concept").is_some();
    if let Some(thesis) = metadata.get("thesis") {
        out.insert("thesis".to_string(), thesis.clone());
    }
    if let Some(tv) = metadata.get("thesis_version") {
        out.insert("thesis_version".to_string(), tv.clone());
    }
    if let Some(concept) = metadata.get("concept") {
        out.insert("concept".to_string(), concept.clone());
    }
    if let Some(cv) = metadata.get("concept_version") {
        out.insert("concept_version".to_string(), cv.clone());
    }
    if is_taxonomy {
        for key in ["domain", "valid_from", "valid_to", "supersedes"] {
            if let Some(val) = metadata.get(key) {
                out.insert(key.to_string(), val.clone());
            }
        }
    }
    // Shareable kinetic action_type definitions carry their declarative schema;
    // action_receipt is strictly private and never projected onto mesh records.
    if let Some(action_type) = metadata.get("action_type") {
        out.insert("action_type".to_string(), action_type.clone());
    }
    Value::Object(out)
}

/// The procedure record's `content` is the DEFINITION, never the runtime
/// state. The node's current `remaining_fires` is exported as the definition's
/// `remaining_fires_initial` — the budget an importing node starts fresh at.
/// Runtime counters (`remaining_fires`, `performance_count`,
/// `last_performed_at`, `last_episodic_pointer`) are NEVER written.
fn procedure_definition(entry: &OutboxEntry) -> Value {
    json!({
        "trigger": entry.metadata.get("trigger").cloned().unwrap_or(Value::Null),
        "remaining_fires_initial": entry.metadata.get("remaining_fires").cloned().unwrap_or(Value::Null),
        "valid_to": entry.metadata.get("valid_to").cloned().unwrap_or(Value::Null),
        "rehearsal_script": entry.content,
    })
}

/// The trust field for an exported record. Foreign-origin rows are skipped, so
/// every published record is locally-authored (`trusted`); an explicit
/// `metadata.trust` is honoured if present.
fn trust_from(metadata: &Value) -> Trust {
    match metadata.get("trust").and_then(|v| v.as_str()) {
        Some("untrusted") => Trust::Untrusted,
        Some("promoted") => Trust::Promoted,
        _ => Trust::Trusted,
    }
}

fn created_at(entry: &OutboxEntry) -> DateTime<Utc> {
    DateTime::from_timestamp(entry.ts, 0).unwrap_or_else(|| {
        tracing::warn!(
            "invalid outbox entry timestamp {}; falling back to Utc::now()",
            entry.ts
        );
        Utc::now()
    })
}

/// The archive timestamp: the tombstone the archive handler wrote, falling
/// back to the dispatcher timestamp when it is absent.
fn archived_at(entry: &OutboxEntry) -> Option<DateTime<Utc>> {
    entry
        .metadata
        .get("archived_at")
        .and_then(|v| v.as_i64())
        .and_then(|ts| DateTime::from_timestamp(ts, 0))
        .or_else(|| DateTime::from_timestamp(entry.ts, 0))
}

/// The on-disk path for a record: `<root>/<namespace>/memories/<id>.json`, or
/// `procedures/<id>.json` for procedures.
fn record_path(mesh: &MeshStorage, record: &MeshRecord) -> PathBuf {
    let subdir = if record.memory_type == "procedure" {
        "procedures"
    } else {
        "memories"
    };
    mesh.root()
        .join(&record.namespace)
        .join(subdir)
        .join(format!("{}.json", record.id))
}

/// Atomically write a record: pretty JSON + newline to a tmp file, then
/// rename over the target. `git diff`-friendly and crash-safe.
fn write_record(path: &Path, record: &MeshRecord) -> Result<(), String> {
    let dir = path
        .parent()
        .ok_or_else(|| format!("record path {} has no parent", path.display()))?;
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("record dir {} could not be created: {e}", dir.display()))?;
    let json = serde_json::to_string_pretty(record)
        .map_err(|e| format!("record could not be serialised: {e}"))?;
    let tmp = dir.join(format!(".{}.tmp", record.id));
    std::fs::write(&tmp, format!("{json}\n"))
        .map_err(|e| format!("record tmp {} could not be written: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .map_err(|e| format!("record rename to {} failed: {e}", path.display()))?;
    Ok(())
}

/// Read + parse the existing record file, if any. `Ok(None)` for a missing or
/// corrupt file — a corrupt file is overwritten by the fresh write (recovery),
/// never left to block the drain forever.
fn load_existing(path: &Path) -> Result<Option<MeshRecord>, String> {
    // A directory where a record file belongs is not an error here: treat it
    // as absent so the apply proceeds and the tmp->rename below fails loudly
    // (the fault-injection test leans on exactly that ordering) instead of
    // blocking the drain at the read stage.
    if path.is_dir() {
        return Ok(None);
    }
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("record {} could not be read: {e}", path.display())),
    };
    match serde_json::from_str(&text) {
        Ok(record) => Ok(Some(record)),
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "ignoring corrupt synaptic mesh record JSON"
            );
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synaptic_mesh::import::{verify_record_signature, SignatureDisposition};
    use crate::synaptic_mesh::outbox::outbox_dir_for;
    use std::process::Command;

    fn scratch(tag: &str) -> PathBuf {
        // Canonicalise the base first: the outbox refuses a symlinked ancestor
        // by design, and macOS resolves the default temp root (/var) through a
        // symlink to /private/var, which would panic every fixture here.
        let base =
            std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        let dir = base.join(format!(
            "neurostrata-mesh-worker-{}-{}-{}",
            std::process::id(),
            tag,
            Uuid::now_v7()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A fresh mesh checkout + its outbox, under one scratch base.
    fn fixture(tag: &str, remote: Option<&str>) -> (MeshStorage, Outbox) {
        let base = scratch(tag);
        let mesh =
            MeshStorage::init(&base, "node-fixture", "team", &["ns".to_string()], remote).unwrap();
        let outbox = Outbox::open(&outbox_dir_for(mesh.root())).unwrap();
        (mesh, outbox)
    }

    fn git_count(root: &Path) -> usize {
        let out = Command::new("git")
            .args(["rev-list", "--count", "HEAD"])
            .current_dir(root)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git rev-list failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    /// `git_count` for the fault test: counts every commit on all refs, `0`
    /// when the checkout has no commit yet (a file-step failure MUST leave
    /// the checkout exactly where the fixture started, possibly with no HEAD).
    fn git_count_or_zero(root: &Path) -> usize {
        let out = Command::new("git")
            .args(["rev-list", "--count", "--all"])
            .current_dir(root)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git rev-list failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    /// Run one git subcommand in `root`, assert success, return its
    /// trimmed stdout. Sibling of `git_count` for the bundle tests.
    fn git_out(root: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// Whether `git check-ignore` accepts `rel_path` in `root`.
    fn git_check_ignore(root: &Path, rel_path: &str) -> bool {
        Command::new("git")
            .args(["check-ignore", "--quiet", rel_path])
            .current_dir(root)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap()
            .status
            .success()
    }

    /// Every `.bundle.zst` file anywhere under `root` (the `.git` tree is
    /// skipped — it never holds one, and walking it is noise).
    fn bundle_files_under(root: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    if path.file_name().map(|n| n != ".git").unwrap_or(true) {
                        stack.push(path);
                    }
                } else if path
                    .file_name()
                    .map(|n| n.to_string_lossy().ends_with(".bundle.zst"))
                    .unwrap_or(false)
                {
                    found.push(path);
                }
            }
        }
        found.sort();
        found
    }

    /// The bundle opt-in is read by every `drain_once` call process-wide,
    /// so bundle tests serialise on this lock and restore the variable
    /// afterwards (see `BundleEnvGuard`).
    static BUNDLE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// RAII guard: holds `BUNDLE_ENV_LOCK` and sets
    /// `NEUROSTRATA_MESH_BUNDLE_ZSTD=1` for its whole lifetime, restoring
    /// the prior value (set back, or removed when there was none) on drop.
    /// A poisoned lock is recovered rather than cascading the failure.
    struct BundleEnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        prior: Option<std::ffi::OsString>,
    }

    impl BundleEnvGuard {
        fn new() -> Self {
            let lock = BUNDLE_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let prior = std::env::var_os("NEUROSTRATA_MESH_BUNDLE_ZSTD");
            std::env::set_var("NEUROSTRATA_MESH_BUNDLE_ZSTD", "1");
            Self { _lock: lock, prior }
        }
    }

    impl Drop for BundleEnvGuard {
        fn drop(&mut self) {
            match &self.prior {
                Some(value) => std::env::set_var("NEUROSTRATA_MESH_BUNDLE_ZSTD", value),
                None => std::env::remove_var("NEUROSTRATA_MESH_BUNDLE_ZSTD"),
            }
        }
    }

    /// A `created` entry for a shareable `rule`.
    fn created(id: &str, metadata: serde_json::Value) -> OutboxEntry {
        OutboxEntry {
            stable_op_id: Uuid::now_v7(),
            op: OP_CREATED.to_string(),
            id: id.to_string(),
            namespace: "ns".to_string(),
            memory_type: "rule".to_string(),
            content: "the memory text".to_string(),
            metadata,
            superseded_by: None,
            ts: 1_700_000_000,
            epoch: 1,
            bus_seq: None,
            bus_key: None,
        }
    }

    fn shareable_metadata() -> serde_json::Value {
        json!({ "eligibility": "shareable", "source": "owner 2026-10-11" })
    }

    /// Rewrite the on-disk manifest to a new `epoch`, commit it (the local
    /// half of an epoch migration), and reopen the mesh so its cached manifest
    /// reflects the new epoch. Mirrors `import.rs`'s test helper.
    fn reopen_with_epoch(mesh: &MeshStorage, epoch: u32) -> MeshStorage {
        let mut manifest = mesh.manifest().clone();
        manifest.epoch = epoch;
        let json = serde_json::to_string_pretty(&manifest).unwrap();
        std::fs::write(
            mesh.root().join(super::super::storage::MANIFEST_FILE_NAME),
            format!("{json}\n"),
        )
        .unwrap();
        mesh.commit_all("epoch migration", "node-fixture").unwrap();
        MeshStorage::open(mesh.root()).unwrap()
    }

    #[test]
    fn a_created_mutation_writes_a_record_that_round_trips() {
        let (mesh, outbox) = fixture("roundtrip", None);
        let id = Uuid::now_v7();
        let entry = created(&id.to_string(), shareable_metadata());
        outbox.append(&entry).unwrap();

        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(report.applied, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.committed);

        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{id}.json"));
        let text = std::fs::read_to_string(&path).expect("the record file must exist");
        let record: MeshRecord =
            serde_json::from_str(&text).expect("the file parses as MeshRecord");
        assert_eq!(record.schema_version, MESH_RECORD_SCHEMA_VERSION);
        assert_eq!(record.id, id);
        assert_eq!(record.namespace, "ns");
        assert_eq!(record.memory_type, "rule");
        assert_eq!(record.lifecycle.state, LifecycleState::Active);
        assert_eq!(record.lifecycle.created_by, "node-author");
        assert_eq!(record.content, json!("the memory text"));
        assert_eq!(record.metadata["eligibility"], json!("shareable"));
        assert_eq!(record.metadata["source"], json!("owner 2026-10-11"));
        assert_eq!(record.update_id, entry.stable_op_id);
        assert_eq!(record.origin_mesh_epoch, 1);
        assert_eq!(record.trust, Trust::Trusted);
    }

    #[test]
    fn a_stale_durable_sequence_cannot_overwrite_a_newer_record() {
        let (mesh, outbox) = fixture("stale-durable-seq", None);
        let id = Uuid::now_v7();
        // The newer operation first: `OP_ARCHIVED` at bus sequence 20, with a
        // deterministic UUIDv5 revision id (as a durable emit produces).
        let mut newer = created(&id.to_string(), shareable_metadata());
        newer.op = OP_ARCHIVED.to_string();
        newer.bus_seq = Some(20);
        newer.stable_op_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"20:retire");
        outbox.append(&newer).unwrap();
        drain_once(&outbox, &mesh, "node-author").unwrap();

        // A replay of an older sequence arrives with a UUIDv7 id that sorts
        // ABOVE the v5 id. Revision-id ordering would roll the record back.
        let mut stale = created(&id.to_string(), shareable_metadata());
        stale.bus_seq = Some(3);
        stale.stable_op_id = Uuid::from_bytes([
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x7F, 0xFF, 0xBF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF,
        ]);
        outbox.append(&stale).unwrap();
        let report = drain_once(&outbox, &mesh, "node-author").unwrap();

        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{id}.json"));
        let record: MeshRecord =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            record.lifecycle.state,
            LifecycleState::Archived,
            "the older replay must not overwrite the newer archive"
        );
        assert_eq!(report.applied, 0, "the stale entry is consumed as a no-op");
    }

    #[test]
    fn a_second_drain_is_a_no_op() {
        let (mesh, outbox) = fixture("second-drain", None);
        let id = Uuid::now_v7();
        outbox
            .append(&created(&id.to_string(), shareable_metadata()))
            .unwrap();

        drain_once(&outbox, &mesh, "node-author").unwrap();
        let second = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(second.pending_seen, 0);
        assert_eq!(second.applied, 0);
        assert!(!second.committed, "nothing to commit on an empty drain");
        assert_eq!(git_count(mesh.root()), 1, "still exactly one commit");
    }

    #[test]
    fn a_pending_entry_applies_on_the_next_drain_after_a_crash() {
        let (mesh, outbox) = fixture("crash-before-drain", None);
        let id = Uuid::now_v7();
        outbox
            .append(&created(&id.to_string(), shareable_metadata()))
            .unwrap();

        // Simulate "crash before the drain ever ran": nothing drained, and the
        // mesh file must not exist yet.
        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{id}.json"));
        assert!(!path.exists(), "the mesh has not exported yet");

        drain_once(&outbox, &mesh, "node-author").unwrap();
        assert!(
            path.exists(),
            "the next drain applies the pending entry — nothing lost"
        );
    }

    #[test]
    fn a_crash_between_rename_and_mark_committed_retries_idempotently() {
        let (mesh, outbox) = fixture("crash-rename-commit", None);
        let id = Uuid::now_v7();
        let entry = created(&id.to_string(), shareable_metadata());
        outbox.append(&entry).unwrap();

        drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(git_count(mesh.root()), 1);

        // Simulate the crash state: the file + commit landed, but the WAL was
        // never compacted (mark-committed did not run), so the entry is still
        // pending. Re-appending the same entry reconstructs that state.
        outbox.append(&entry).unwrap();
        let retry = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(retry.applied, 0);
        assert_eq!(
            retry.already_applied, 1,
            "the retry recognises the same update_id"
        );
        assert!(
            !retry.committed,
            "byte-identical output must not be a second commit"
        );
        assert_eq!(git_count(mesh.root()), 1, "no duplicate commit");
    }

    #[test]
    fn a_batch_produces_one_git_commit() {
        let (mesh, outbox) = fixture("batch", None);
        for _ in 0..3 {
            outbox
                .append(&created(&Uuid::now_v7().to_string(), shareable_metadata()))
                .unwrap();
        }
        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(report.applied, 3);
        assert!(report.committed);
        assert_eq!(git_count(mesh.root()), 1, "three records in one commit");

        let out = Command::new("git")
            .args(["log", "--format=%s"])
            .current_dir(mesh.root())
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains("synaptic-mesh: 3 record(s)"));
    }

    #[test]
    fn a_foreign_origin_row_is_skipped_never_re_exported() {
        let (mesh, outbox) = fixture("foreign", None);
        let id = Uuid::now_v7();
        let mut metadata = shareable_metadata();
        metadata["mesh"] = json!({ "mesh_id": "imported-from-peer" });
        outbox.append(&created(&id.to_string(), metadata)).unwrap();

        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(report.skipped, 1);
        assert_eq!(report.applied, 0);
        assert!(!report.committed);

        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{id}.json"));
        assert!(!path.exists(), "the imported row must not be re-exported");
        assert_eq!(
            outbox.pending().unwrap().len(),
            0,
            "the skip is consumed, not retried"
        );
    }

    #[test]
    fn a_procedure_record_omits_the_runtime_counters() {
        let (mesh, outbox) = fixture("procedure", None);
        let id = Uuid::now_v7();
        let entry = OutboxEntry {
            stable_op_id: Uuid::now_v7(),
            op: OP_CREATED.to_string(),
            id: id.to_string(),
            namespace: "ns".to_string(),
            memory_type: "procedure".to_string(),
            content: "when editing, run the formatter".to_string(),
            metadata: json!({
                "eligibility": "shareable",
                "trigger": "before-edit",
                "remaining_fires": 5,
                "valid_to": 1_800_000_000_i64,
                "performance_count": 2,
                "last_performed_at": 1_700_000_000_i64,
            }),
            superseded_by: None,
            ts: 1_700_000_000,
            epoch: 1,
            bus_seq: None,
            bus_key: None,
        };
        outbox.append(&entry).unwrap();

        drain_once(&outbox, &mesh, "node-author").unwrap();
        let path = mesh
            .root()
            .join("ns")
            .join("procedures")
            .join(format!("{id}.json"));
        let text = std::fs::read_to_string(&path).expect("the definition file exists");
        let record: MeshRecord = serde_json::from_str(&text).unwrap();

        assert_eq!(record.memory_type, "procedure");
        let def = record.content;
        assert_eq!(def["trigger"], json!("before-edit"));
        assert_eq!(
            def["remaining_fires_initial"],
            json!(5),
            "the initial budget is the definition's"
        );
        assert_eq!(def["valid_to"], json!(1_800_000_000_i64));
        assert_eq!(
            def["rehearsal_script"],
            json!("when editing, run the formatter")
        );

        // The runtime counters never leave the node — in the definition object
        // OR anywhere in the serialised record.
        assert!(def.get("remaining_fires").is_none());
        assert!(def.get("performance_count").is_none());
        assert!(def.get("last_performed_at").is_none());
        assert!(def.get("last_episodic_pointer").is_none());
        assert!(
            !text.contains("performance_count"),
            "counters must not leak: {text}"
        );
        assert!(
            !text.contains("last_performed_at"),
            "counters must not leak: {text}"
        );
    }

    #[test]
    fn an_unreachable_remote_does_not_stop_the_drain() {
        let (mesh, outbox) = fixture(
            "unreachable",
            Some("https://unreachable.invalid/team/mesh.git"),
        );
        let id = Uuid::now_v7();
        outbox
            .append(&created(&id.to_string(), shareable_metadata()))
            .unwrap();

        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(report.applied, 1, "the worker never touches the network");
        assert!(report.committed);
        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{id}.json"));
        assert!(path.exists());
    }

    #[test]
    fn eligibility_absenting_or_private_is_not_published_shareable_is() {
        let (mesh, outbox) = fixture("eligibility", None);

        let shareable_id = Uuid::now_v7();
        outbox
            .append(&created(
                &shareable_id.to_string(),
                json!({ "eligibility": "shareable" }),
            ))
            .unwrap();
        let private_id = Uuid::now_v7();
        outbox
            .append(&created(
                &private_id.to_string(),
                json!({ "eligibility": "private" }),
            ))
            .unwrap();
        let absent_id = Uuid::now_v7();
        outbox
            .append(&created(&absent_id.to_string(), json!({})))
            .unwrap();

        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(report.applied, 1, "only the shareable record is written");
        assert_eq!(
            report.skipped, 2,
            "private and absent-eligibility are skipped"
        );
        assert!(report.committed);

        let dir = mesh.root().join("ns").join("memories");
        assert!(dir.join(format!("{shareable_id}.json")).exists());
        assert!(!dir.join(format!("{private_id}.json")).exists());
        assert!(!dir.join(format!("{absent_id}.json")).exists());
    }

    /// Wiring-level egress test (task 1ypd / panel C3 R6.4): drive the REAL
    /// `drain_once` path — not `is_shareable_memory_type` directly — with a
    /// receipt-shaped row, a non-shareable row, and a legitimate shareable row.
    /// Only the last may cross into the mesh checkout.
    #[test]
    fn mesh_drain_egress_does_not_export_receipt_or_nonshareable_rows() {
        let (mesh, outbox) = fixture("egress-wiring", None);

        // (a) receipt-shaped row: `action_receipt` is non-shareable even with
        // eligibility:shareable — the type gate must stop it at drain time.
        let receipt_id = Uuid::now_v7();
        let mut receipt_entry = created(
            &receipt_id.to_string(),
            json!({
                "eligibility": "shareable",
                "event_id": "evt-must-not-escape",
                "query_digest": "digest-must-not-escape"
            }),
        );
        receipt_entry.memory_type = "action_receipt".to_string();
        receipt_entry.content = "evt-must-not-escape secret query".to_string();
        outbox.append(&receipt_entry).unwrap();

        // (a2) a second, distinctly-typed non-shareable row.
        let task_id = Uuid::now_v7();
        let mut task_entry = created(&task_id.to_string(), shareable_metadata());
        task_entry.memory_type = "task".to_string();
        outbox.append(&task_entry).unwrap();

        // (b) the legitimate shareable row.
        let shareable_id = Uuid::now_v7();
        outbox
            .append(&created(&shareable_id.to_string(), shareable_metadata()))
            .unwrap();

        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(
            report.applied, 1,
            "only the legitimate shareable row crosses"
        );
        assert_eq!(
            report.skipped, 2,
            "receipt + non-shareable rows are skipped"
        );
        assert!(report.committed);

        let dir = mesh.root().join("ns").join("memories");
        let mut exported: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".json"))
            .collect();
        exported.sort();
        assert_eq!(exported, vec![format!("{shareable_id}.json")]);
        assert!(!dir.join(format!("{receipt_id}.json")).exists());
        assert!(!dir.join(format!("{task_id}.json")).exists());

        // The crossing record is the real one and carries no receipt content.
        let text = std::fs::read_to_string(dir.join(format!("{shareable_id}.json"))).unwrap();
        assert!(!text.contains("evt-must-not-escape"));
        assert!(!text.contains("query_digest"));
    }

    #[test]
    fn a_superseded_entry_records_the_lifecycle_and_successor() {
        let (mesh, outbox) = fixture("superseded", None);
        let old_id = Uuid::now_v7();
        let new_id = Uuid::now_v7();
        let entry = OutboxEntry {
            stable_op_id: Uuid::now_v7(),
            op: OP_SUPERSEDED.to_string(),
            id: old_id.to_string(),
            namespace: "ns".to_string(),
            memory_type: "rule".to_string(),
            content: "old text".to_string(),
            metadata: shareable_metadata(),
            superseded_by: Some(new_id.to_string()),
            ts: 1_700_000_000,
            epoch: 1,
            bus_seq: None,
            bus_key: None,
        };
        outbox.append(&entry).unwrap();

        drain_once(&outbox, &mesh, "node-author").unwrap();
        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{old_id}.json"));
        let record: MeshRecord =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(record.lifecycle.state, LifecycleState::Superseded);
        assert_eq!(record.lifecycle.superseded_by, Some(new_id));
    }

    #[test]
    fn an_archived_entry_records_the_lifecycle_and_tombstone() {
        let (mesh, outbox) = fixture("archived", None);
        let id = Uuid::now_v7();
        let entry = OutboxEntry {
            stable_op_id: Uuid::now_v7(),
            op: OP_ARCHIVED.to_string(),
            id: id.to_string(),
            namespace: "ns".to_string(),
            memory_type: "rule".to_string(),
            content: "text".to_string(),
            metadata: json!({ "eligibility": "shareable", "archived_at": 1_700_000_000_i64 }),
            superseded_by: None,
            ts: 1_700_000_000,
            epoch: 1,
            bus_seq: None,
            bus_key: None,
        };
        outbox.append(&entry).unwrap();

        drain_once(&outbox, &mesh, "node-author").unwrap();
        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{id}.json"));
        let record: MeshRecord =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(record.lifecycle.state, LifecycleState::Archived);
        assert!(record.lifecycle.archived_at.is_some());
    }

    #[test]
    fn a_file_rename_fault_keeps_the_entry_pending_until_the_fault_clears() {
        let (mesh, outbox) = fixture("rename-fault", None);
        let id = Uuid::now_v7();
        let entry = created(&id.to_string(), shareable_metadata());
        outbox.append(&entry).unwrap();
        let before = git_count_or_zero(mesh.root());

        // Fault: pre-create the record's target path as a DIRECTORY, so the
        // tmp->rename step of the file write fails (rename(2) cannot replace
        // a directory with a file). Everything before the rename succeeds:
        // the entry is read, classified, the tmp JSON is written.
        let dir = mesh.root().join("ns").join("memories");
        let target = dir.join(format!("{id}.json"));
        std::fs::create_dir_all(&target).unwrap();

        let err = drain_once(&outbox, &mesh, "node-author").unwrap_err();
        assert!(
            err.contains("record rename"),
            // The fixture tag "rename-fault" lives in the path, so a loose
            // `contains("rename")` would also pass a READ-stage failure;
            // only the tmp->rename step's message says "record rename".
            "the failure must be the tmp->rename step, not an earlier stage"
        );

        // Ordering — the WAL compaction must NOT have run: the entry stays
        // pending, and no git commit was authored for a batch that failed.
        assert_eq!(
            outbox.pending().unwrap().len(),
            1,
            "mark_committed must not be reached"
        );
        assert_eq!(
            git_count_or_zero(mesh.root()),
            before,
            "no commit when the file step fails"
        );
        assert!(!target.is_file(), "the record file never landed");

        // The fault clears: the next drain applies cleanly — the pending
        // entry is replayed, exactly one mesh file exists, exactly one commit.
        std::fs::remove_dir(&target).unwrap();
        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(report.applied, 1);
        assert!(report.committed);
        assert_eq!(
            outbox.pending().unwrap().len(),
            0,
            "the drain consumed the entry"
        );
        assert_eq!(
            git_count(mesh.root()),
            before + 1,
            "exactly one commit was authored"
        );
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "exactly one file in the dir"
        );
        assert!(target.is_file());
    }

    #[test]
    fn a_lifecycle_transition_preserves_the_origin_fields() {
        let (mesh, outbox) = fixture("origin-preserved", None);
        let id = Uuid::now_v7();

        // Create, then archive the same record.
        outbox
            .append(&created(&id.to_string(), shareable_metadata()))
            .unwrap();
        drain_once(&outbox, &mesh, "node-author").unwrap();

        let archive = OutboxEntry {
            stable_op_id: Uuid::now_v7(),
            op: OP_ARCHIVED.to_string(),
            id: id.to_string(),
            namespace: "ns".to_string(),
            memory_type: "rule".to_string(),
            content: "text".to_string(),
            metadata: json!({ "eligibility": "shareable", "archived_at": 1_700_000_100_i64 }),
            superseded_by: None,
            ts: 1_700_000_100,
            epoch: 1,
            bus_seq: None,
            bus_key: None,
        };
        outbox.append(&archive).unwrap();
        drain_once(&outbox, &mesh, "node-author").unwrap();

        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{id}.json"));
        let record: MeshRecord =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(record.lifecycle.state, LifecycleState::Archived);
        assert_eq!(
            record.lifecycle.created_at,
            DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            "created_at does not drift across a lifecycle transition"
        );
        assert_eq!(record.lifecycle.created_by, "node-author");
        assert_eq!(
            record.origin_mesh_epoch, 1,
            "origin epoch is preserved across transitions"
        );
    }

    // ---- slice F4: publish-side epoch quarantine ---------------------------
    //
    // Spec §"Deletion & erasure": the mesh-worker must refuse to publish a
    // record born in an older epoch than the mesh's current one — the
    // publish-side twin of `import::epoch_gate`. A stale entry is quarantined
    // (named, left pending) rather than drained into the new epoch; a
    // current-epoch entry drains exactly as it always has.

    /// An entry captured at epoch 1, drained after a migration to epoch 2, is
    /// quarantined: no file write, a named report line, and the entry STAYS
    /// pending for operator inspection (never consumed).
    #[test]
    fn a_stale_epoch_entry_is_quarantined_named_and_stays_pending() {
        let (mesh, outbox) = fixture("stale-epoch", None);
        let id = Uuid::now_v7();
        let entry = created(&id.to_string(), shareable_metadata()); // epoch 1
        outbox.append(&entry).unwrap();

        // Migrate: manifest epoch 1 -> 2 (the filter-repo purge).
        let mesh = reopen_with_epoch(&mesh, 2);

        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(report.applied, 0, "the stale entry must not publish");
        assert_eq!(report.quarantined, 1, "one entry quarantined: {report:?}");
        assert!(!report.committed, "no commit for a quarantined entry");
        assert_eq!(report.quarantined_entries.len(), 1, "one named line");
        let line = &report.quarantined_entries[0];
        assert!(
            line.contains("epoch 1") && line.contains("manifest epoch 2"),
            "names both epochs: {line}"
        );
        assert!(line.contains(&id.to_string()), "names the entry: {line}");

        // The file was never written.
        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{id}.json"));
        assert!(!path.exists(), "no record file for a quarantined entry");

        // The entry stays pending — NOT consumed — for operator inspection.
        assert_eq!(
            outbox.pending().unwrap().len(),
            1,
            "the quarantined entry stays pending"
        );
    }

    /// An entry captured at the CURRENT epoch drains after a migration — the
    /// publish gate only quarantines OLDER epochs, never current ones.
    #[test]
    fn a_current_epoch_entry_drains_after_an_epoch_migration() {
        let (mesh, outbox) = fixture("current-epoch", None);
        let mesh = reopen_with_epoch(&mesh, 2); // migrate FIRST
        let id = Uuid::now_v7();
        let mut entry = created(&id.to_string(), shareable_metadata());
        entry.epoch = 2; // born after the migration
        outbox.append(&entry).unwrap();

        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(report.applied, 1, "current-epoch entry drains: {report:?}");
        assert_eq!(report.quarantined, 0, "nothing quarantined: {report:?}");
        assert!(report.committed);
        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{id}.json"));
        let record: MeshRecord =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            record.origin_mesh_epoch, 2,
            "stamped with the current epoch"
        );
    }

    /// A mixed batch drains the current-epoch entry (committing it) while the
    /// stale entry is quarantined and LEFT PENDING — the commit step must
    /// never consume a quarantined entry.
    #[test]
    fn a_mixed_batch_quarantines_stale_and_drains_current() {
        let (mesh, outbox) = fixture("mixed-epoch", None);
        let stale_id = Uuid::now_v7();
        let current_id = Uuid::now_v7();
        let stale = created(&stale_id.to_string(), shareable_metadata()); // epoch 1
        outbox.append(&stale).unwrap();
        let mut current = created(&current_id.to_string(), shareable_metadata());
        current.epoch = 2; // born post-migration
        outbox.append(&current).unwrap();

        let mesh = reopen_with_epoch(&mesh, 2);
        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(
            report.applied, 1,
            "only the current entry drains: {report:?}"
        );
        assert_eq!(report.quarantined, 1, "the stale entry is quarantined");
        assert!(report.committed, "the current entry commits");

        let pending = outbox.pending().unwrap();
        assert_eq!(pending.len(), 1, "only the stale entry remains pending");
        assert_eq!(
            pending[0].stable_op_id, stale.stable_op_id,
            "the quarantined entry is the one left pending"
        );
    }

    /// The mesh's PUBLISH path reduces a record's metadata to the curated
    /// envelope — `eligibility`, `source`, `tags` (`projected_metadata`,
    /// above). So a `fact` carrying a declared field such as
    /// `metadata.topology` crosses the mesh as a `fact` RECORD — the type
    /// closure holds and the content travels — while the declared field
    /// itself stays node-local: the wire format is unchanged.
    #[test]
    fn a_published_fact_keeps_the_curated_metadata_envelope() {
        let (mesh, outbox) = fixture("curated-envelope", None);
        let id = Uuid::now_v7();
        let topology = json!({
            "component": "api-gateway",
            "target_system": "ledger-service",
            "channel": "mTLS",
            "credential_boundary": "eu-west-1 VPC",
            "reason": "the ledger accepts traffic only from inside the VPC",
        });
        let entry = OutboxEntry {
            memory_type: "fact".to_string(),
            ..created(
                &id.to_string(),
                json!({
                    "eligibility": "shareable",
                    "source": "owner 2026-10-21",
                    "tags": ["access-topology"],
                    "topology": topology,
                }),
            )
        };
        outbox.append(&entry).unwrap();

        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(report.applied, 1, "the fact is published: {report:?}");
        assert_eq!(report.skipped, 0, "the fact is not skipped: {report:?}");

        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{id}.json"));
        let text = std::fs::read_to_string(&path).expect("the record file must exist");
        let record: MeshRecord =
            serde_json::from_str(&text).expect("the file parses as MeshRecord");

        // The type closure holds: the record is still a `fact`.
        assert_eq!(record.memory_type, "fact");
        // The definition travels.
        assert_eq!(
            record.content,
            json!("the memory text"),
            "the fact's content crosses the mesh"
        );
        // The curated envelope survives...
        assert_eq!(record.metadata["eligibility"], json!("shareable"));
        assert_eq!(record.metadata["source"], json!("owner 2026-10-21"));
        assert_eq!(record.metadata["tags"], json!(["access-topology"]));
        // ...and nothing else does: a declared field is NOT published.
        assert!(
            record.metadata.get("topology").is_none(),
            "the published metadata is the curated envelope: {}",
            record.metadata
        );
    }

    #[test]
    fn apply_one_signs_record_when_signing_key_exists_and_bundle_roundtrip() {
        let (mesh, outbox) = fixture("sign-bundle", None);
        let id = Uuid::now_v7();
        // Pre-create a valid Ed25519 signing key inside the mesh.
        let key_dir = mesh.root().join(".neurostrata-mesh");
        std::fs::create_dir_all(&key_dir).unwrap();
        let key_path = key_dir.join("signing.key");
        let _ = crate::did::load_or_generate_keypair(&key_path).unwrap();

        let entry = created(&id.to_string(), shareable_metadata());
        outbox.append(&entry).unwrap();
        drain_once(&outbox, &mesh, "node-author").unwrap();

        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{id}.json"));
        let text = std::fs::read_to_string(&path).expect("record exists");
        let record: MeshRecord = serde_json::from_str(&text).unwrap();

        // (a) DID-signed when local signing key exists.
        assert!(
            record.signature.as_ref().is_some_and(|s| !s.is_empty()),
            "record must carry a non-empty signature"
        );
        let did = record.signer_did.as_ref().expect("signer_did must be set");
        assert!(
            did.starts_with("did:key:z6Mk"),
            "signer_did should start with did:key:z6Mk, got: {}",
            did
        );

        // (b) Compressed bundle round-trips losslessly.
        let bundle_path = write_compressed_bundle(
            &mesh.root().join("bundles"),
            "test-bundle",
            std::slice::from_ref(&record),
        )
        .unwrap();
        let roundtrip = crate::synaptic_mesh::import::read_compressed_bundle(&bundle_path).unwrap();
        assert_eq!(roundtrip.len(), 1);
        assert_eq!(roundtrip[0], record);

        let loaded = &roundtrip[0];
        assert!(loaded
            .patch
            .as_ref()
            .map(|p| !p.is_empty())
            .unwrap_or(false));
    }

    // ---- issue #46: sign AFTER preservation + RDF rebuild -----------------
    //
    // The signature must cover the final stored form. Before the fix the
    // record was signed first and mutated afterwards (lifecycle origin
    // fields preserved from the existing record, RDF block rebuilt), so a
    // receiver verifying the stored record — `verify_record_signature`,
    // as the import routes call it — saw a mismatch whenever preservation
    // actually changed a signed field.

    /// Pre-create a valid Ed25519 signing key at the mesh's default
    /// signing-key path and return that path.
    fn signing_key(mesh: &MeshStorage) -> PathBuf {
        let key_dir = mesh.root().join(".neurostrata-mesh");
        std::fs::create_dir_all(&key_dir).unwrap();
        let key_path = key_dir.join("signing.key");
        let _ = crate::did::load_or_generate_keypair(&key_path).unwrap();
        key_path
    }

    /// Read back the stored record for `id` from the mesh checkout.
    fn stored_record(mesh: &MeshStorage, id: &Uuid) -> MeshRecord {
        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{id}.json"));
        let text = std::fs::read_to_string(&path).expect("the record file must exist");
        serde_json::from_str(&text).expect("the file parses as MeshRecord")
    }

    /// The receiver/import verification path, with the signers the import
    /// routes pass (`mesh.manifest().signers`, empty for a fixture mesh).
    fn assert_verified(mesh: &MeshStorage, record: &MeshRecord) {
        assert_eq!(
            verify_record_signature(record, &mesh.manifest().signers),
            SignatureDisposition::Verified,
            "the stored record must verify against its stored signature"
        );
    }

    /// (a) A lifecycle transition preserves `created_at` / `created_by`
    /// from the existing record, and the stored record verifies against
    /// its stored signature afterwards.
    ///
    /// Accuracy note: this test does NOT isolate lifecycle preservation
    /// as an independent gate. The existing record here carries an RDF
    /// block, so preservation and the RDF rebuild co-occur on this
    /// path: in the RDF-present path the preserved lifecycle fields
    /// enter the signed bytes only via the rebuild's quads (the rebuilt
    /// block is built from the post-preservation record), so this
    /// test's pre-fix failure is rebuild-mediated. Tests (a) and (b)
    /// exercise preservation and rebuild as they co-occur on this
    /// path, not as two independent gates.
    /// FAILS on the pre-fix order, passes after.
    #[test]
    fn a_preserved_lifecycle_record_verifies_against_its_stored_signature() {
        let (mesh, outbox) = fixture("sign-after-preserve-lifecycle", None);
        let _key_path = signing_key(&mesh);
        let id = Uuid::now_v7();

        outbox
            .append(&created(&id.to_string(), shareable_metadata()))
            .unwrap();
        drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_verified(&mesh, &stored_record(&mesh, &id));

        // Archive the same record from a DIFFERENT author at a later
        // timestamp: the freshly built record would carry the new
        // `created_at` (the archive entry's ts) and `created_by`
        // ("node-other"); preservation must overwrite both with the
        // originals, changing the signed form after it is built.
        let archive = OutboxEntry {
            stable_op_id: Uuid::now_v7(),
            op: OP_ARCHIVED.to_string(),
            id: id.to_string(),
            namespace: "ns".to_string(),
            memory_type: "rule".to_string(),
            content: "the memory text".to_string(),
            metadata: json!({ "eligibility": "shareable", "archived_at": 1_700_000_100_i64 }),
            superseded_by: None,
            ts: 1_700_000_100,
            epoch: 1,
            bus_seq: None,
            bus_key: None,
        };
        outbox.append(&archive).unwrap();
        drain_once(&outbox, &mesh, "node-other").unwrap();

        let record = stored_record(&mesh, &id);
        // Preservation really happened (the mutation the signature must
        // cover), and the state transition landed.
        assert_eq!(record.lifecycle.state, LifecycleState::Archived);
        assert_eq!(
            record.lifecycle.created_at,
            DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            "created_at is preserved from the existing record"
        );
        assert_eq!(
            record.lifecycle.created_by, "node-author",
            "created_by is preserved from the existing record"
        );
        assert_verified(&mesh, &record);
    }

    /// (b) A lifecycle transition whose existing record carries an RDF
    /// block gets that block rebuilt from the post-mutation record (here
    /// the preserved epoch and `created_at` feed the rebuilt quads, and
    /// the epoch is itself a component of the signing payload). The
    /// stored record only verifies if it was signed after the rebuild.
    /// FAILS on the pre-fix order, passes after.
    #[test]
    fn a_record_with_a_rebuilt_rdf_block_verifies_against_its_stored_signature() {
        let (mesh, outbox) = fixture("sign-after-rebuild-rdf", None);
        let _key_path = signing_key(&mesh);
        let id = Uuid::now_v7();
        let successor = Uuid::now_v7();

        outbox
            .append(&created(&id.to_string(), shareable_metadata()))
            .unwrap();
        drain_once(&outbox, &mesh, "node-author").unwrap();
        let first = stored_record(&mesh, &id);
        let first_rdf = first
            .rdf
            .clone()
            .expect("the created record has an RDF block");

        // Migrate the mesh to epoch 2, then supersede the record with an
        // entry born in the new epoch: preservation pulls
        // `origin_mesh_epoch` back to 1 and `created_at` back to the
        // original, and the RDF block is rebuilt from that form.
        let mesh = reopen_with_epoch(&mesh, 2);
        let supersede = OutboxEntry {
            stable_op_id: Uuid::now_v7(),
            op: OP_SUPERSEDED.to_string(),
            id: id.to_string(),
            namespace: "ns".to_string(),
            memory_type: "rule".to_string(),
            content: "the memory text".to_string(),
            metadata: shareable_metadata(),
            superseded_by: Some(successor.to_string()),
            ts: 1_700_000_100,
            epoch: 2,
            bus_seq: None,
            bus_key: None,
        };
        outbox.append(&supersede).unwrap();
        drain_once(&outbox, &mesh, "node-author").unwrap();

        let record = stored_record(&mesh, &id);
        assert_eq!(record.lifecycle.state, LifecycleState::Superseded);
        assert_eq!(record.lifecycle.superseded_by, Some(successor));
        assert_eq!(
            record.origin_mesh_epoch, 1,
            "origin epoch is preserved from the existing record"
        );
        // The RDF block really was rebuilt: it differs from the created
        // record's block and its quads carry the preserved created_at.
        let rdf = record
            .rdf
            .clone()
            .expect("the stored record has an RDF block");
        assert_ne!(rdf.quads, first_rdf.quads, "the RDF block was rebuilt");
        assert_ne!(
            rdf.canonical_hash, first_rdf.canonical_hash,
            "the rebuilt block's canonical hash differs"
        );
        let preserved_created_at = DateTime::from_timestamp(1_700_000_000, 0)
            .unwrap()
            .to_rfc3339();
        assert!(
            rdf.quads.contains(&preserved_created_at),
            "the rebuilt quads carry the preserved created_at: {}",
            rdf.quads
        );
        assert_verified(&mesh, &record);
    }

    /// (e) The preservation-only corner tests (a)/(b) cannot reach:
    /// `build_record` always attaches an RDF block, so an existing
    /// record with `rdf == None` never arises from a drain. On that
    /// corner preservation still mutates `created_at` / `created_by` /
    /// `origin_mesh_epoch`, but the RDF rebuild is skipped (there is
    /// no existing block to rebuild from). The corner is constructed
    /// by hand: create the record through the normal signed drain,
    /// then rewrite the stored file with its `rdf` field removed.
    /// Removal matches the on-disk serde shape of `rdf: None` —
    /// `MeshRecord.rdf` is
    /// `#[serde(default, skip_serializing_if = "Option::is_none")]`,
    /// so a `None` block serializes as the field's absence and the
    /// hand-written file parses back through the same parse
    /// `load_existing` performs. The final record's RDF block is the
    /// one `build_record` attached to the second entry (never rebuilt,
    /// never replaced); the signature's discrimination here rests on
    /// `origin_mesh_epoch`, a direct component of the signing payload,
    /// which preservation pulls back from 2 to the hand-written
    /// record's 1 — the stored record only verifies if it was signed
    /// after preservation, with no rebuild in between.
    /// FAILS on the pre-fix order, passes after.
    #[test]
    fn a_preserved_record_whose_existing_record_has_no_rdf_block_verifies() {
        let (mesh, outbox) = fixture("sign-after-preserve-no-rdf", None);
        let _key_path = signing_key(&mesh);
        let id = Uuid::now_v7();

        outbox
            .append(&created(&id.to_string(), shareable_metadata()))
            .unwrap();
        drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_verified(&mesh, &stored_record(&mesh, &id));

        // Hand-rewrite the stored record with its `rdf` field removed
        // (see the doc comment for why removal matches the on-disk
        // serde shape of `rdf: None`).
        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{id}.json"));
        let text = std::fs::read_to_string(&path).unwrap();
        let mut value: Value = serde_json::from_str(&text).unwrap();
        let removed = value
            .as_object_mut()
            .expect("the stored record is a JSON object")
            .remove("rdf");
        assert!(
            removed.is_some(),
            "the created record stored an RDF block to remove"
        );
        std::fs::write(
            &path,
            format!("{}\n", serde_json::to_string_pretty(&value).unwrap()),
        )
        .unwrap();

        // The hand-written file loads as a record with no RDF block,
        // still carrying the lifecycle fields preservation must keep.
        let hand_written = stored_record(&mesh, &id);
        assert!(
            hand_written.rdf.is_none(),
            "the hand-written record has no RDF block"
        );
        assert_eq!(hand_written.lifecycle.created_by, "node-author");
        assert_eq!(hand_written.origin_mesh_epoch, 1);

        // Migrate the mesh to epoch 2, then archive the record from a
        // DIFFERENT author at a later timestamp with an epoch-2 entry:
        // the freshly built record would carry the new `created_at`,
        // `created_by` ("node-other") and `origin_mesh_epoch` (2);
        // preservation must overwrite all three with the hand-written
        // record's — and, `existing.rdf` being `None`, no rebuild runs.
        let mesh = reopen_with_epoch(&mesh, 2);
        let archive = OutboxEntry {
            stable_op_id: Uuid::now_v7(),
            op: OP_ARCHIVED.to_string(),
            id: id.to_string(),
            namespace: "ns".to_string(),
            memory_type: "rule".to_string(),
            content: "the memory text".to_string(),
            metadata: json!({ "eligibility": "shareable", "archived_at": 1_700_000_100_i64 }),
            superseded_by: None,
            ts: 1_700_000_100,
            epoch: 2,
            bus_seq: None,
            bus_key: None,
        };
        outbox.append(&archive).unwrap();
        drain_once(&outbox, &mesh, "node-other").unwrap();

        let record = stored_record(&mesh, &id);
        // Preservation really happened (the mutation the signature must
        // cover), and the state transition landed.
        assert_eq!(record.lifecycle.state, LifecycleState::Archived);
        assert_eq!(
            record.lifecycle.created_at,
            DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            "created_at is preserved from the hand-written record"
        );
        assert_eq!(
            record.lifecycle.created_by, "node-author",
            "created_by is preserved from the hand-written record"
        );
        assert_eq!(
            record.origin_mesh_epoch, 1,
            "origin epoch is preserved from the hand-written record"
        );
        assert_verified(&mesh, &record);
    }

    /// (c) Regression test for the reorder's exact placement: key
    /// readability is validated BEFORE `load_existing` / the
    /// `AlreadyApplied` early return, so a corrupt signing key still
    /// fails the drain — for a fresh entry, and for a drain whose only
    /// entry is already applied. A literal reorder (sign only after the
    /// existing-record block) would silently pass the second drain.
    #[test]
    fn a_corrupt_signing_key_still_fails_the_drain_after_the_reorder() {
        let (mesh, outbox) = fixture("sign-corrupt-key", None);
        let key_path = mesh.root().join(".neurostrata-mesh").join("signing.key");
        std::fs::create_dir_all(key_path.parent().unwrap()).unwrap();
        std::fs::write(&key_path, b"not a PEM private key").unwrap();

        let id = Uuid::now_v7();
        let entry = created(&id.to_string(), shareable_metadata());
        outbox.append(&entry).unwrap();

        // A fresh entry with a corrupt key fails the drain and stays
        // pending; no record file is written.
        let err = drain_once(&outbox, &mesh, "node-author").unwrap_err();
        assert!(
            err.contains("signing failed"),
            "a corrupt key must fail the drain as a signing failure"
        );
        assert_eq!(
            outbox.pending().unwrap().len(),
            1,
            "the entry stays pending"
        );
        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{id}.json"));
        assert!(!path.exists(), "no record file for a failed drain");

        // With a valid key the same entry applies and verifies.
        std::fs::remove_file(&key_path).unwrap();
        let _ = crate::did::load_or_generate_keypair(&key_path).unwrap();
        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(report.applied, 1);
        assert_verified(&mesh, &stored_record(&mesh, &id));

        // Corrupt the key again and replay the same entry (the crash
        // between rename and mark-committed state): the stored file
        // already carries this `update_id`, so the apply would return
        // `AlreadyApplied` — but key validation runs first, so the
        // drain still fails and the entry stays pending.
        std::fs::write(&key_path, b"not a PEM private key").unwrap();
        outbox.append(&entry).unwrap();
        let err = drain_once(&outbox, &mesh, "node-author").unwrap_err();
        assert!(
            err.contains("signing failed"),
            "a corrupt key must fail even an already-applied drain"
        );
        assert_eq!(
            outbox.pending().unwrap().len(),
            1,
            "the already-applied entry stays pending when the key is corrupt"
        );
    }

    /// Write a loadable-but-unsignable signing key at the mesh's
    /// default signing-key path and return that path: an X25519 keypair
    /// serialised as a PKCS#8 PEM. The loader accepts it (it parses and
    /// its raw public key extracts — the loader performs no algorithm
    /// check), but the signing operation rejects it ("operation not
    /// supported for this keytype"), because X25519 is a key-agreement
    /// algorithm, not a signing one.
    fn unsignable_signing_key(mesh: &MeshStorage) -> PathBuf {
        let key_dir = mesh.root().join(".neurostrata-mesh");
        std::fs::create_dir_all(&key_dir).unwrap();
        let key_path = key_dir.join("signing.key");
        let x25519 = openssl::pkey::PKey::generate_x25519().unwrap();
        let pem = crate::did::keypair_to_private_pem(&x25519).unwrap();
        std::fs::write(&key_path, pem).unwrap();
        assert!(
            crate::did::load_or_generate_keypair(&key_path).is_ok(),
            "the fixture key must be loadable — unsignable, not unreadable"
        );
        key_path
    }

    /// (c′) Panel regression for the load-only gate: an X25519 key
    /// passes a gate that only loads the keypair, so on an
    /// `AlreadyApplied`-only drain — which returns before the late
    /// seal — the pre-fix gate silently succeeded where the pre-reorder
    /// code failed at `sign_record`. The gate must exercise the signing
    /// operation itself, so this key fails the drain as a signing
    /// failure — for a fresh entry, and for a drain whose only entry is
    /// already applied (mirroring test (c)'s phases).
    #[test]
    fn a_loadable_but_unsignable_signing_key_still_fails_the_drain_after_the_reorder() {
        let (mesh, outbox) = fixture("sign-unsignable-key", None);
        let key_path = unsignable_signing_key(&mesh);

        let id = Uuid::now_v7();
        let entry = created(&id.to_string(), shareable_metadata());
        outbox.append(&entry).unwrap();

        // A fresh entry with a loadable-but-unsignable key fails the
        // drain and stays pending; no record file is written.
        let err = drain_once(&outbox, &mesh, "node-author").unwrap_err();
        assert!(
            err.contains("signing failed"),
            "an unsignable key must fail the drain as a signing failure"
        );
        assert_eq!(
            outbox.pending().unwrap().len(),
            1,
            "the entry stays pending"
        );
        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{id}.json"));
        assert!(!path.exists(), "no record file for a failed drain");

        // With a valid Ed25519 key the same entry applies and verifies.
        std::fs::remove_file(&key_path).unwrap();
        let _ = crate::did::load_or_generate_keypair(&key_path).unwrap();
        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(report.applied, 1);
        assert_verified(&mesh, &stored_record(&mesh, &id));

        // Replace the key with the unsignable one again and replay the
        // same entry (the crash between rename and mark-committed
        // state): the stored file already carries this `update_id`, so
        // the apply would return `AlreadyApplied` — but the gate
        // exercises signing first, so the drain still fails and the
        // entry stays pending.
        let _ = unsignable_signing_key(&mesh);
        outbox.append(&entry).unwrap();
        let err = drain_once(&outbox, &mesh, "node-author").unwrap_err();
        assert!(
            err.contains("signing failed"),
            "an unsignable key must fail even an already-applied drain"
        );
        assert_eq!(
            outbox.pending().unwrap().len(),
            1,
            "the already-applied entry stays pending when the key is unsignable"
        );
    }

    /// (d) A fresh record with no existing counterpart undergoes no
    /// preservation and no rebuild: the stored record verifies, and
    /// re-signing the stored form with the same key reproduces the
    /// stored signature byte-for-byte (Ed25519 signing is deterministic),
    /// yielding a record identical to the stored one.
    ///
    /// Accuracy note: this proves self-consistency — the stored form
    /// re-signs to itself — not byte-identity against pre-fix output:
    /// the test holds no golden (pre-fix) signature or record value to
    /// compare against. The byte-identity property ("signs exactly as
    /// before") rests on the construction — `build_record` and the
    /// signing path are unchanged by the reorder, and on the fresh
    /// path no mutation intervenes between build and seal — rather
    /// than on this test alone.
    #[test]
    fn a_fresh_record_with_no_existing_counterpart_signs_exactly_as_before() {
        let (mesh, outbox) = fixture("sign-fresh-unaffected", None);
        let key_path = signing_key(&mesh);
        let id = Uuid::now_v7();
        outbox
            .append(&created(&id.to_string(), shareable_metadata()))
            .unwrap();

        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(report.applied, 1);

        let record = stored_record(&mesh, &id);
        assert!(
            record.signature.as_ref().is_some_and(|s| !s.is_empty()),
            "the fresh record carries a non-empty signature"
        );
        assert_verified(&mesh, &record);

        let mut resigned = record.clone();
        sign_record(&mut resigned, &key_path).unwrap();
        assert_eq!(
            resigned.signature, record.signature,
            "re-signing the stored form reproduces the stored signature bytes"
        );
        assert_eq!(
            resigned, record,
            "the re-signed record is byte-identical in value"
        );
    }

    /// Issue #45: `sign_record` signs the canonical-JSON (full-record)
    /// payload even for a record that carries an RDF block — never the
    /// RDF payload, which covers only the lossy projection (quads +
    /// update_id + epoch). Before the fix an RDF-bearing record was
    /// signed over the RDF payload, so both assertions below were
    /// inverted.
    #[test]
    fn sign_record_signs_the_full_record_payload_for_rdf_bearing_records() {
        let key_dir = scratch("sign-rdf-full-record");
        let key_path = key_dir.join("signing.key");
        let mut record = MeshRecord {
            schema_version: MESH_RECORD_SCHEMA_VERSION.to_string(),
            id: Uuid::now_v7(),
            namespace: "ns".to_string(),
            memory_type: "rule".to_string(),
            lifecycle: Lifecycle {
                state: LifecycleState::Active,
                created_at: chrono::Utc::now(),
                created_by: "node-author".to_string(),
                superseded_by: None,
                archived_at: None,
                tombstoned_at: None,
            },
            content: json!({"text": "the memory text"}),
            metadata: shareable_metadata(),
            rdf: Some(RdfBlock {
                schema: "neurostrata-rdf-record/v1".to_string(),
                format: "n-quads".to_string(),
                canonical_hash: String::new(),
                quads: "<urn:neurostrata:memory:x> <urn:neurostrata:content> \
                        \"the memory text\" .\n"
                    .to_string(),
            }),
            relationships: vec![],
            update_id: Uuid::now_v7(),
            bus_seq: None,
            bus_generation: None,
            applied_origins: Default::default(),
            origin_mesh_epoch: 1,
            trust: Trust::Untrusted,
            signature: None,
            signer_did: None,
            public_key: None,
            signature_scheme: None,
            patch: None,
        };
        sign_record(&mut record, &key_path).expect("record signs");
        let pubkey = hex::decode(record.public_key.as_ref().expect("public key is set"))
            .expect("public key is hex");
        let sig = crate::did::decode_base64(record.signature.as_ref().expect("signature is set"))
            .expect("signature is base64");
        // `canonical_signing_bytes` strips the signature field itself, so
        // recomputing it over the signed record yields the signed bytes.
        let json_payload = crate::did::canonical_signing_bytes(
            &serde_json::to_value(&record).expect("the record canonicalizes"),
        )
        .expect("the canonical signing bytes are computable");
        assert!(
            crate::did::verify(&json_payload, &pubkey, &sig),
            "the signature must verify over the canonical-JSON (full-record) payload"
        );
        let rdf_block = record
            .rdf
            .as_ref()
            .expect("the record carries an RDF block");
        let rdf_payload = crate::did::signing_payload(
            &rdf_block.quads,
            &record.update_id.to_string(),
            record.origin_mesh_epoch,
        );
        assert!(
            !crate::did::verify(&rdf_payload, &pubkey, &sig),
            "the signature must NOT verify over the RDF-only payload"
        );
    }

    // ---- Gate G3 Package 1: bundles are local-only, failures reported ---
    //
    // Every test below holds a `BundleEnvGuard` for its whole body: the
    // opt-in is process-wide, so the lock + restore keep parallel tests
    // from observing a bundle-enabled drain they did not ask for.

    /// Test E: with the opt-in on, a drain writes exactly one local
    /// bundle holding exactly the records it committed — and the bundle
    /// is never tracked, while the record `.json` files are.
    #[test]
    fn drain_with_bundle_opt_in_writes_a_local_bundle_for_exactly_the_committed_records() {
        let _env = BundleEnvGuard::new();
        let (mesh, outbox) = fixture("bundle-opt-in", None);
        let id1 = Uuid::now_v7();
        let id2 = Uuid::now_v7();
        outbox
            .append(&created(&id1.to_string(), shareable_metadata()))
            .unwrap();
        outbox
            .append(&created(&id2.to_string(), shareable_metadata()))
            .unwrap();

        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(report.applied, 2);
        assert!(report.committed);
        assert_eq!(report.bundle_error, None, "the bundle write succeeded");

        // Exactly one `bundles/drain-*.bundle.zst` on disk.
        let bundles_dir = mesh.root().join("bundles");
        let mut bundles: Vec<PathBuf> = std::fs::read_dir(&bundles_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                let name = p.file_name().unwrap().to_string_lossy();
                name.starts_with("drain-") && name.ends_with(".bundle.zst")
            })
            .collect();
        bundles.sort();
        assert_eq!(bundles.len(), 1, "exactly one bundle file: {bundles:?}");

        // Its decoded contents are exactly the 2 committed records.
        let records = crate::synaptic_mesh::import::read_compressed_bundle(&bundles[0]).unwrap();
        assert_eq!(records.len(), 2, "the bundle holds exactly 2 records");
        let mut got: Vec<Uuid> = records.iter().map(|r| r.id).collect();
        got.sort();
        let mut want = vec![id1, id2];
        want.sort();
        assert_eq!(got, want, "the bundle holds exactly the committed records");

        // The bundle was never staged or tracked...
        assert_eq!(
            git_out(mesh.root(), &["ls-files", "--", "bundles/"]),
            "",
            "no bundle may be tracked"
        );
        // ...while both record files ARE tracked — publication happened.
        let tracked = git_out(mesh.root(), &["ls-files"]);
        for id in [id1, id2] {
            let rel = format!("ns/memories/{id}.json");
            assert!(
                tracked.lines().any(|l| l == rel),
                "{rel} must be tracked, ls-files: {tracked}"
            );
        }
    }

    /// Test F: when the bundle write fails, the drain still publishes
    /// (record committed + tracked), does not fail, and reports the
    /// failure in `bundle_error`.
    #[test]
    fn a_failed_bundle_write_is_reported_and_the_drain_still_publishes() {
        let _env = BundleEnvGuard::new();
        let (mesh, outbox) = fixture("bundle-write-fails", None);

        // Fault injection: a regular FILE at `<root>/bundles`, where
        // `write_compressed_bundle` must create a directory — its
        // `create_dir_all` fails deterministically.
        std::fs::write(mesh.root().join("bundles"), b"not a directory").unwrap();

        let id = Uuid::now_v7();
        outbox
            .append(&created(&id.to_string(), shareable_metadata()))
            .unwrap();

        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(report.applied, 1, "the drain still applies: {report:?}");
        assert!(report.committed, "the drain still commits");
        let err = report
            .bundle_error
            .expect("a failed bundle write must be reported");
        assert!(!err.is_empty(), "the reported error is non-empty");

        // Publication (the committed `.json`) is unaffected by the
        // bundle failure.
        let path = mesh
            .root()
            .join("ns")
            .join("memories")
            .join(format!("{id}.json"));
        assert!(path.is_file(), "the record file exists on disk");
        let tracked = git_out(mesh.root(), &["ls-files"]);
        let rel = format!("ns/memories/{id}.json");
        assert!(
            tracked.lines().any(|l| l == rel),
            "{rel} must be tracked, ls-files: {tracked}"
        );

        assert!(
            bundle_files_under(mesh.root()).is_empty(),
            "no bundle file exists anywhere under the root"
        );
    }

    /// Test G: a successful bundle write does not dirty the checkout —
    /// `git status --porcelain` (the import dirty gate's exact input)
    /// stays empty and the bundle path is ignored.
    #[test]
    fn a_successful_bundle_write_does_not_dirty_the_checkout() {
        let _env = BundleEnvGuard::new();
        let (mesh, outbox) = fixture("bundle-clean-status", None);

        // Pin the documented default explicitly: untracked files are
        // shown normally, so an un-ignored bundle WOULD appear below.
        git_out(
            mesh.root(),
            &["config", "status.showUntrackedFiles", "normal"],
        );

        let id = Uuid::now_v7();
        outbox
            .append(&created(&id.to_string(), shareable_metadata()))
            .unwrap();
        let report = drain_once(&outbox, &mesh, "node-author").unwrap();
        assert_eq!(report.bundle_error, None, "the bundle write succeeded");

        let bundles = bundle_files_under(mesh.root());
        assert_eq!(bundles.len(), 1, "the bundle file exists on disk");
        assert_eq!(
            git_out(mesh.root(), &["status", "--porcelain"]),
            "",
            "the checkout must be clean after a bundle-enabled drain"
        );
        let rel = bundles[0]
            .strip_prefix(mesh.root())
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            git_check_ignore(mesh.root(), &rel),
            "check-ignore must accept the bundle path {rel}"
        );
    }

    /// Test H: when the drain's commit fails, no bundle is written —
    /// the bundle block is only reached after a successful commit, so
    /// no bundle for uncommitted records ever reaches disk, and the
    /// entry stays pending (nothing half-acknowledged).
    #[test]
    fn a_failed_drain_commit_writes_no_bundle() {
        let _env = BundleEnvGuard::new();
        let (mesh, outbox) = fixture("bundle-commit-fails", None);

        // Fault injection: a pre-commit hook that always fails, so
        // `commit_all`'s `git commit` is refused.
        let hook = mesh.root().join(".git").join("hooks").join("pre-commit");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&hook).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&hook, perms).unwrap();
        }

        let id = Uuid::now_v7();
        outbox
            .append(&created(&id.to_string(), shareable_metadata()))
            .unwrap();

        let err = drain_once(&outbox, &mesh, "node-author").unwrap_err();
        assert!(
            err.contains("mesh commit failed"),
            "the drain must fail at the commit step"
        );
        assert!(
            bundle_files_under(mesh.root()).is_empty(),
            "no bundle may be written for uncommitted records"
        );
        assert_eq!(
            outbox.pending().unwrap().len(),
            1,
            "the entry stays pending — nothing half-acknowledged"
        );
    }

    /// Issue #249: when two nodes independently create taxonomy records
    /// (`thesis` or `concept`) that derive the same deterministic mesh UUID,
    /// the second node's drain must NOT overwrite the first author's mesh file
    /// or masquerade as the first author. Instead, it preserves the second
    /// variant in the `.conflicts` overlay while leaving the original mesh
    /// file untouched.
    #[test]
    fn independent_taxonomy_creation_at_same_derived_uuid_preserves_conflict_without_overwrite() {
        let (mesh, outbox) = fixture("taxonomy-conflict-249", None);
        let raw_id = "concept-ns--graph-rag-v1";
        let derived_uuid =
            parse_or_derive_mesh_uuid("ns", "concept", raw_id).expect("derived taxonomy uuid");

        let entry_a = OutboxEntry {
            stable_op_id: Uuid::now_v7(),
            op: OP_CREATED.to_string(),
            id: raw_id.to_string(),
            namespace: "ns".to_string(),
            memory_type: "concept".to_string(),
            content: "Node A concept definition".to_string(),
            metadata: json!({
                "eligibility": "shareable",
                "concept": { "slug": "graph-rag", "version": 1 }
            }),
            superseded_by: None,
            ts: 1_700_000_000,
            epoch: 1,
            bus_seq: None,
            bus_key: None,
        };
        outbox.append(&entry_a).unwrap();
        let rep_a = drain_once(&outbox, &mesh, "node-a").unwrap();
        assert_eq!(rep_a.applied, 1);
        assert_eq!(rep_a.conflicted, 0);

        let entry_b = OutboxEntry {
            stable_op_id: Uuid::now_v7(),
            op: OP_CREATED.to_string(),
            id: raw_id.to_string(),
            namespace: "ns".to_string(),
            memory_type: "concept".to_string(),
            content: "Node B competing concept definition".to_string(),
            metadata: json!({
                "eligibility": "shareable",
                "concept": { "slug": "graph-rag", "version": 1 }
            }),
            superseded_by: None,
            ts: 1_700_000_100,
            epoch: 1,
            bus_seq: None,
            bus_key: None,
        };
        outbox.append(&entry_b).unwrap();
        let rep_b = drain_once(&outbox, &mesh, "node-b").unwrap();
        assert_eq!(
            rep_b.applied, 0,
            "must not overwrite existing record: {rep_b:?}"
        );
        assert_eq!(
            rep_b.conflicted, 1,
            "must record export conflict: {rep_b:?}"
        );
        assert_eq!(rep_b.conflicted_ids, vec![derived_uuid.to_string()]);
        assert!(
            outbox.pending().unwrap().is_empty(),
            "conflicted entry is consumed into overlay"
        );

        // Primary mesh file still holds Node A's record and provenance.
        let on_disk = stored_record(&mesh, &derived_uuid);
        assert_eq!(on_disk.lifecycle.created_by, "node-a");
        assert_eq!(on_disk.content, json!("Node A concept definition"));

        // Conflict overlay holds Node B's variant for operator resolution.
        let overlay = super::super::conflict::load_overlay(mesh.root());
        assert_eq!(overlay.unresolved_count(), 1);
        let variant_path = super::super::conflict::conflicts_dir_for(mesh.root())
            .join(format!("ns/{derived_uuid}.json"));
        let variant: MeshRecord =
            serde_json::from_str(&std::fs::read_to_string(&variant_path).unwrap()).unwrap();
        assert_eq!(variant.lifecycle.created_by, "node-b");
        assert_eq!(
            variant.content,
            json!("Node B competing concept definition")
        );
    }

    /// Two outboxes are independent counters. A lower sequence from a different
    /// origin is not a stale replay: before origin scoping, a foreign archive
    /// numbered 1 against a record numbered 100 was consumed as AlreadyApplied
    /// and the record stayed Active.
    #[test]
    fn a_lower_sequence_from_another_outbox_applies_instead_of_being_dropped() {
        let (mesh, outbox) = fixture("cross-origin-lifecycle", None);
        let id = Uuid::now_v7();

        let mut create = created(&id.to_string(), shareable_metadata());
        create.bus_seq = Some(100);
        create.bus_key = Some("1:100:create".to_string());
        outbox.append(&create).unwrap();
        let first = drain_once(&outbox, &mesh, "node-a").unwrap();
        assert_eq!(first.applied, 1, "{first:?}");
        // The archive below only exercises cross-origin ordering if the record
        // actually exists first; assert the precondition rather than assuming
        // the drain materialised it.
        let created_record = stored_record(&mesh, &id);
        assert_eq!(created_record.lifecycle.state, LifecycleState::Active);
        assert_eq!(created_record.content, json!("the memory text"));

        // Node B's own outbox restarts at 1; its archive is still the later
        // mutation even though the number is smaller.
        let mut archive = created(&id.to_string(), shareable_metadata());
        archive.op = OP_ARCHIVED.to_string();
        archive.bus_seq = Some(1);
        archive.bus_key = Some("2:1:retire".to_string());
        archive.stable_op_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"2:1:retire");
        outbox.append(&archive).unwrap();
        let second = drain_once(&outbox, &mesh, "node-b").unwrap();

        assert_eq!(
            second.applied, 1,
            "a foreign archive must apply, not be read as stale: {second:?}"
        );
        assert_eq!(second.conflicted, 0, "{second:?}");
        let record = stored_record(&mesh, &id);
        assert_eq!(record.lifecycle.state, LifecycleState::Archived);
    }

    /// A recreated outbox keeps the node id but restarts its sequence, so the
    /// same author can present a different generation. A new definition must
    /// reach collision handling instead of being dropped as stale.
    #[test]
    fn a_recreated_outbox_cannot_overwrite_an_existing_definition() {
        let (mesh, outbox) = fixture("recreated-outbox-definition", None);
        let id = Uuid::now_v7();

        let mut first = created(&id.to_string(), shareable_metadata());
        first.bus_seq = Some(100);
        first.bus_key = Some("1:100:create".to_string());
        outbox.append(&first).unwrap();
        drain_once(&outbox, &mesh, "node-a").unwrap();

        let mut second = created(&id.to_string(), shareable_metadata());
        second.content = "a different definition from a recreated outbox".to_string();
        second.bus_seq = Some(1);
        second.bus_key = Some("2:1:create".to_string());
        second.stable_op_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"2:1:create");
        outbox.append(&second).unwrap();
        let report = drain_once(&outbox, &mesh, "node-a").unwrap();

        assert_eq!(report.applied, 0, "must not overwrite: {report:?}");
        assert_eq!(
            report.conflicted, 1,
            "must preserve the second definition: {report:?}"
        );
        let record = stored_record(&mesh, &id);
        assert_eq!(record.content, json!("the memory text"));
    }

    /// A delayed event from another outbox must not roll back newer state.
    /// Numbers are incomparable across origins, so event time decides which
    /// mutation is later.
    #[test]
    fn a_delayed_older_event_cannot_roll_back_newer_state() {
        let (mesh, outbox) = fixture("cross-origin-delayed", None);
        let id = Uuid::now_v7();

        let mut create = created(&id.to_string(), shareable_metadata());
        create.ts = 1_700_000_000;
        create.bus_seq = Some(100);
        create.bus_key = Some("1:100:create".to_string());
        outbox.append(&create).unwrap();
        drain_once(&outbox, &mesh, "node-a").unwrap();

        let mut archive = created(&id.to_string(), shareable_metadata());
        archive.op = OP_ARCHIVED.to_string();
        archive.ts = 1_700_000_500;
        archive.bus_seq = Some(1);
        archive.bus_key = Some("2:1:retire".to_string());
        archive.stable_op_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"2:1:retire");
        outbox.append(&archive).unwrap();
        let applied = drain_once(&outbox, &mesh, "node-b").unwrap();
        assert_eq!(applied.applied, 1, "{applied:?}");

        // Node A's original create arrives late, still carrying its older
        // event time. The origin differs, so its number says nothing; the time
        // says it is behind the archive.
        let mut late = created(&id.to_string(), shareable_metadata());
        late.ts = 1_700_000_000;
        late.bus_seq = Some(100);
        late.bus_key = Some("1:100:create-late".to_string());
        late.stable_op_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"1:100:create-late");
        outbox.append(&late).unwrap();
        let late_report = drain_once(&outbox, &mesh, "node-a").unwrap();

        assert_eq!(
            late_report.applied, 0,
            "the delayed event is stale: {late_report:?}"
        );
        assert_eq!(
            stored_record(&mesh, &id).lifecycle.state,
            LifecycleState::Archived
        );
    }

    /// J7: a generation number is not origin identity. Two nodes can draw the
    /// same generation, and the per-origin watermark must keep their counters
    /// apart: a second origin's HIGHER sequence must not outrank the first
    /// origin's newer event.
    #[test]
    fn a_reused_generation_does_not_let_another_outbox_roll_back_newer_state() {
        let (mesh, outbox) = fixture("generation-reuse", None);
        let id = Uuid::now_v7();

        let mut create = created(&id.to_string(), shareable_metadata());
        create.ts = 1_700_000_500;
        create.bus_seq = Some(1);
        create.bus_key = Some("5:1:create".to_string());
        create.stable_op_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"5:1:create");
        outbox.append(&create).unwrap();
        drain_once(&outbox, &mesh, "node-a").unwrap();

        // Same generation, different outbox, higher sequence, older event:
        // compared as one counter this would win and roll the lifecycle back.
        let mut archive = created(&id.to_string(), shareable_metadata());
        archive.op = OP_ARCHIVED.to_string();
        archive.ts = 1_700_000_000;
        archive.bus_seq = Some(100);
        archive.bus_key = Some("5:100:retire".to_string());
        archive.stable_op_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"5:100:retire");
        outbox.append(&archive).unwrap();
        let report = drain_once(&outbox, &mesh, "node-b").unwrap();
        assert_eq!(
            report.applied, 0,
            "the older event must not win: {report:?}"
        );
        assert_eq!(
            stored_record(&mesh, &id).lifecycle.state,
            LifecycleState::Active
        );

        // Once each origin has delivered, both keep their own watermark slot
        // instead of overwriting one another.
        let mut later = created(&id.to_string(), shareable_metadata());
        later.op = OP_ARCHIVED.to_string();
        later.ts = 1_700_000_900;
        later.bus_seq = Some(101);
        later.bus_key = Some("5:101:retire".to_string());
        later.stable_op_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"5:101:retire");
        outbox.append(&later).unwrap();
        let report = drain_once(&outbox, &mesh, "node-b").unwrap();
        assert_eq!(report.applied, 1, "{report:?}");
        let stored = stored_record(&mesh, &id);
        let watermark = stored
            .applied_origins
            .get(&5)
            .expect("generation 5 is recorded");
        assert_eq!(
            watermark.origins.keys().collect::<Vec<_>>(),
            vec!["node-a", "node-b"],
            "each origin keeps its own slot: {watermark:?}"
        );
    }

    /// K5/F0139: a legacy aggregate watermark carries no origin attribution,
    /// so a generation match alone must not read it as `node-a`'s history.
    /// With the old `origins.is_empty()` fallback this test fails: the
    /// aggregate would vouch for any origin and the incoming first delivery
    /// would be suppressed as a replay.
    #[test]
    fn a_legacy_aggregate_does_not_vouch_for_a_reused_generation_origin() {
        let (mesh, outbox) = fixture("legacy-aggregate-origin", None);
        let id = Uuid::now_v7();
        let mut create = created(&id.to_string(), shareable_metadata());
        create.ts = 1_700_000_500;
        create.bus_seq = Some(1);
        create.bus_key = Some("5:1:create".to_string());
        create.stable_op_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"5:1:create");
        outbox.append(&create).unwrap();
        drain_once(&outbox, &mesh, "node-a").unwrap();
        let stored = stored_record(&mesh, &id);

        let mut incoming = stored.clone();
        incoming.bus_generation = Some(5);
        incoming.bus_seq = Some(2);

        // The unattributed aggregate: generation matches, no origin named.
        let mut legacy = stored.clone();
        legacy
            .applied_origins
            .insert(5, AppliedOrigin::new(1000, 1_700_001_000));
        assert!(
            !same_origin_counter(&legacy, &incoming, "node-a"),
            "a legacy aggregate must not impersonate an origin"
        );

        // The same watermark, attributed to the origin, is comparable.
        let mut attributed = stored.clone();
        let mut watermark = AppliedOrigin::new(1000, 1_700_001_000);
        watermark.record("node-a", 1000, 1_700_001_000);
        attributed.applied_origins.insert(5, watermark);
        assert!(same_origin_counter(&attributed, &incoming, "node-a"));
        assert!(
            !same_origin_counter(&attributed, &incoming, "node-b"),
            "another origin's attribution never vouches for this one"
        );

        // A generation mismatch is never one counter, attributed or not.
        incoming.bus_generation = Some(6);
        assert!(!same_origin_counter(&attributed, &incoming, "node-a"));
    }

    /// The signature must cover the ordering metadata. `bus_generation` and
    /// `applied_origins` were excluded from the v1 payload, so a tampered
    /// generation or watermark rode along under a signature that still
    /// verified.
    #[test]
    fn the_signing_payload_covers_the_origin_metadata() {
        let (mesh, outbox) = fixture("signing-payload-origin", None);
        let _key_path = signing_key(&mesh);
        let id = Uuid::now_v7();
        let mut create = created(&id.to_string(), shareable_metadata());
        create.bus_seq = Some(7);
        create.bus_key = Some("3:7:create".to_string());
        outbox.append(&create).unwrap();
        drain_once(&outbox, &mesh, "node-a").unwrap();

        let mut record = stored_record(&mesh, &id);
        assert_eq!(record.bus_generation, Some(3), "origin is recorded");
        assert!(
            !record.applied_origins.is_empty(),
            "the applied watermark is recorded"
        );
        let value = super::signing_value(&record).unwrap();
        assert_eq!(
            value.get("bus_generation"),
            Some(&json!(3)),
            "the signed payload must carry the origin: {value}"
        );
        assert!(
            value.get("applied_origins").is_some(),
            "the signed payload must carry the watermarks: {value}"
        );

        assert_eq!(
            record.signature_scheme,
            Some(crate::synaptic_mesh::record::SIGNATURE_SCHEME_WHOLE_RECORD_V2),
            "current signatures are stamped with the v2 scheme"
        );
        let authentic = record.clone();
        // A field the old payload excluded now fails verification when
        // tampered, instead of riding along under the valid signature.
        record.bus_generation = Some(4);
        assert!(matches!(
            verify_record_signature(&record, &mesh.manifest().signers),
            SignatureDisposition::Invalid(_)
        ));

        // Applied-origin watermark tampering alone is equally fatal: the
        // generation is unchanged, only the (gen_key, seq) entry moves.
        record = authentic.clone();
        let (generation, watermark) = record
            .applied_origins
            .iter()
            .next()
            .map(|(generation, watermark)| (*generation, watermark.clone()))
            .expect("the watermark is recorded");
        let mut tampered = watermark;
        tampered.seq += 1;
        record.applied_origins.insert(generation, tampered);
        assert!(matches!(
            verify_record_signature(&record, &mesh.manifest().signers),
            SignatureDisposition::Invalid(_)
        ));

        // J2 complete-strip downgrade: removing both ordering fields from a
        // v2 record leaves the scheme stamp, so the v1 fallback is closed...
        record = authentic.clone();
        record.bus_generation = None;
        record.applied_origins.clear();
        assert!(matches!(
            verify_record_signature(&record, &mesh.manifest().signers),
            SignatureDisposition::Invalid(_)
        ));
        // ...and stripping the stamp too does not resurrect it: the v2
        // payload covered the stamp and the ordering fields, so the v1
        // payload of the stripped record is different bytes.
        record.signature_scheme = None;
        assert!(matches!(
            verify_record_signature(&record, &mesh.manifest().signers),
            SignatureDisposition::Invalid(_)
        ));
    }

    /// A v1 signature over the stripped payload is accepted for a record that
    /// is not stamped v2, even when it carries ordering metadata: the outcome
    /// is labelled `VerifiedLegacyV1`, and the metadata stays unauthenticated
    /// (import disregards it before apply). A v2-stamped record never falls
    /// back to that payload.
    #[test]
    fn a_legacy_stripped_signature_verifies_as_legacy_v1() {
        /// The v1 payload exactly as an older peer reconstructed it: the
        /// record minus the two ordering fields (and the scheme stamp, which
        /// did not exist then). Deliberately local, so the test pins the
        /// legacy definition instead of trusting the helper that implements it.
        fn stripped(record: &MeshRecord) -> serde_json::Value {
            let mut value = serde_json::to_value(record).unwrap();
            let object = value.as_object_mut().unwrap();
            object.remove("bus_generation");
            object.remove("applied_origins");
            object.remove("signature_scheme");
            value
        }

        let dir = scratch("legacy-signature-origin");
        let key_path = dir.join("signing.key");
        let (pkey, did, pubkey) = crate::did::load_or_generate_keypair(&key_path).unwrap();
        let id = Uuid::now_v7();
        let mut record = super::build_record(
            &created(&id.to_string(), shareable_metadata()),
            id,
            None,
            "node-a",
            1,
        );
        record.bus_generation = None;
        record.applied_origins = Default::default();
        record.signer_did = Some(did);
        record.public_key = Some(hex::encode(pubkey));
        let legacy_payload = crate::did::canonical_signing_bytes(&stripped(&record)).unwrap();
        let signature = crate::did::sign(&legacy_payload, &pkey).unwrap();
        record.signature = Some(crate::did::encode_base64(&signature));

        assert_eq!(
            verify_record_signature(&record, &[]),
            SignatureDisposition::Verified,
            "a v1 signature with no ordering metadata still verifies as whole-record"
        );

        record.bus_generation = Some(1);
        record
            .applied_origins
            .insert(1, AppliedOrigin::new(3, 1_700_000_000));
        assert_eq!(
            verify_record_signature(&record, &[]),
            SignatureDisposition::VerifiedLegacyV1,
            "the v1 transition scheme accepts the stripped payload and labels it"
        );

        // The same bytes stamped v2 must NOT downgrade to the v1 payload.
        record.signature_scheme =
            Some(crate::synaptic_mesh::record::SIGNATURE_SCHEME_WHOLE_RECORD_V2);
        assert!(
            matches!(
                verify_record_signature(&record, &[]),
                SignatureDisposition::Invalid(_)
            ),
            "a v2-stamped record cannot be verified under the v1 scheme"
        );
    }

    /// #621: an RDF-only signature covers the stored quads and nothing else.
    /// Ordering metadata is therefore trustworthy only when those quads carry
    /// the ordering triples derived from the record; a payload without them
    /// must never apply a tampered generation or watermark.
    #[test]
    fn rdf_only_verified_record_rejects_tampered_bus_generation_and_applied_origins() {
        let dir = scratch("rdf-only-ordering");
        let key_path = dir.join("signing.key");
        let (pkey, did, pubkey) = crate::did::load_or_generate_keypair(&key_path).unwrap();
        let id = Uuid::now_v7();
        let mut record = super::build_record(
            &created(&id.to_string(), shareable_metadata()),
            id,
            None,
            "node-a",
            1,
        );
        // Sign the RDF-only payload of the ordering-free projection, exactly
        // as the legacy RDF signer did.
        let rdf = record.rdf.as_ref().unwrap().clone();
        record.signer_did = Some(did);
        record.public_key = Some(hex::encode(pubkey));
        let rdf_payload = crate::did::signing_payload(
            &rdf.quads,
            &record.update_id.to_string(),
            record.origin_mesh_epoch,
        );
        let signature = crate::did::sign(&rdf_payload, &pkey).unwrap();
        record.signature = Some(crate::did::encode_base64(&signature));

        // Untampered projection: RDF-only, accepted.
        assert_eq!(
            verify_record_signature(&record, &[]),
            SignatureDisposition::VerifiedRdfOnly
        );

        // Tampered bus_generation: the signed quads never covered it.
        record.bus_generation = Some(9);
        assert!(
            matches!(
                verify_record_signature(&record, &[]),
                SignatureDisposition::Invalid(_)
            ),
            "tampered bus_generation must not ride along under an RDF-only signature"
        );

        // Tampered applied_origins alone.
        record.bus_generation = None;
        record
            .applied_origins
            .insert(9, AppliedOrigin::new(42, 1_700_000_000));
        assert!(
            matches!(
                verify_record_signature(&record, &[]),
                SignatureDisposition::Invalid(_)
            ),
            "tampered applied_origins must not ride along under an RDF-only signature"
        );

        // Tampered watermark.at only (seq unchanged): must be rejected (J8).
        record.applied_origins.clear();
        record.bus_generation = Some(2);
        record
            .applied_origins
            .insert(2, AppliedOrigin::new(5, 1_700_000_000));
        let rebuilt_at = super::rebuild_rdf_block(&record, &rdf).unwrap();
        let rebuilt_at_payload = crate::did::signing_payload(
            &rebuilt_at.quads,
            &record.update_id.to_string(),
            record.origin_mesh_epoch,
        );
        let rebuilt_at_sig = crate::did::sign(&rebuilt_at_payload, &pkey).unwrap();
        record.rdf = Some(rebuilt_at);
        record.signature = Some(crate::did::encode_base64(&rebuilt_at_sig));
        record
            .applied_origins
            .insert(2, AppliedOrigin::new(5, 1_900_000_000));
        assert!(
            matches!(
                verify_record_signature(&record, &[]),
                SignatureDisposition::Invalid(_)
            ),
            "tampered watermark.at alone must not ride along under an RDF-only signature"
        );

        // Positive control: quads that DO carry the ordering triples and a
        // signature over them keep RDF-only verification working.
        record.applied_origins.clear();
        record.bus_generation = Some(2);
        record
            .applied_origins
            .insert(2, AppliedOrigin::new(5, 1_700_000_000));
        let rebuilt = super::rebuild_rdf_block(&record, &rdf).unwrap();
        let rebuilt_payload = crate::did::signing_payload(
            &rebuilt.quads,
            &record.update_id.to_string(),
            record.origin_mesh_epoch,
        );
        let rebuilt_sig = crate::did::sign(&rebuilt_payload, &pkey).unwrap();
        record.rdf = Some(rebuilt);
        record.signature = Some(crate::did::encode_base64(&rebuilt_sig));
        assert_eq!(
            verify_record_signature(&record, &[]),
            SignatureDisposition::VerifiedRdfOnly,
            "ordering quads covered by the RDF signature are accepted"
        );

        // J6/J2 cutover pin: an old-format RDF block signed WITHOUT the
        // busSeq quad must not authenticate a record carrying bus_seq.
        let good_quads = record.rdf.as_ref().unwrap().quads.clone();
        record.bus_seq = Some(77);
        let old_payload = crate::did::signing_payload(
            &good_quads,
            &record.update_id.to_string(),
            record.origin_mesh_epoch,
        );
        let old_sig = crate::did::sign(&old_payload, &pkey).unwrap();
        record.signature = Some(crate::did::encode_base64(&old_sig));
        assert!(
            matches!(
                verify_record_signature(&record, &[]),
                SignatureDisposition::Invalid(_)
            ),
            "old 2-field RDF block must not authenticate bus_seq (J2/J6 cutover)"
        );

        // J1/K14: a payload carrying BOTH the expected busGeneration quad
        // and a conflicting second one (re-signed consistently) must fail
        // the exact-consistency check, not pass on subset presence.
        record.bus_seq = None;
        let conflict_quads = format!(
            "{}\n<urn:neurostrata:memory:{}> <urn:neurostrata:ns#busGeneration> \"9\"^^<http://www.w3.org/2001/XMLSchema#integer> <urn:neurostrata:graph:{}:domain:gen:0> .\n",
            good_quads, record.id, record.namespace
        );
        let conflict_payload = crate::did::signing_payload(
            &conflict_quads,
            &record.update_id.to_string(),
            record.origin_mesh_epoch,
        );
        let conflict_sig = crate::did::sign(&conflict_payload, &pkey).unwrap();
        record.rdf.as_mut().unwrap().quads = conflict_quads;
        record.signature = Some(crate::did::encode_base64(&conflict_sig));
        assert!(
            matches!(
                verify_record_signature(&record, &[]),
                SignatureDisposition::Invalid(_)
            ),
            "conflicting duplicate busGeneration quad must fail exact consistency (J1/K14)"
        );

        // J4: an unknown signature scheme is Invalid, never legacy.
        record.rdf.as_mut().unwrap().quads = good_quads.clone();
        record.signature_scheme = Some(99);
        assert!(
            matches!(
                verify_record_signature(&record, &[]),
                SignatureDisposition::Invalid(_)
            ),
            "unknown signature_scheme must be rejected, not offered the legacy payload (J4)"
        );

        // Explicit legacy scheme 1 is KNOWN: it must still verify, not be
        // rejected as unknown (Codex P2 on #729).
        let legacy1_payload = crate::did::signing_payload(
            &good_quads,
            &record.update_id.to_string(),
            record.origin_mesh_epoch,
        );
        let legacy1_sig = crate::did::sign(&legacy1_payload, &pkey).unwrap();
        record.signature = Some(crate::did::encode_base64(&legacy1_sig));
        record.signature_scheme = Some(crate::synaptic_mesh::record::SIGNATURE_SCHEME_LEGACY_V1);
        assert_eq!(
            verify_record_signature(&record, &[]),
            SignatureDisposition::VerifiedRdfOnly,
            "explicit signature_scheme 1 must keep verifying via legacy/RDF paths"
        );
        record.signature_scheme = None;
    }

    /// A supersession keeps the original `created_at` and stamps no retirement
    /// time, so the lifecycle fields alone under-report how recent the stored
    /// state is. A first-delivered older supersession from another generation
    /// must not replace the newer one on the strength of a lower event time the
    /// record never recorded.
    #[test]
    fn a_supersession_keeps_its_applied_time_across_origin_changes() {
        let (mesh, outbox) = fixture("cross-origin-supersession-time", None);
        let id = Uuid::now_v7();
        let newer_target = Uuid::now_v7();
        let delayed_target = Uuid::now_v7();

        let mut create = created(&id.to_string(), shareable_metadata());
        create.ts = 1_700_000_100;
        create.bus_seq = Some(100);
        create.bus_key = Some("1:100:create".to_string());
        outbox.append(&create).unwrap();
        drain_once(&outbox, &mesh, "node-a").unwrap();

        let mut supersede = created(&id.to_string(), shareable_metadata());
        supersede.op = OP_SUPERSEDED.to_string();
        supersede.superseded_by = Some(newer_target.to_string());
        supersede.ts = 1_700_000_300;
        supersede.bus_seq = Some(101);
        supersede.bus_key = Some("1:101:retire".to_string());
        supersede.stable_op_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"1:101:retire");
        outbox.append(&supersede).unwrap();
        let applied = drain_once(&outbox, &mesh, "node-a").unwrap();
        assert_eq!(applied.applied, 1, "{applied:?}");
        assert_eq!(
            stored_record(&mesh, &id).lifecycle.superseded_by,
            Some(newer_target)
        );

        // First delivery from another generation, at an older event time. Its
        // sequence is unrelated, so only the recorded applied time can place it.
        let mut delayed = created(&id.to_string(), shareable_metadata());
        delayed.op = OP_SUPERSEDED.to_string();
        delayed.superseded_by = Some(delayed_target.to_string());
        delayed.ts = 1_700_000_200;
        delayed.bus_seq = Some(50);
        delayed.bus_key = Some("2:50:retire".to_string());
        delayed.stable_op_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"2:50:retire");
        outbox.append(&delayed).unwrap();
        let report = drain_once(&outbox, &mesh, "node-b").unwrap();

        assert_eq!(report.applied, 0, "the t=200 event is older: {report:?}");
        assert_eq!(report.already_applied, 1, "{report:?}");
        assert_eq!(
            stored_record(&mesh, &id).lifecycle.superseded_by,
            Some(newer_target),
            "the t=300 supersession must not be replaced by the delayed t=200 one"
        );
    }

    /// The crash window between the record commit and the outbox
    /// mark-committed: a generation-1 supersession stays pending, a
    /// generation-2 archive lands, then the supersession is retried. Both
    /// events share one second, so event time cannot separate them; the
    /// per-origin watermark must.
    #[test]
    fn a_crash_replayed_supersession_cannot_overwrite_an_intervening_archive() {
        let (mesh, _outbox) = fixture("intervened-replay", None);
        let id = Uuid::now_v7();
        let policy = mesh.manifest().policy.clone();
        let epoch = mesh.manifest().epoch;
        let at = 1_700_000_000;

        let mut create = created(&id.to_string(), shareable_metadata());
        create.ts = at;
        create.bus_seq = Some(19);
        create.bus_key = Some("1:19:create".to_string());
        let (outcome, _) = apply_one(&create, &mesh, "node-a", &policy, epoch).unwrap();
        assert!(matches!(outcome, ApplyOutcome::Applied), "create");

        let mut supersede = created(&id.to_string(), shareable_metadata());
        supersede.op = OP_SUPERSEDED.to_string();
        supersede.superseded_by = Some(Uuid::now_v7().to_string());
        supersede.ts = at;
        supersede.bus_seq = Some(20);
        supersede.bus_key = Some("1:20:retire".to_string());
        // Explicit durable ids: with equal event times the revision id is the
        // tie-break, so the archive must carry the higher one to be the later
        // revision. (Sequences are per-origin and never compared across them.)
        supersede.stable_op_id = Uuid::from_u128(20);
        let (outcome, _) = apply_one(&supersede, &mesh, "node-a", &policy, epoch).unwrap();
        assert!(matches!(outcome, ApplyOutcome::Applied), "supersede");

        // A different generation archives the record in the SAME second.
        let mut archive = created(&id.to_string(), shareable_metadata());
        archive.op = OP_ARCHIVED.to_string();
        archive.ts = at;
        archive.bus_seq = Some(100);
        archive.bus_key = Some("2:100:retire".to_string());
        archive.stable_op_id = Uuid::from_u128(100);
        let (outcome, _) = apply_one(&archive, &mesh, "node-a", &policy, epoch).unwrap();
        assert!(matches!(outcome, ApplyOutcome::Applied), "archive");
        assert_eq!(
            stored_record(&mesh, &id).lifecycle.state,
            LifecycleState::Archived
        );

        // Retry of the pending generation-1 supersession.
        let (outcome, _) = apply_one(&supersede, &mesh, "node-a", &policy, epoch).unwrap();
        assert!(
            matches!(outcome, ApplyOutcome::AlreadyApplied),
            "the replayed supersession must be consumed, not re-applied"
        );
        assert_eq!(
            stored_record(&mesh, &id).lifecycle.state,
            LifecycleState::Archived,
            "the intervening archive must survive the replay"
        );
    }

    /// Two independent origins can stamp the same epoch second. With equal
    /// event times neither event causally knows the other, and "whichever
    /// outbox drained last wins" would make the stored state depend on
    /// delivery order. The durable revision id (`update_id`) breaks the tie,
    /// so both delivery orders converge on the same winner. Per-origin
    /// sequence numbers are never part of the comparison.
    #[test]
    fn equal_second_independent_events_converge_on_one_winner() {
        fn run(high_first: bool) -> (Option<Uuid>, ApplyOutcome) {
            let (mesh, _outbox) = fixture("equal-second-order", None);
            let id = Uuid::now_v7();
            let policy = mesh.manifest().policy.clone();
            let epoch = mesh.manifest().epoch;
            let at = 1_700_000_000;
            let target_high = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"equal-second-high");
            let target_low = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"equal-second-low");

            let mut create = created(&id.to_string(), shareable_metadata());
            create.ts = at - 100;
            create.bus_seq = Some(10);
            create.bus_key = Some("0:10:create".to_string());
            let (outcome, _) = apply_one(&create, &mesh, "node-a", &policy, epoch).unwrap();
            assert!(matches!(outcome, ApplyOutcome::Applied));

            // Same second, independent origins: the durable revision id
            // decides, not arrival order. The low counter carries the HIGH id
            // on purpose: if sequence numbers leaked back into the comparison
            // the wrong event would win.
            let mut high = created(&id.to_string(), shareable_metadata());
            high.op = OP_SUPERSEDED.to_string();
            high.superseded_by = Some(target_high.to_string());
            high.ts = at;
            high.bus_seq = Some(1);
            high.bus_key = Some("2:1:retire".to_string());
            high.stable_op_id = Uuid::from_u128(2);

            let mut low = created(&id.to_string(), shareable_metadata());
            low.op = OP_SUPERSEDED.to_string();
            low.superseded_by = Some(target_low.to_string());
            low.ts = at;
            low.bus_seq = Some(100);
            low.bus_key = Some("1:100:retire".to_string());
            low.stable_op_id = Uuid::from_u128(1);

            let (first, second) = if high_first { (high, low) } else { (low, high) };
            let (first_outcome, _) = apply_one(&first, &mesh, "node-a", &policy, epoch).unwrap();
            assert!(matches!(first_outcome, ApplyOutcome::Applied));
            let (second_outcome, _) = apply_one(&second, &mesh, "node-a", &policy, epoch).unwrap();
            (
                stored_record(&mesh, &id).lifecycle.superseded_by,
                second_outcome,
            )
        }

        let (forward_target, forward_second) = run(true);
        let (reverse_target, reverse_second) = run(false);
        let high = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"equal-second-high");
        assert_eq!(forward_target, Some(high), "the higher identity wins");
        assert_eq!(
            reverse_target,
            Some(high),
            "the same winner in either delivery order"
        );
        assert!(
            matches!(forward_second, ApplyOutcome::AlreadyApplied),
            "the lower identity is stale once the higher one landed"
        );
        assert!(
            matches!(reverse_second, ApplyOutcome::Applied),
            "the higher identity applies over the lower one"
        );
    }

    /// A definition is its content AND its structured metadata. `taxonomy.rs`
    /// keeps `metadata.concept.broader` out of `content`, so a recreated
    /// outbox can present the same summary text with a different definition;
    /// content-only collision detection would silently overwrite the accepted
    /// one instead of preserving both.
    #[test]
    fn a_recreated_outbox_cannot_overwrite_structured_metadata() {
        let (mesh, outbox) = fixture("recreated-outbox-metadata", None);
        let raw_id = "concept-agent-memory-v1";
        let derived = super::parse_or_derive_mesh_uuid("ns", "concept", raw_id).unwrap();

        let mut first = created(
            raw_id,
            json!({
                "eligibility": "shareable",
                "concept": {
                    "pref_label": "Agent memory",
                    "broader": ["concept-agents-v1"],
                },
            }),
        );
        first.memory_type = "concept".to_string();
        first.bus_seq = Some(100);
        first.bus_key = Some("1:100:create".to_string());
        outbox.append(&first).unwrap();
        drain_once(&outbox, &mesh, "node-a").unwrap();

        // Recreated outbox on the same node, same summary text, different
        // structured definition.
        let mut second = created(
            raw_id,
            json!({
                "eligibility": "shareable",
                "concept": {
                    "pref_label": "Agent memory",
                    "broader": ["concept-memory-v1"],
                },
            }),
        );
        second.memory_type = "concept".to_string();
        second.ts += 10;
        second.bus_seq = Some(1);
        second.bus_key = Some("2:1:create".to_string());
        second.stable_op_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"2:1:create");
        outbox.append(&second).unwrap();
        let report = drain_once(&outbox, &mesh, "node-a").unwrap();

        assert_eq!(
            report.applied, 0,
            "must not overwrite the accepted definition: {report:?}"
        );
        assert_eq!(
            report.conflicted, 1,
            "the competing definition must be preserved: {report:?}"
        );
        let stored = stored_record(&mesh, &derived);
        assert_eq!(
            stored.metadata["concept"]["broader"],
            json!(["concept-agents-v1"]),
            "the accepted definition is untouched"
        );
    }
}
