//! Mesh record — one file per memory or procedure in the SynapticMesh repo.
//!
//! See `docs/superpowers/specs/2026-10-10-synaptic-mesh-design.md` §"Record format".
//!
//! The wire format is `synaptic-mesh-record/v1`. The on-disk JSON file holds
//! exactly one record; the file path is `<namespace>/memories/<id>.json` or
//! `<namespace>/procedures/<id>.json`.
//!
//! The `LifecycleState` enum is the state machine for the spec's allowed
//! transitions (`tests::transitions_match_spec_table` enforces the table from
//! §"Lifecycle state machine" and §"Concurrent merge policy").

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// On-disk schema version. Bumping is a breaking change for older daemons.
pub const MESH_RECORD_SCHEMA_VERSION: &str = "synaptic-mesh-record/v1";

/// Signing-scheme version for whole-record canonical-JSON signatures, which
/// authenticate the ordering metadata (`bus_generation`, `applied_origins`).
/// Legacy records carry `None` (or an explicit `1`).
pub const SIGNATURE_SCHEME_WHOLE_RECORD_V2: u8 = 2;
/// Explicit legacy v1 stamp: known like None, never an unknown scheme.
pub const SIGNATURE_SCHEME_LEGACY_V1: u8 = 1;

/// Optional RDF projection block for a mesh record (canonical N-Quads).
///
/// Per spec §5.2g: `RdfBlock { schema, format, canonical_hash, quads }`.
/// `schema` = "neurostrata-rdf-record/v1", `format` = "n-quads",
/// `canonical_hash` = "sha256:<hex>", `quads` = canonical N-Quads text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RdfBlock {
    pub schema: String,
    pub format: String,
    pub canonical_hash: String,
    pub quads: String,
}

/// What ONE outbox incarnation has delivered to a record: the origin identity
/// is the writing node, so two nodes that happen to draw the same generation
/// number keep separate watermarks instead of collapsing into one slot (J7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginWatermark {
    /// Highest sequence from this origin that a record has accepted.
    pub seq: u64,
    /// Newest event time (unix seconds) accepted from this origin.
    pub at: i64,
}

/// What one outbox generation has already delivered to a record.
///
/// Outbox sequences are per-origin counters: a recreated outbox restarts at 1
/// and two nodes' outboxes are independent. A replay is therefore only
/// recognisable against the history of what each origin already delivered, not
/// against the single sequence of the record's latest revision.
///
/// `seq`/`at` are the aggregate maxima across every origin, kept first-class so
/// a reader that predates [`Self::origins`] still sees a conservative watermark
/// (it can only suppress, never roll back). Readers that understand `origins`
/// attribute each delivery to its origin and never trust one outbox's sequence
/// for another's. The aggregate is NOT the ordering identity: when it disagrees
/// with the per-origin view, the per-origin view wins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedOrigin {
    /// Highest sequence from this generation that a record has accepted,
    /// across every origin.
    pub seq: u64,
    /// Newest event time (unix seconds) accepted from this generation, across
    /// every origin. Event time is the only ordering available ACROSS origins.
    pub at: i64,
    /// Per-origin watermarks keyed by the node identity that produced the
    /// delivery. Empty on records written before origin attribution existed;
    /// such a record's aggregate is treated as one anonymous origin.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub origins: BTreeMap<String, OriginWatermark>,
}

impl AppliedOrigin {
    /// A watermark with no origin attribution yet.
    pub fn new(seq: u64, at: i64) -> Self {
        Self {
            seq,
            at,
            origins: BTreeMap::new(),
        }
    }

    /// What `origin` has already delivered under this generation, if known.
    ///
    /// A legacy record (no per-origin attribution, `origins` empty) returns
    /// `None`: its aggregate cannot be attributed to `origin`, so callers must
    /// not use it to suppress a different origin's first delivery (K5). Use
    /// [`Self::legacy_aggregate`] when the unattributed aggregate is needed.
    pub fn for_origin(&self, origin: &str) -> Option<OriginWatermark> {
        self.origins.get(origin).copied()
    }

    /// The unattributed aggregate watermark carried by a legacy record (one
    /// with no per-origin attribution). `None` when per-origin attribution is
    /// present, because the aggregate must not stand in for a named origin.
    // Only the K5 regression test reads it today; the explicit API (rather
    // than reaching into the fields) is kept so a future caller can opt in.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn legacy_aggregate(&self) -> Option<OriginWatermark> {
        if self.origins.is_empty() {
            Some(OriginWatermark {
                seq: self.seq,
                at: self.at,
            })
        } else {
            None
        }
    }

    /// Merge one delivery into both the per-origin slot and the aggregate.
    pub fn record(&mut self, origin: &str, seq: u64, at: i64) {
        self.seq = self.seq.max(seq);
        self.at = self.at.max(at);
        let slot = self
            .origins
            .entry(origin.to_string())
            .or_insert(OriginWatermark { seq, at });
        slot.seq = slot.seq.max(seq);
        slot.at = slot.at.max(at);
    }
}

/// A single mesh record (memory or procedure).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeshRecord {
    pub schema_version: String,
    pub id: Uuid,
    pub namespace: String,
    /// Memory type from the NeuroStrata vocabulary: `rule`, `fact`,
    /// `procedure`, or `action_type`. The mesh is closed over this set
    /// (`SHAREABLE_MEMORY_TYPES` in `synaptic_mesh/import.rs`); an unknown
    /// value — including `action_receipt` and `structural` — is rejected at
    /// import time.
    pub memory_type: String,
    pub lifecycle: Lifecycle,
    /// Type-specific content. For `procedure`, this carries the definition
    /// (trigger, initial budget, valid_to, rehearsal_script). Embeddings are
    /// NOT shared.
    pub content: serde_json::Value,
    /// Per-record metadata. `eligibility` and `trust` are the gate fields
    /// the mesh-worker consults at publish time.
    pub metadata: serde_json::Value,
    /// Optional RDF projection (canonical N-Quads + SHA-256). None for
    /// records that have not been projected yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rdf: Option<RdfBlock>,
    pub relationships: Vec<Relationship>,
    /// Monotonic per-record id. Bumps on every accepted change. The pull
    /// diff uses `(id, update_id)` as the identity tuple; a record at the
    /// same `update_id` is a no-op.
    pub update_id: Uuid,
    /// Durable event sequence of the operation that wrote this revision.
    /// Revision ids derived from a bus key are UUIDv5 and carry NO time
    /// ordering, so a durable replay must be ordered by its sequence instead
    /// of by `update_id`. Legacy/local records leave this `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bus_seq: Option<u64>,
    /// The outbox generation that produced `bus_seq`. A sequence is only
    /// comparable with another sequence from the same generation: a recreated
    /// outbox restarts at 1, and two nodes' outboxes are independent counters.
    /// `None` for records written before this field existed; those fall back to
    /// the previous global-sequence comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bus_generation: Option<u64>,
    /// Per-origin applied watermarks, keyed by `bus_generation`: what each
    /// outbox generation has already delivered to this record. Preserved
    /// across origin changes so an intervened replay (an older pending event
    /// retried after a newer event from another generation landed) is
    /// recognised instead of overwriting the newer state. Like
    /// `bus_generation`, it is covered by the signature: a tampered watermark
    /// fails verification.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub applied_origins: BTreeMap<u64, AppliedOrigin>,
    /// The mesh epoch when this record was first published. Two gates compare
    /// it against the mesh manifest's current epoch: `import::epoch_gate`
    /// refuses to *replay* a record born in an older epoch, and the
    /// mesh-worker's `drain_once` refuses to *publish* an outbox entry born in
    /// an older epoch (quarantined, not replayed into the new epoch).
    pub origin_mesh_epoch: u32,
    /// Local trust flag. Mirrors the spec's trust model.
    pub trust: super::manifest::Trust,
    /// Version of the signing scheme the signature below was produced under.
    ///
    /// `Some(2)` = the whole-record canonical-JSON payload, which includes
    /// the ordering metadata (`bus_generation`, `applied_origins`). It is
    /// stamped by every signature current code produces, and it is itself
    /// covered by the payload: a v2 record whose ordering fields were stripped
    /// no longer verifies, so it cannot be downgraded to the v1 scheme (J2).
    ///
    /// `None` / `Some(1)` = a legacy record. Its signature may be the v1
    /// canonical-JSON payload (ordering metadata excluded) or the RDF-only
    /// payload; both are accepted only as legacy verification outcomes, and
    /// any ordering metadata they carry is unauthenticated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_scheme: Option<u8>,
    /// Optional Ed25519 signature.
    ///
    /// Records signed by current code carry a signature over the
    /// canonical-JSON payload — the whole record (see `sign_record` in
    /// `worker.rs`). Records signed by older code may carry a signature
    /// over the RDF payload (canonical N-Quads + update_id +
    /// origin_mesh_epoch) instead, which import verifies as RDF-only
    /// (see `verify_record_signature` in `import.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// Optional DID of the signing node (`did:key:z6Mk...` or `did:neurostrata:node:<id>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer_did: Option<String>,
    /// Optional hex-encoded 32-byte Ed25519 public key (`64` lowercase hex chars).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key: Option<String>,
    /// Optional streaming RDF delta patch (`neurostrata-rdf-patch/v1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<crate::streaming::Stream>,
}

/// Lifecycle state and provenance for a mesh record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lifecycle {
    pub state: LifecycleState,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
    pub superseded_by: Option<Uuid>,
    pub archived_at: Option<DateTime<Utc>>,
    pub tombstoned_at: Option<DateTime<Utc>>,
}

/// Allowed transitions per spec. The state machine is closed; an unknown
/// transition is refused at apply time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LifecycleState {
    Active,
    Archived,
    Superseded,
    Tombstoned,
}

impl std::fmt::Display for LifecycleState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LifecycleState::Active => f.write_str("active"),
            LifecycleState::Archived => f.write_str("archived"),
            LifecycleState::Superseded => f.write_str("superseded"),
            LifecycleState::Tombstoned => f.write_str("tombstoned"),
        }
    }
}

impl std::str::FromStr for LifecycleState {
    type Err = String;

    /// The wire form is lowercase (see [`Display`]); an unknown token is an
    /// error so a future state never silently reads as "active". Import uses
    /// this to turn a stored `metadata.mesh.lifecycle_state` back into the
    /// enum before gating a candidate transition.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "active" => Ok(LifecycleState::Active),
            "archived" => Ok(LifecycleState::Archived),
            "superseded" => Ok(LifecycleState::Superseded),
            "tombstoned" => Ok(LifecycleState::Tombstoned),
            other => Err(format!("unknown lifecycle state {other:?}")),
        }
    }
}

/// A typed edge between two records. Today: `supersedes` (terminal) and
/// `references` (non-terminal link).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Relationship {
    pub kind: String,
    pub target: Uuid,
}

impl LifecycleState {
    /// Returns true iff `self -> next` is an allowed transition per the spec
    /// §"Lifecycle state machine" rules. Delegates to the pure kernel function.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn can_transition_to(self, next: LifecycleState) -> bool {
        let self_kernel = self.to_kernel();
        let next_kernel = next.to_kernel();
        crate::formal_kernel::lifecycle_can_transition(self_kernel, next_kernel)
    }

    /// Returns true iff this state is terminal (no further forward
    /// transitions allowed except tombstoning, which is the only escape).
    /// Delegates to the pure kernel function.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_terminal(self) -> bool {
        crate::formal_kernel::lifecycle_is_terminal(self.to_kernel())
    }

    /// Converts to the kernel's `KernelLifecycleState` for formal-verification wiring.
    pub fn to_kernel(self) -> crate::formal_kernel::KernelLifecycleState {
        match self {
            LifecycleState::Active => crate::formal_kernel::KernelLifecycleState::Active,
            LifecycleState::Archived => crate::formal_kernel::KernelLifecycleState::Archived,
            LifecycleState::Superseded => crate::formal_kernel::KernelLifecycleState::Superseded,
            LifecycleState::Tombstoned => crate::formal_kernel::KernelLifecycleState::Tombstoned,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record_at(state: LifecycleState) -> MeshRecord {
        MeshRecord {
            schema_version: MESH_RECORD_SCHEMA_VERSION.to_string(),
            id: Uuid::nil(),
            namespace: "ns".to_string(),
            memory_type: "rule".to_string(),
            lifecycle: Lifecycle {
                state,
                created_at: DateTime::parse_from_rfc3339("2026-10-10T12:00:00+00:00")
                    .unwrap()
                    .with_timezone(&Utc),
                created_by: "node-abc".to_string(),
                superseded_by: None,
                archived_at: None,
                tombstoned_at: None,
            },
            content: serde_json::json!({"text": "fixture"}),
            metadata: serde_json::json!({"eligibility": "shareable"}),
            rdf: None,

            relationships: vec![],
            update_id: Uuid::nil(),
            bus_seq: None,
            bus_generation: None,
            applied_origins: BTreeMap::new(),
            origin_mesh_epoch: 1,
            trust: super::super::manifest::Trust::Trusted,
            signature: None,
            signer_did: None,
            public_key: None,
            signature_scheme: None,
            patch: None,
        }
    }

    /// F0139/K5: a legacy aggregate (no per-origin attribution) must not
    /// suppress a new origin's first delivery. `for_origin` returns None so
    /// callers cannot mistake the unattributed aggregate for that origin's
    /// history; `legacy_aggregate` exposes the aggregate explicitly.
    #[test]
    fn legacy_aggregate_does_not_impersonate_a_new_origin() {
        let legacy = AppliedOrigin::new(42, 1_700_000_000);
        assert!(
            legacy.for_origin("node-a").is_none(),
            "legacy aggregate must not suppress a new origin's first delivery"
        );
        let agg = legacy.legacy_aggregate().expect("legacy aggregate present");
        assert_eq!(agg.seq, 42);
        assert_eq!(agg.at, 1_700_000_000);

        let mut attributed = AppliedOrigin::new(42, 1_700_000_000);
        attributed.record("node-a", 7, 1_700_000_100);
        assert!(attributed.for_origin("node-a").is_some());
        assert!(attributed.for_origin("node-b").is_none());
        assert!(
            attributed.legacy_aggregate().is_none(),
            "attributed watermark must not expose a legacy aggregate"
        );
    }

    #[test]
    fn transitions_match_spec_table() {
        use LifecycleState::*;
        // Allowed transitions from §"Lifecycle state machine".
        let allowed: &[(LifecycleState, LifecycleState)] = &[
            (Active, Archived),
            (Archived, Active),
            (Active, Superseded),
            (Archived, Superseded),
            (Active, Tombstoned),
            (Archived, Tombstoned),
            (Superseded, Tombstoned),
        ];
        for (from, to) in allowed {
            assert!(
                from.can_transition_to(*to),
                "spec-allowed transition {:?} -> {:?} refused",
                from,
                to
            );
        }

        // All other pairs must be refused. Exhaust the cross-product of
        // states excluding the allowed set.
        let all = [Active, Archived, Superseded, Tombstoned];
        let mut refused_count = 0;
        for from in all {
            for to in all {
                if allowed.contains(&(from, to)) {
                    continue;
                }
                assert!(
                    !from.can_transition_to(to),
                    "forbidden transition {:?} -> {:?} was accepted",
                    from,
                    to
                );
                refused_count += 1;
            }
        }
        // Sanity check: there should be 16 - 7 = 9 forbidden pairs in the
        // 4x4 cross product. If the allowed set ever changes this number
        // shifts and the test fails loudly.
        assert_eq!(refused_count, 9, "transition matrix changed shape");
    }

    #[test]
    fn retired_ids_never_reactivate() {
        // Spec rule: superseded -> active and tombstoned -> active are
        // forbidden. A retired ID must get a new linked ID, not be revived.
        assert!(!LifecycleState::Superseded.can_transition_to(LifecycleState::Active));
        assert!(!LifecycleState::Tombstoned.can_transition_to(LifecycleState::Active));
        // Self-transitions are also forbidden (would be a no-op anyway).
        for s in [
            LifecycleState::Active,
            LifecycleState::Archived,
            LifecycleState::Superseded,
            LifecycleState::Tombstoned,
        ] {
            assert!(
                !s.can_transition_to(s),
                "self-transition {:?} -> {:?} was accepted",
                s,
                s
            );
        }
    }

    #[test]
    fn tombstoned_is_terminal() {
        // The only forward escape from tombstoned is to... nothing. A
        // tombstoned record is permanent. (Filter-repo purge is an
        // epoch-migration operator action, not a transition.)
        assert!(LifecycleState::Tombstoned.is_terminal());
        // Superseded is "soft terminal" — tombstoning is its only forward
        // hop. is_terminal returns false because there's still one hop.
        assert!(!LifecycleState::Superseded.is_terminal());
        assert!(!LifecycleState::Active.is_terminal());
        assert!(!LifecycleState::Archived.is_terminal());
    }

    #[test]
    fn record_round_trips_through_serde_json() {
        let r = record_at(LifecycleState::Active);
        let json = serde_json::to_string(&r).expect("serialize record");
        let restored: MeshRecord = serde_json::from_str(&json).expect("deserialize record");
        assert_eq!(restored, r, "record must round-trip byte-identical");
    }

    #[test]
    fn lifecycle_state_serializes_lowercase() {
        // Wire format is lowercase ("active", "archived", "superseded",
        // "tombstoned").
        for (s, expected) in [
            (LifecycleState::Active, r#""active""#),
            (LifecycleState::Archived, r#""archived""#),
            (LifecycleState::Superseded, r#""superseded""#),
            (LifecycleState::Tombstoned, r#""tombstoned""#),
        ] {
            assert_eq!(serde_json::to_string(&s).unwrap(), expected);
        }
    }

    #[test]
    fn record_schema_version_is_pinned() {
        assert_eq!(MESH_RECORD_SCHEMA_VERSION, "synaptic-mesh-record/v1");
    }
}
