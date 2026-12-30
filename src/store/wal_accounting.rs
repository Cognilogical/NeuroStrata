//! One zero-record accounting model for every WAL recovery arm (`#207`).
//!
//! The recovery funnel in [`crate::store::ladybug::LadybugStore::with_system_config`]
//! has four arms that can end in a `CHECKPOINT`, a rename, or a reopen: the
//! plain verified open, the checksum-config mismatch reopen, the lenient
//! (unverified) replay, and the unreadable-WAL rename. Before `#207` only the
//! lenient replay arm had a zero-record guard, and that guard keyed on the
//! *active* `.wal` alone, so:
//!
//! * a frozen `<db>.wal.checkpoint` with no active `.wal` replayed zero records,
//!   was accepted, and the canonical frozen file was deleted by the engine;
//! * the checksum-mismatch arm checkpointed an empty replay and reported success;
//! * a WAL whose only `COMMIT` record was torn was refused as `DATA LOSS` even
//!   though nothing committed could be lost.
//!
//! # The model is **per side**
//!
//! The two files are accounted separately, never summed. Summing hides a total
//! loss of one side behind residual bytes on the other. Each side gets its own
//! verdict and the pair verdict is a commutative fold:
//!
//! ```text
//! CommittedLost  >  Unknown  >  ForeignWal  >  Deferred  >  Replayed  >  NothingCommitted  >  NoWal
//! ```
//!
//! A checkpoint claim is attributed **per side** and typed: `Observed` means the
//! scan saw a complete `CHECKPOINT` record, `InferredByDeletion` means the
//! engine removed a frozen WAL whose committed work it applied (the
//! applied-record count is *emulated* from the recovery facts, never claimed by
//! the engine). A completed `CHECKPOINT` record in the active WAL says nothing
//! about a frozen WAL that vanished.
//!
//! # Evidence is checksum-verified
//!
//! The scanner walks frames (`WALRecord::serializeWithLength`,
//! `storage/wal/wal_record.cpp:21-35`) and, for a checksums-on WAL, verifies the
//! DuckDB checksum the pinned engine writes (`common/checksum.cpp`, ported
//! verbatim below) over:
//!
//! * the 17-byte header payload, against the 8-byte trailer at offset 17;
//! * every frame's `u64 length ‖ payload`, against the 8-byte trailer that
//!   `ChecksumWriter::onObjectEnd` appends (`checksum_writer.cpp:52-61`), because
//!   `WAL::addNewWALRecordNoLock` wraps `serializeWithLength` in
//!   `onObjectBegin`/`onObjectEnd` (`wal.cpp:431-439`).
//!
//! Any mismatch is [`WalTail::Corrupt`] → [`CommitEvidence::Unknown`] → refuse.
//! This is what makes a single flipped length or type byte impossible to hide a
//! commit behind (the previous structural-only walk could be walked past a real
//! `COMMIT`; that is why this revision verifies).
//!
//! **Checksums-off WALs have no trailer.** Their walk cannot prove the absence
//! of a commit, so `pre > 0, post == 0, no commit found` is
//! [`CommitEvidence::Unverifiable`] → [`UnknownReason::UnverifiableWal`]: refuse
//! and preserve. That over-refuses a genuinely empty checksums-off WAL, and that
//! is the accepted operator policy: a WAL written without checksums cannot be
//! distinguished from one whose commit record was destroyed, and the runbook
//! path (inspect the preserved copy) is cheaper than silent loss.
//!
//! The scan is capped at [`MAX_SCAN_BYTES`]. A larger file is not walked: it
//! becomes [`SideVerdict::Deferred`] (defer to the verified open), never a
//! refusal and never an implicit "nothing committed".
//!
//! # Why "had a commit?" is the right question
//!
//! `WALReplayer::dryReplay` advances `offsetDeserialized` only on `COMMIT_RECORD`
//! and `CHECKPOINT_RECORD` (`wal_replayer.cpp:956-970`). When no such record
//! deserializes, the engine deletes the frozen WAL (`wal_replayer.cpp:674-679`)
//! or truncates the active one to 0 (`:807`). "Zero records replayed" therefore
//! means "no *committed* record was readable", not "the WAL held nothing".
//!
//! # Record layout
//!
//! Header: [`crate::store::wal_header`] (17 bytes, or 25 with a checksum).
//!
//! Frame payload: `[u8 type][type-specific fields][u64 ownerNameLen][ownerName]`.
//! Only three types have a fixed prefix before the trailer:
//!
//! | type | prefix | source |
//! |---|---|---|
//! | `COMMIT_RECORD = 2` | `type` only (9) | `records/commit_record.cpp:15-19` |
//! | `BEGIN_TRANSACTION_RECORD = 1` | `type` only (9) | `records/begin_transaction_record.cpp:15-19` |
//! | `CHECKPOINT_RECORD = 254` | `u64 bundleFormatVersion` (17) | `records/checkpoint_record.cpp:15-19` |
//!
//! `LOAD_EXTENSION_RECORD` (`records/load_extension_record.cpp:15-19`) and
//! `CREATE_INDEX_RECORD` (`records/create_index_record.cpp:21-37`) are variable,
//! as is every other type. `writeDebuggingInfo` is compiled out unless
//! `DESER_DEBUG` is set (`common/serializer/serializer.cpp:15-21`). All integers
//! are host-endian.
//!
//! This module is pure: it never touches the filesystem. Callers measure bytes
//! and scan bytes, then ask [`classify_pair`].

use crate::store::wal_header::{HeaderRead, read_header};

/// `WALRecordType::BEGIN_TRANSACTION_RECORD` (`wal_record_base.h:21`).
pub const BEGIN_TRANSACTION_RECORD_TYPE: u8 = 1;

/// `WALRecordType::COMMIT_RECORD` (`wal_record_base.h:22`).
pub const COMMIT_RECORD_TYPE: u8 = 2;

/// `WALRecordType::CHECKPOINT_RECORD` (`wal_record_base.h:39`).
pub const CHECKPOINT_RECORD_TYPE: u8 = 254;

/// Smallest possible record: `u8 type` + `u64 ownerNameLen`.
pub const MIN_RECORD_LEN: u64 = 9;

/// Upper bound for a single record's declared length. No record this crate has
/// ever observed comes close; the bound exists so a scrambled `0xFFFF…` length is
/// `Corrupt` (refuse) instead of a "torn" frame (which could be accepted).
pub const MAX_PLAUSIBLE_RECORD_BYTES: u64 = 1 << 30;

/// Largest WAL the scanner will walk.
///
/// Headroom over the engine's own auto-checkpoint threshold: `autoCheckpoint`
/// defaults to true with `checkpointThreshold = 16777216` (16 MiB,
/// `include/main/database.h:81`; `lbug/src/database.rs:60-63`), so a healthy
/// crash can leave a WAL at or above 16 MiB. 64 MiB keeps a fully verifiable
/// 16–64 MiB WAL classifiable; anything larger is *deferred*, never refused.
/// The caller reads at most `cap + 1` bytes.
pub const MAX_SCAN_BYTES: u64 = 64 << 20;

/// The `WALRecordType` values the pinned engine can write
/// (`wal_record_base.h:18-40`). `0` (`INVALID_RECORD`) is deliberately absent.
const KNOWN_RECORD_TYPES: [u8; 17] = [
    1, 2, 13, 14, 15, 16, 17, 18, 19, 30, 31, 32, 33, 34, 35, 100, 254,
];

/// Bytes from the start of the payload through `ownerNameLen` for types whose
/// payload prefix is fixed. `None` means the prefix is variable (opaque).
const fn fixed_prefix_len(record_type: u8) -> Option<u64> {
    match record_type {
        BEGIN_TRANSACTION_RECORD_TYPE | COMMIT_RECORD_TYPE => Some(MIN_RECORD_LEN),
        CHECKPOINT_RECORD_TYPE => Some(17),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// DuckDB checksum, ported from lbug 0.22.3 `common/checksum.cpp`
// ---------------------------------------------------------------------------
//
// The engine's `ChecksumWriter`/`ChecksumReader` call `common::checksum(buffer,
// size)` over the bytes between `onObjectBegin` and `onObjectEnd`. The function
// is DuckDB's (`duckdb v1.3-ossivalis`, MIT), and this port is literal: 8-byte
// blocks hashed with the `finalizer` multiply, then the 0-7 byte remainder with
// the MurmurHash-style tail.

/// `checksum(uint64_t)`: the per-block finalizer.
const fn checksum_block(x: u64) -> u64 {
    x.wrapping_mul(0xbf58_476d_1ce4_e5b9)
}

const REMAINDER_M: u64 = 0xc6a4_a793_5bd1_e995;
const REMAINDER_SEED: u64 = 0xe17a_1465;
const REMAINDER_R: u32 = 47;

/// `checksumRemainder` for 0-7 trailing bytes.
fn checksum_remainder(data: &[u8]) -> u64 {
    let len = data.len();
    let mut h = REMAINDER_SEED ^ (len as u64).wrapping_mul(REMAINDER_M);
    let blocks = len / 8;
    for i in 0..blocks {
        let mut k = u64::from_ne_bytes(data[i * 8..i * 8 + 8].try_into().unwrap());
        k = k.wrapping_mul(REMAINDER_M);
        k ^= k >> REMAINDER_R;
        k = k.wrapping_mul(REMAINDER_M);
        h ^= k;
        h = h.wrapping_mul(REMAINDER_M);
    }
    let tail = &data[blocks * 8..];
    // The C++ switch falls through from `len & 7` to case 1, XORing each byte at
    // its little-endian position, then multiplies once for case 1.
    for (i, byte) in tail.iter().enumerate() {
        h ^= (*byte as u64) << (8 * i);
    }
    if !tail.is_empty() {
        h = h.wrapping_mul(REMAINDER_M);
    }
    h ^= h >> REMAINDER_R;
    h = h.wrapping_mul(REMAINDER_M);
    h ^= h >> REMAINDER_R;
    h
}

/// `common::checksum(uint8_t*, size_t)` from the pinned engine, byte for byte.
///
/// `common/checksum.cpp:73-87`: start at 5381, XOR the finalizer of every
/// 8-byte block, then XOR the remainder hash when the size is not a multiple of
/// eight. Endianness is native, matching the `reinterpret_cast` the engine uses.
pub fn wal_checksum(buffer: &[u8]) -> u64 {
    let mut result: u64 = 5381;
    let blocks = buffer.len() / 8;
    for i in 0..blocks {
        let value = u64::from_ne_bytes(buffer[i * 8..i * 8 + 8].try_into().unwrap());
        result ^= checksum_block(value);
    }
    if !buffer.len().is_multiple_of(8) {
        result ^= checksum_remainder(&buffer[blocks * 8..]);
    }
    result
}

/// Which of the two WAL files a verdict is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SideSet(u8);

impl SideSet {
    pub const EMPTY: Self = Self(0);
    pub const ACTIVE: Self = Self(1);
    pub const FROZEN: Self = Self(2);
    pub const BOTH: Self = Self(3);

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// `"active"`, `"frozen"`, `"active+frozen"` or `"-"`.
    pub const fn label(self) -> &'static str {
        match self.0 {
            0 => "-",
            1 => "active",
            2 => "frozen",
            3 => "active+frozen",
            _ => "?",
        }
    }
}

/// Byte sizes of both WAL sides. `0` covers "absent" and "present but empty"
/// on purpose: no arm may key on existence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WalPairBytes {
    pub active: u64,
    pub frozen: u64,
}

impl WalPairBytes {
    /// Both sides empty. Test fixture value.
    #[allow(dead_code)]
    pub const ZERO: Self = Self {
        active: 0,
        frozen: 0,
    };
}

/// One of the two WAL files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalSide {
    Active,
    Frozen,
}

/// The sides a **successful** lenient open consumed.
///
/// The inner set is private and there is deliberately **no** `union`, `insert`
/// or `SideSet` accessor: the only way to build a value is [`consumed_sides`],
/// which never covers the active side. [`WalPairObservation::consumed`] is the
/// only way to attach one, so a call site cannot widen the set with
/// `.union(SideSet::ACTIVE)` without a compile error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConsumedSides(SideSet);

impl ConsumedSides {
    /// Nothing was consumed. Used when classifying a pre-open snapshot.
    pub const fn none() -> Self {
        Self(SideSet::EMPTY)
    }

    /// Whether the consumption covers one side. Read-only: there is no set
    /// algebra here, on purpose.
    pub const fn covers(self, side: WalSide) -> bool {
        match side {
            WalSide::Active => self.0.contains(SideSet::ACTIVE),
            WalSide::Frozen => self.0.contains(SideSet::FROZEN),
        }
    }

    /// Nothing was consumed. Read-only predicate used by the table tests.
    #[allow(dead_code)]
    pub const fn is_empty(self) -> bool {
        self.0.is_empty()
    }
}

/// Which sides a **successful** lenient open consumed, from the wiring's facts.
///
/// `WALReplayer::replayFrozenWAL` removes `<db>.wal.checkpoint` after either
/// replaying it to completion (`completeInterruptedCheckpoint`, which makes the
/// records durable) or reading nothing (`offsetDeserialized == 0`, which the
/// pre-replay scan reports as `Unknown`). Only the frozen side can be consumed
/// this way.
///
/// The active side is **never** consumed: `post == 0` on the active WAL means
/// the engine truncated it to zero without replaying (`replayActiveWAL`
/// truncates to `offsetDeserialized`, and only a commit moves that), so a
/// proven commit there is a loss, not a completed checkpoint. Returning it here
/// would turn that loss into a `Replayed` verdict.
pub const fn consumed_sides(
    pre: &WalPairBytes,
    post: &WalPairBytes,
    lenient_ok: bool,
) -> ConsumedSides {
    if !lenient_ok {
        return ConsumedSides::none();
    }
    if pre.frozen > 0 && post.frozen == 0 {
        ConsumedSides(SideSet::FROZEN)
    } else {
        ConsumedSides::none()
    }
}

/// What one side's pre-replay bytes prove about committed records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitEvidence {
    /// A complete `COMMIT_RECORD` frame (checksum-verified when the WAL has
    /// checksums).
    Some,
    /// A checksum-verified walk reached a sound end and held no commit.
    None,
    /// The WAL carries no checksums, so the walk cannot prove anything.
    Unverifiable,
    /// The bytes could not be attributed. Never treat this as `None`.
    Unknown,
}

/// What the engine reported about the replay it performed (`#228`).
///
/// The engine's `WALReplayInfo` carries `offsetDeserialized` and
/// `isLastRecordCheckpoint` — not an applied-record count — and the lbug
/// binding exposes neither (`neurostrata-5lam`). Until it does, the positive
/// evidence a *deleted* WAL can carry is an observed `CHECKPOINT` record or an
/// emulated applied-record count; this type models the missing signal so that
/// exposing it later is a wiring change, not a redesign.
///
/// [`emulate_applied_records`] derives the value the recovery funnel uses
/// today from what the failed open already proved about the WAL. The
/// `Unavailable` default stays the honest answer for every caller that has no
/// such fact: absence of a signal is not evidence of a replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppliedRecords {
    /// The engine confirmed that it applied at least one record.
    AtLeastOne,
    /// The engine confirmed that it applied no record.
    None,
    /// No engine signal is available.
    Unavailable,
}

/// The evidence that a WAL held committed or applied work (`#228`).
///
/// The recovery funnel emulates the engine's applied-record count, so the
/// evidence it emulates from must be evidence of **work**: a committed
/// transaction or an applied checkpoint. A frame that proves nothing — a lone
/// `BEGIN`, an incomplete frame — is not evidence, and the count it would
/// imply is zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum AppliedEvidence {
    /// The walk **proved** a `COMMIT_RECORD`, or the WAL ended in a valid
    /// observed `CHECKPOINT` record: there was committed work the engine could
    /// apply, and the bytes were authenticated.
    CommittedWork,
    /// The walk **saw** a `COMMIT_RECORD` in a sound walk but could not
    /// authenticate it: a checksums-off WAL, whose frames carry no trailer to
    /// verify.
    ///
    /// The engine's replay reads such a WAL under the WAL header's own
    /// setting — no verification — and applies the commit it finds, so the
    /// frame is committed work even though the bytes cannot be proved intact.
    /// This is the checksum-config-mismatch case (`#191`): the records are
    /// intact and only the checksum *setting* was wrong, so the lenient
    /// replay drains the WAL and the store reopens.
    UnverifiedCommittedWork,
    /// Nothing proves committed or applied work: no commit frame was seen in a
    /// sound walk and no valid checkpoint was observed.
    NoCommittedWork,
}

/// The engine's applied-record count, **emulated** from the recovery facts
/// (`#228`).
///
/// The lbug binding exposes neither `WALReplayInfo::offsetDeserialized` nor
/// `isLastRecordCheckpoint` (`neurostrata-5lam`), so the recovery funnel
/// emulates the count from what the failed open already proved about the WAL:
///
/// * `record_failure` — the open failed on a **record** the engine cannot
///   deserialize ("Corrupted wal file", "invalid WAL record type"). The
///   lenient replay reads the same bytes and stops at the same record, so the
///   engine applies nothing and removes the frozen WAL ("Nothing was
///   committed, so the frozen WAL holds nothing to keep",
///   `wal_replayer.cpp:674-679`). The applied-record count is zero.
/// * otherwise — the failure was at the **header** (the checksum-config
///   mismatch) or in a torn **tail**. The records themselves are intact, so
///   the engine replays them under the WAL header's own checksum setting and
///   only then retires the file. The applied-record count is at least one
///   **iff** the WAL held committed work to apply.
///
/// `evidence` is that committed-work evidence ([`AppliedEvidence`]): a commit
/// frame in a sound walk, or a valid observed `CHECKPOINT` record. It is
/// never "the WAL held some frames": a lone `BEGIN` frame commits nothing,
/// so the engine applies nothing and retires the file with
/// `offsetDeserialized == 0`.
///
/// The emulation never raises the replay claim on a record failure, so a
/// removed frozen WAL whose records are broken is never reported as a replay.
pub const fn emulate_applied_records(
    record_failure: bool,
    evidence: AppliedEvidence,
) -> AppliedRecords {
    if record_failure || matches!(evidence, AppliedEvidence::NoCommittedWork) {
        AppliedRecords::None
    } else {
        AppliedRecords::AtLeastOne
    }
}

/// The applied-record signal for a removed WAL, from the side's own scan
/// (`#228`).
///
/// A side whose bytes could not be scanned at all proves nothing, so the
/// signal is `None` — absence of evidence is not evidence of a replay.
pub fn emulated_applied_records(record_failure: bool, scan: Option<WalScan>) -> AppliedRecords {
    emulate_applied_records(
        record_failure,
        scan.map(|scan| scan.committed_work_evidence())
            .unwrap_or(AppliedEvidence::NoCommittedWork),
    )
}

/// How a WAL file's frame walk ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalTail {
    /// The file ended exactly on a frame boundary.
    Clean,
    /// The final frame is a torn write whose type and trailer validate.
    TornTail,
    /// The final frame is torn but could not be validated (variable payload, or
    /// too few bytes to check the trailer).
    TornTailUnvalidated,
    /// A frame boundary, checksum, or header cannot be trusted.
    Corrupt,
}

/// The result of walking one WAL file's frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalScan {
    pub header: HeaderRead,
    /// The header's own checksum matched (only meaningful when checksums are on).
    pub header_verified: bool,
    /// The file exceeded the scan cap and was not walked.
    pub oversized: bool,
    /// Complete frames walked before the stopping point.
    pub frames_parsed: u32,
    /// Complete frames whose trailer checksum matched.
    pub verified_frames: u32,
    /// Complete `COMMIT_RECORD` frames.
    pub commits: u32,
    /// The last complete frame's `WALRecordType`, if any.
    pub last_complete_type: Option<u8>,
    pub tail: WalTail,
}

impl WalScan {
    /// A file with no bytes.
    ///
    /// Test fixture and diagnostic value; the funnel gets its scans from
    /// [`scan_wal_with_cap`].
    #[allow(dead_code)]
    pub const EMPTY: Self = Self {
        header: HeaderRead::Absent,
        header_verified: false,
        oversized: false,
        frames_parsed: 0,
        verified_frames: 0,
        commits: 0,
        last_complete_type: None,
        tail: WalTail::Clean,
    };

    /// Whether this side ended with a complete `CHECKPOINT_RECORD` and no later
    /// record. `dryReplay` records exactly this as `isLastRecordCheckpoint`, and
    /// the engine only removes the WAL after applying that checkpoint
    /// (`wal_replayer.cpp:946-964`, `:674-679`). A torn tail *after* the
    /// checkpoint keeps the flag: the engine's switch never runs for the record
    /// that threw.
    pub const fn ended_in_checkpoint(self) -> bool {
        matches!(self.last_complete_type, Some(CHECKPOINT_RECORD_TYPE))
            && !matches!(self.tail, WalTail::Corrupt)
    }

    /// What these bytes prove about committed records.
    ///
    /// `None` requires a **checksum-verified** walk: a checksums-off WAL is
    /// `Unverifiable`, never `None`.
    pub const fn commit_evidence(self) -> CommitEvidence {
        match self.header {
            HeaderRead::Absent => CommitEvidence::None,
            HeaderRead::TooShort { .. } => CommitEvidence::Unknown,
            HeaderRead::Readable { checksums, .. } => {
                if self.commits > 0 {
                    return CommitEvidence::Some;
                }
                // A walk that could not be trusted at all is `Unknown`, whatever
                // the checksum setting: `Corrupt` must outrank the
                // "unverifiable" policy below.
                if self.oversized || matches!(self.tail, WalTail::Corrupt) {
                    return CommitEvidence::Unknown;
                }
                if !checksums {
                    // No trailer anywhere in the file: the walk cannot exclude a
                    // destroyed commit record.
                    return CommitEvidence::Unverifiable;
                }
                if !self.header_verified {
                    return CommitEvidence::Unknown;
                }
                match self.tail {
                    WalTail::Clean | WalTail::TornTail => CommitEvidence::None,
                    WalTail::TornTailUnvalidated => CommitEvidence::Unknown,
                    WalTail::Corrupt => CommitEvidence::Unknown,
                }
            }
        }
    }

    /// Whether this walk **proved** a committed record (`#228`).
    ///
    /// `commit_evidence` answers "was a commit frame seen?"; this answers the
    /// stronger question the recovery accounting needs: "did a *verified* walk
    /// prove that a commit existed?". It requires checksums in the file, a
    /// verified header, and every complete frame's trailer verified — so a
    /// checksums-off WAL never proves anything, and a frame whose trailer does
    /// not verify cannot be counted as proof either.
    pub const fn proved_commit(self) -> bool {
        self.commits > 0
            && self.header_verified
            && self.verified_frames == self.frames_parsed
            && !matches!(self.tail, WalTail::Corrupt)
            && matches!(
                self.header,
                HeaderRead::Readable {
                    checksums: true,
                    ..
                }
            )
    }

    /// Whether these bytes prove that the WAL held **work the engine could
    /// apply** (`#228`).
    ///
    /// This is the only evidence the applied-record emulation accepts:
    ///
    /// * a commit frame a sound walk **proved** ([`Self::proved_commit`]) — a
    ///   committed transaction the engine could apply; or
    /// * a valid **observed** `CHECKPOINT` record ([`Self::ended_in_checkpoint`])
    ///   — the engine applies that checkpoint and only then retires the file;
    /// * a commit frame a sound walk **saw** but could not authenticate — a
    ///   checksums-off WAL, whose frames carry no trailer to verify. The
    ///   engine's replay reads such a WAL under the WAL header's own setting
    ///   and applies the commit it finds, so the frame is committed work
    ///   (`#191`).
    ///
    /// It is deliberately *not* "the WAL held some frames": a lone `BEGIN`
    /// frame commits nothing, so the engine applies nothing and retires the
    /// file with `offsetDeserialized == 0`
    /// (`wal_replayer.cpp:604-700`). A frame walk that cannot be trusted
    /// proves nothing either: a walk that found a corrupt frame, a corrupt
    /// header, or a torn frame it could not validate has no committed work to
    /// offer, whatever frames it walked.
    pub const fn committed_work_evidence(self) -> AppliedEvidence {
        if self.proved_commit() || self.ended_in_checkpoint() {
            AppliedEvidence::CommittedWork
        } else if self.commits > 0 && self.sound_walk() {
            AppliedEvidence::UnverifiedCommittedWork
        } else {
            AppliedEvidence::NoCommittedWork
        }
    }

    /// Whether the walk itself can be trusted: no corrupt frame, no corrupt
    /// header, and nothing oversized.
    ///
    /// A checksums-off WAL has no trailer to authenticate its frames, so its
    /// walk is as sound as such a WAL can be: the frame boundaries and the
    /// record types were read, and nothing was found wrong with them.
    const fn sound_walk(self) -> bool {
        !self.oversized && !matches!(self.tail, WalTail::Corrupt)
    }
}

/// Walks one WAL file's frames with the default [`MAX_SCAN_BYTES`] cap.
///
/// Convenience for tests and tooling; the funnel reads a capped prefix and calls
/// [`scan_wal_with_cap`] so an oversized file is never read whole.
#[allow(dead_code)]
pub fn scan_wal(bytes: &[u8]) -> WalScan {
    scan_wal_with_cap(bytes, MAX_SCAN_BYTES)
}

/// Walks one WAL file's frames. `bytes` is the whole file (or the first
/// `cap + 1` bytes of it).
pub fn scan_wal_with_cap(bytes: &[u8], cap: u64) -> WalScan {
    let header = read_header(bytes);
    let (checksums, header_bytes) = match header {
        HeaderRead::Readable {
            checksums,
            header_bytes,
        } => (checksums, header_bytes),
        HeaderRead::Absent | HeaderRead::TooShort { .. } => {
            return WalScan {
                header,
                header_verified: false,
                oversized: false,
                frames_parsed: 0,
                verified_frames: 0,
                commits: 0,
                last_complete_type: None,
                tail: WalTail::Clean,
            };
        }
    };
    let mut scan = WalScan {
        header,
        header_verified: false,
        oversized: (bytes.len() as u64) > cap,
        frames_parsed: 0,
        verified_frames: 0,
        commits: 0,
        last_complete_type: None,
        tail: WalTail::Clean,
    };
    if scan.oversized {
        scan.tail = WalTail::Corrupt;
        return scan;
    }
    if checksums {
        // `WAL::writeHeader` is an object on the `ChecksumWriter`, so the header
        // payload is followed by `u64 checksum` at offset 17.
        if read_u64(bytes, 17) != wal_checksum(&bytes[..17]) {
            scan.tail = WalTail::Corrupt;
            return scan;
        }
        scan.header_verified = true;
    }

    let checksum_bytes: u64 = if checksums { 8 } else { 0 };
    let mut cursor: usize = header_bytes as usize;

    loop {
        let remaining = bytes.len() - cursor;
        if remaining == 0 {
            scan.tail = WalTail::Clean;
            return scan;
        }
        if remaining < 8 {
            // Not even a whole length prefix is on disk; the type cannot be
            // peeked, so this tail cannot be validated.
            scan.tail = WalTail::TornTailUnvalidated;
            return scan;
        }
        let record_length = read_u64(bytes, cursor);
        if !(MIN_RECORD_LEN..=MAX_PLAUSIBLE_RECORD_BYTES).contains(&record_length) {
            scan.tail = WalTail::Corrupt;
            return scan;
        }
        let frame_len = match record_length
            .checked_add(8)
            .and_then(|n| n.checked_add(checksum_bytes))
        {
            Some(n) => n,
            None => {
                scan.tail = WalTail::Corrupt;
                return scan;
            }
        };
        if frame_len > remaining as u64 {
            scan.tail = torn_tail(bytes, cursor, remaining, record_length);
            return scan;
        }
        let payload_end = cursor + 8 + record_length as usize;
        if checksums {
            // `ChecksumWriter::onObjectEnd`: the trailer covers `u64 length ‖ payload`.
            if read_u64(bytes, payload_end) != wal_checksum(&bytes[cursor..payload_end]) {
                scan.tail = WalTail::Corrupt;
                return scan;
            }
            scan.verified_frames = scan.verified_frames.saturating_add(1);
        }
        let record_type = bytes[cursor + 8];
        if !KNOWN_RECORD_TYPES.contains(&record_type) {
            scan.tail = WalTail::Corrupt;
            return scan;
        }
        if let Some(fixed) = fixed_prefix_len(record_type) {
            if record_length < fixed {
                scan.tail = WalTail::Corrupt;
                return scan;
            }
            // `ownerNameLen` sits at `payload_start + fixed - 8`, i.e. `cursor + fixed`.
            let owner_len = read_u64(bytes, cursor + fixed as usize);
            if owner_len != record_length - fixed {
                scan.tail = WalTail::Corrupt;
                return scan;
            }
        }
        scan.frames_parsed = scan.frames_parsed.saturating_add(1);
        if record_type == COMMIT_RECORD_TYPE {
            scan.commits = scan.commits.saturating_add(1);
        }
        scan.last_complete_type = Some(record_type);
        cursor += frame_len as usize;
    }
}

/// Classifies a final frame whose declared length runs past the end of the file.
fn torn_tail(bytes: &[u8], cursor: usize, remaining: usize, record_length: u64) -> WalTail {
    if remaining < 9 {
        return WalTail::TornTailUnvalidated;
    }
    let record_type = bytes[cursor + 8];
    if !KNOWN_RECORD_TYPES.contains(&record_type) {
        return WalTail::Corrupt;
    }
    match fixed_prefix_len(record_type) {
        Some(fixed) if record_length >= fixed => {
            if (remaining as u64) >= 8 + fixed {
                let owner_len = read_u64(bytes, cursor + fixed as usize);
                if owner_len == record_length - fixed {
                    WalTail::TornTail
                } else {
                    WalTail::Corrupt
                }
            } else if record_length == fixed {
                // Only the length and type are on disk; both agree with a
                // minimal record of this type.
                WalTail::TornTail
            } else {
                WalTail::TornTailUnvalidated
            }
        }
        Some(_) => WalTail::Corrupt,
        None => WalTail::TornTailUnvalidated,
    }
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_ne_bytes(buf)
}

/// Why a side's accounting could not reach a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownReason {
    /// The bytes could not be attributed (bad framing, checksum, or header).
    CommitEvidenceUnreadable,
    /// The WAL carries no checksums, so "nothing committed" is not provable.
    UnverifiableWal,
}

impl UnknownReason {
    /// Which reason a pair-level `Unknown` reports when both sides are unknown.
    /// Order-independent so the fold stays commutative.
    const fn severity(self) -> u8 {
        match self {
            UnknownReason::UnverifiableWal => 1,
            UnknownReason::CommitEvidenceUnreadable => 2,
        }
    }
}

/// What one WAL side did across the recovery open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideVerdict {
    /// Nothing before, nothing after.
    NoWal,
    /// Nothing before, bytes after: the open created a WAL header. Report.
    FreshWal { bytes: u64 },
    /// Bytes before, nothing after, no committed record among them. Lossless.
    NothingCommitted { uncommitted_bytes: u64 },
    /// A committed record existed and no bytes survive on this side.
    CommittedLost { pre_bytes: u64 },
    /// The side belongs to another database (the engine's `verifyDatabaseID`
    /// refused it). Arm D's contract: rename aside and report, do not refuse.
    ForeignWal { pre_bytes: u64 },
    /// The side is too large to classify before the open. Defer to the verified
    /// open; accounting is only needed if that open fails.
    Deferred {
        pre_bytes: u64,
        reason: DeferralReason,
    },
    /// Bytes survive, or the engine consumed a completed checkpoint.
    Replayed {
        pre_bytes: u64,
        residual_bytes: u64,
        truncated_bytes: u64,
        checkpoint: Option<CheckpointEvidence>,
    },
    /// Refuse or report; never silently accept.
    Unknown { reason: UnknownReason },
}

/// Why a side could not be classified before the open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferralReason {
    /// The file exceeds [`MAX_SCAN_BYTES`].
    ScanTooLarge,
}

/// How the "this side ended in a checkpoint" claim is supported.
///
/// The two are not interchangeable: `Observed` is a complete `CHECKPOINT` record
/// at the end of the WAL, while `InferredByDeletion` is the weaker fact that
/// the engine removed the frozen WAL after the WAL's records were replayed.
/// Operator text must not call the latter an observed checkpoint, and it must
/// not claim that a *successful replay* consumed the file: the engine also
/// removes a frozen WAL whose replay never applied anything (`#228`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointEvidence {
    /// The scan saw a complete `CHECKPOINT_RECORD` as the last record.
    Observed,
    /// The engine removed the frozen WAL after applying **at least one** of its
    /// records; no `CHECKPOINT` record was seen.
    ///
    /// The applied-record count is *emulated* from the recovery facts (`#228`),
    /// because the lbug binding exposes neither
    /// `WALReplayInfo::offsetDeserialized` nor `isLastRecordCheckpoint`
    /// (`neurostrata-5lam`). The emulation only claims an applied record when
    /// the WAL held **committed work** — a proved commit, a commit frame a
    /// sound walk saw but could not authenticate (a checksums-off WAL), or an
    /// observed `CHECKPOINT` — and never on a record-level failure. So this
    /// evidence says "the engine applied at least one record", not "the engine
    /// replayed the whole WAL".
    InferredByDeletion,
}

/// Per-side inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SideObservation {
    /// Bytes on this side before the recovery open (`0` when absent or empty).
    pub pre: u64,
    /// Bytes of this side actually handed to the scanner (`min(pre, cap + 1)`).
    /// Reported so an operator can see that an oversized file was not read.
    pub bytes_scanned: u64,
    /// Bytes on this side after the open and **before** any `CHECKPOINT`.
    pub post: u64,
    /// The pre-replay scan, required when `pre > 0`.
    pub scan: Option<WalScan>,
    /// The engine rejected this side as belonging to another database.
    ///
    /// Supplied by the arm from the `verifyDatabaseID` failure
    /// (`storage/file_db_id_utils.cpp:4-17`); the pure module deliberately does
    /// not re-derive it from the main DB header.
    pub foreign: bool,
}

impl SideObservation {
    pub const fn empty() -> Self {
        Self {
            pre: 0,
            bytes_scanned: 0,
            post: 0,
            scan: None,
            foreign: false,
        }
    }
}

/// Both sides, measured the same way, plus the consumption fact.
///
/// `consumed` is private so the only way to set it is [`Self::consumed`], which
/// takes the sealed [`ConsumedSides`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalPairObservation {
    pub active: SideObservation,
    pub frozen: SideObservation,
    consumed: ConsumedSides,
}

impl WalPairObservation {
    pub const fn new(active: SideObservation, frozen: SideObservation) -> Self {
        Self {
            active,
            frozen,
            consumed: ConsumedSides::none(),
        }
    }

    /// Attaches which sides a successful lenient open consumed.
    pub const fn consumed(mut self, consumed: ConsumedSides) -> Self {
        self.consumed = consumed;
        self
    }
}

/// One side's verdict, with **no** consumption. The only way to mark a side
/// consumed is [`WalPairObservation::consumed`] plus [`classify_pair`]; this
/// entry exists for the per-side table tests and future single-side callers.
#[allow(dead_code)]
pub fn classify_side(observation: SideObservation) -> SideVerdict {
    classify_side_with(observation, false, AppliedRecords::Unavailable, false)
}

/// Maps the accounting's commit evidence onto the formal kernel's closed
/// input space (`#228`).
///
/// The kernel owns the decision, so the funnel must hand it the same four
/// cases the Lean parity rows enumerate.
fn kernel_commit_evidence(
    evidence: CommitEvidence,
) -> crate::formal_kernel::KernelWalCommitEvidence {
    use crate::formal_kernel::KernelWalCommitEvidence;
    match evidence {
        CommitEvidence::Some => KernelWalCommitEvidence::CommitSeen,
        CommitEvidence::None => KernelWalCommitEvidence::NoCommit,
        CommitEvidence::Unverifiable => KernelWalCommitEvidence::Unverifiable,
        CommitEvidence::Unknown => KernelWalCommitEvidence::Unreadable,
    }
}

/// Classifies one side.
///
/// `applied` is the engine's replay result (`#228`): it is the only signal
/// that can make a *removed* WAL a replay, and it is
/// [`AppliedRecords::Unavailable`] until the binding exposes the engine's
/// replay result (`neurostrata-5lam`).
fn classify_side_with(
    observation: SideObservation,
    consumed_by_engine: bool,
    applied: AppliedRecords,
    failed_lenient_replay: bool,
) -> SideVerdict {
    let SideObservation {
        pre,
        bytes_scanned: _,
        post,
        scan,
        foreign,
    } = observation;
    if pre == 0 {
        return if post == 0 {
            SideVerdict::NoWal
        } else {
            SideVerdict::FreshWal { bytes: post }
        };
    }
    let scan = match scan {
        Some(scan) => scan,
        None => {
            return SideVerdict::Unknown {
                reason: UnknownReason::CommitEvidenceUnreadable,
            };
        }
    };
    // A scan of zero bytes cannot account for `pre > 0`: the caller must scan
    // the whole side. Without this, `Some(WalScan::EMPTY)` would claim
    // "nothing committed" for bytes that were never looked at.
    if matches!(scan.header, HeaderRead::Absent) {
        return SideVerdict::Unknown {
            reason: UnknownReason::CommitEvidenceUnreadable,
        };
    }
    if scan.oversized {
        return SideVerdict::Deferred {
            pre_bytes: pre,
            reason: DeferralReason::ScanTooLarge,
        };
    }
    let evidence = scan.commit_evidence();
    // A foreign attribution is only safe when the bytes are attributable. A
    // one-byte flip in the 16-byte database id of this store's own WAL trips
    // `verifyDatabaseID` too, and quarantining that would discard this store's
    // data with a "belongs to another database" message. Unattributable bytes
    // are refused as `Unknown` instead, with the preserved copy named.
    if foreign && !matches!(evidence, CommitEvidence::Unknown) {
        return SideVerdict::ForeignWal { pre_bytes: pre };
    }
    let checkpoint = if scan.ended_in_checkpoint() {
        Some(CheckpointEvidence::Observed)
    } else {
        None
    };
    // A side the engine removed is a replay only on **positive evidence**
    // (`#228`).
    //
    // The old rule trusted the *successful open*: a frozen WAL the engine
    // removed was reported as "consumed by a successful replay". That is
    // wrong, because the engine removes a frozen WAL whose replay stopped
    // before its first record — the semantic early failure of an unknown
    // table (`wal_replayer.cpp:674-679`: "Nothing was committed, so the
    // frozen WAL holds nothing to keep"). The open succeeds, the committed
    // records are gone, and nothing was applied.
    //
    // Positive evidence is either an observed `CHECKPOINT` record (the engine
    // applies that checkpoint and only then removes the file) or an
    // engine-confirmed applied-record count. With neither, the file is gone
    // and the open's success proves nothing: committed records the pre-delete
    // scan proved are **lost**, and bytes that cannot be attributed are
    // **unknown**.
    if consumed_by_engine && post == 0 {
        // `#228`: the removed-WAL decision lives in the formal kernel, so the
        // recovery funnel and the Lean parity rows share one truth table
        // instead of two that can drift apart.
        let decision = crate::formal_kernel::evaluate_removed_wal_verdict(
            kernel_commit_evidence(evidence),
            scan.proved_commit(),
            checkpoint.is_some(),
            matches!(applied, AppliedRecords::AtLeastOne),
        );
        return match decision {
            crate::formal_kernel::KernelWalVerdict::ReplayedObserved => SideVerdict::Replayed {
                pre_bytes: pre,
                residual_bytes: 0,
                truncated_bytes: pre,
                checkpoint: Some(CheckpointEvidence::Observed),
            },
            crate::formal_kernel::KernelWalVerdict::ReplayedInferred => SideVerdict::Replayed {
                pre_bytes: pre,
                residual_bytes: 0,
                truncated_bytes: pre,
                checkpoint: Some(CheckpointEvidence::InferredByDeletion),
            },
            crate::formal_kernel::KernelWalVerdict::CommittedLost => {
                SideVerdict::CommittedLost { pre_bytes: pre }
            }
            crate::formal_kernel::KernelWalVerdict::UnknownUnverifiable => SideVerdict::Unknown {
                reason: UnknownReason::UnverifiableWal,
            },
            crate::formal_kernel::KernelWalVerdict::UnknownUnreadable => SideVerdict::Unknown {
                reason: UnknownReason::CommitEvidenceUnreadable,
            },
            crate::formal_kernel::KernelWalVerdict::NothingCommitted => {
                SideVerdict::NothingCommitted {
                    uncommitted_bytes: pre,
                }
            }
        };
    }
    // A lenient replay that *failed* applied nothing the accounting may
    // claim as a replay (`#1030`): a side that kept its bytes and whose own
    // scan proves a commit is a committed loss. Survival of the bytes after
    // a failed replay is not evidence of a replay. The `post > 0` guard keeps
    // every removed side on exactly the path it takes today, and
    // `proved_commit()` cannot hold for an unattributable or checksums-off
    // scan, so those cases fall through unchanged.
    if failed_lenient_replay && post > 0 {
        if scan.proved_commit() {
            return SideVerdict::CommittedLost { pre_bytes: pre };
        }
        // `#1030` F3: a walk that saw a commit frame but cannot prove it — a
        // corrupt tail, or a checksums-on scan whose frames did not all
        // verify — must refuse rather than fall through to `Replayed`. A
        // sound checksums-off walk stays on the replay path below: a
        // checksums-off WAL never proves a commit.
        if matches!(evidence, CommitEvidence::Some)
            && (matches!(scan.tail, WalTail::Corrupt)
                || matches!(
                    scan.header,
                    HeaderRead::Readable {
                        checksums: true,
                        ..
                    }
                ))
        {
            return SideVerdict::Unknown {
                reason: UnknownReason::UnverifiableWal,
            };
        }
    }
    match (evidence, post) {
        (CommitEvidence::Unknown, _) => SideVerdict::Unknown {
            reason: UnknownReason::CommitEvidenceUnreadable,
        },
        // A checksums-off WAL cannot prove "nothing committed" once its bytes
        // are gone: refuse and preserve.
        (CommitEvidence::Unverifiable, 0) => SideVerdict::Unknown {
            reason: UnknownReason::UnverifiableWal,
        },
        (CommitEvidence::None, 0) => SideVerdict::NothingCommitted {
            uncommitted_bytes: pre,
        },
        // `Some` with no observed checkpoint is a loss, never a replay.
        (CommitEvidence::Some, 0) if checkpoint.is_none() => {
            SideVerdict::CommittedLost { pre_bytes: pre }
        }
        _ => SideVerdict::Replayed {
            pre_bytes: pre,
            residual_bytes: post,
            truncated_bytes: pre.saturating_sub(post),
            checkpoint,
        },
    }
}

/// The accounting verdict for the pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalAccounting {
    /// No WAL on either side before or after.
    NoWal,
    /// Nothing had committed and nothing survived. Lossless; open normally.
    NothingCommitted {
        uncommitted_bytes: u64,
        sides: SideSet,
    },
    /// A committed record existed on at least one side and no bytes survive
    /// there. Refuse and keep both WALs.
    CommittedLost { pre_bytes: u64, sides: SideSet },
    /// A side belongs to another database. Arm D's contract: quarantine it and
    /// reopen as `DiscardedUnreadableWal`.
    ForeignWal { pre_bytes: u64, sides: SideSet },
    /// At least one side is too large to classify. Run the verified open; do not
    /// checkpoint on the strength of this verdict.
    Deferred { pre_bytes: u64, sides: SideSet },
    /// Bytes survived, or the engine consumed a completed checkpoint. Proceed;
    /// report what changed. `pre_bytes == 0` with `residual_bytes > 0` is a fresh
    /// WAL header created by the open.
    Replayed {
        pre_bytes: u64,
        residual_bytes: u64,
        truncated_bytes: u64,
        checkpoint: Option<CheckpointEvidence>,
    },
    /// Refuse or report; never silently accept.
    Unknown {
        reason: UnknownReason,
        sides: SideSet,
    },
}

/// The stronger of two checkpoint claims: an observed record beats a deletion
/// inference, which beats nothing.
const fn strongest_checkpoint(
    a: Option<CheckpointEvidence>,
    b: Option<CheckpointEvidence>,
) -> Option<CheckpointEvidence> {
    match (a, b) {
        (Some(CheckpointEvidence::Observed), _) | (_, Some(CheckpointEvidence::Observed)) => {
            Some(CheckpointEvidence::Observed)
        }
        (Some(CheckpointEvidence::InferredByDeletion), _)
        | (_, Some(CheckpointEvidence::InferredByDeletion)) => {
            Some(CheckpointEvidence::InferredByDeletion)
        }
        (None, None) => None,
    }
}

/// Folds the two side verdicts into one accounting verdict.
///
/// A commutative join: `CommittedLost > Unknown > ForeignWal > Deferred >
/// Replayed > NothingCommitted > NoWal`. `NoWal` is the identity.
pub fn fold_side_verdicts(active: SideVerdict, frozen: SideVerdict) -> WalAccounting {
    let sides = [(SideSet::ACTIVE, active), (SideSet::FROZEN, frozen)];

    let mut lost_sides = SideSet::EMPTY;
    let mut lost_bytes = 0u64;
    for (side, verdict) in sides {
        if let SideVerdict::CommittedLost { pre_bytes } = verdict {
            lost_sides = lost_sides.union(side);
            lost_bytes = lost_bytes.saturating_add(pre_bytes);
        }
    }
    if !lost_sides.is_empty() {
        return WalAccounting::CommittedLost {
            pre_bytes: lost_bytes,
            sides: lost_sides,
        };
    }

    let mut unknown_sides = SideSet::EMPTY;
    let mut unknown_reason: Option<UnknownReason> = None;
    for (side, verdict) in sides {
        if let SideVerdict::Unknown { reason } = verdict {
            unknown_sides = unknown_sides.union(side);
            // Keep the most severe reason; the comparison is order-independent
            // so swapping the sides cannot change the verdict.
            unknown_reason = Some(match unknown_reason {
                Some(current) if current.severity() >= reason.severity() => current,
                _ => reason,
            });
        }
    }
    if let Some(reason) = unknown_reason {
        return WalAccounting::Unknown {
            reason,
            sides: unknown_sides,
        };
    }

    let mut foreign_sides = SideSet::EMPTY;
    let mut foreign_bytes = 0u64;
    for (side, verdict) in sides {
        if let SideVerdict::ForeignWal { pre_bytes } = verdict {
            foreign_sides = foreign_sides.union(side);
            foreign_bytes = foreign_bytes.saturating_add(pre_bytes);
        }
    }
    if !foreign_sides.is_empty() {
        return WalAccounting::ForeignWal {
            pre_bytes: foreign_bytes,
            sides: foreign_sides,
        };
    }

    let mut deferred_sides = SideSet::EMPTY;
    let mut deferred_bytes = 0u64;
    for (side, verdict) in sides {
        if let SideVerdict::Deferred { pre_bytes, .. } = verdict {
            deferred_sides = deferred_sides.union(side);
            deferred_bytes = deferred_bytes.saturating_add(pre_bytes);
        }
    }
    if !deferred_sides.is_empty() {
        return WalAccounting::Deferred {
            pre_bytes: deferred_bytes,
            sides: deferred_sides,
        };
    }

    let mut pre_bytes = 0u64;
    let mut residual_bytes = 0u64;
    let mut truncated_bytes = 0u64;
    let mut checkpoint: Option<CheckpointEvidence> = None;
    let mut moved = false;
    for (_, verdict) in sides {
        match verdict {
            SideVerdict::Replayed {
                pre_bytes: pre,
                residual_bytes: residual,
                truncated_bytes: truncated,
                checkpoint: side_checkpoint,
            } => {
                moved = true;
                pre_bytes = pre_bytes.saturating_add(pre);
                residual_bytes = residual_bytes.saturating_add(residual);
                truncated_bytes = truncated_bytes.saturating_add(truncated);
                // An observed record outranks the deletion inference.
                checkpoint = strongest_checkpoint(checkpoint, side_checkpoint);
            }
            SideVerdict::FreshWal { bytes } => {
                moved = true;
                residual_bytes = residual_bytes.saturating_add(bytes);
            }
            _ => {}
        }
    }
    if moved {
        return WalAccounting::Replayed {
            pre_bytes,
            residual_bytes,
            truncated_bytes,
            checkpoint,
        };
    }

    let mut uncommitted_bytes = 0u64;
    let mut nothing_sides = SideSet::EMPTY;
    for (side, verdict) in sides {
        if let SideVerdict::NothingCommitted {
            uncommitted_bytes: bytes,
        } = verdict
        {
            nothing_sides = nothing_sides.union(side);
            uncommitted_bytes = uncommitted_bytes.saturating_add(bytes);
        }
    }
    if !nothing_sides.is_empty() {
        return WalAccounting::NothingCommitted {
            uncommitted_bytes,
            sides: nothing_sides,
        };
    }
    WalAccounting::NoWal
}

/// Measures both sides and folds them, applying the pair's consumption fact.
///
/// The applied-record signal defaults to [`AppliedRecords::Unavailable`], so a
/// removed WAL is a replay only on an observed `CHECKPOINT` record. The
/// recovery funnel passes the emulated count from [`emulate_applied_records`]
/// instead (`#228`).
pub fn classify_pair(pair: WalPairObservation) -> WalAccounting {
    classify_pair_with_applied(pair, AppliedRecords::Unavailable)
}

/// Measures both sides and folds them with the engine's replay result.
pub fn classify_pair_with_applied(
    pair: WalPairObservation,
    applied: AppliedRecords,
) -> WalAccounting {
    fold_side_verdicts(
        classify_side_with(
            pair.active,
            pair.consumed.covers(WalSide::Active),
            applied,
            false,
        ),
        classify_side_with(
            pair.frozen,
            pair.consumed.covers(WalSide::Frozen),
            applied,
            false,
        ),
    )
}

/// Measures both sides **after a failed open** (`#228`).
///
/// A side that lost every byte is a WAL the engine removed while the open was
/// failing, so its verdict comes from the removed-WAL truth table in the
/// formal kernel ([`crate::formal_kernel::evaluate_removed_wal_verdict`]) —
/// the same table the Lean parity rows enumerate. A side that kept its bytes
/// cannot be a loss: the failed open left them on disk.
///
/// `applied` is the applied-record signal. A failed open reports none, so the
/// caller passes [`AppliedRecords::Unavailable`]: the absence of a signal must
/// never be read as a replay.
pub fn classify_pair_after_failed_open(
    pair: WalPairObservation,
    applied: AppliedRecords,
) -> WalAccounting {
    let active_removed = pair.active.pre > 0 && pair.active.post == 0;
    let frozen_removed = pair.frozen.pre > 0 && pair.frozen.post == 0;
    fold_side_verdicts(
        classify_side_with(pair.active, active_removed, applied, false),
        classify_side_with(pair.frozen, frozen_removed, applied, false),
    )
}

/// Measures both sides **after a failed lenient replay** (`#1030`).
///
/// A lenient replay that *failed* applied nothing the accounting may claim
/// as a replay, so this entry point always classifies with
/// [`AppliedRecords::None`]. A side that kept its bytes and whose own scan
/// **proves** a commit is a committed loss: the engine's refusal to replay
/// (lbug 0.24, LadybugDB #1719/#1790) keeps the WAL, and survival of the
/// bytes after a *failed* replay is not evidence of a replay.
///
/// Each side contributes its own pre-replay scan evidence; there is no
/// pair-level applied signal, so a proven commit on one side can never turn
/// the other side's loss into a replay. A checksums-off WAL never proves a
/// commit, so it is never converted by this entry point. A side that lost
/// every byte is classified exactly as in [`classify_pair_with_applied`] with
/// [`AppliedRecords::None`]: the removed-WAL kernel table is reached on the
/// same terms there.
pub fn classify_pair_after_failed_lenient_replay(pair: WalPairObservation) -> WalAccounting {
    fold_side_verdicts(
        classify_side_with(
            pair.active,
            pair.consumed.covers(WalSide::Active),
            AppliedRecords::None,
            true,
        ),
        classify_side_with(
            pair.frozen,
            pair.consumed.covers(WalSide::Frozen),
            AppliedRecords::None,
            true,
        ),
    )
}

/// What a refusing or quarantining arm must do with the files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// The recovery may `CHECKPOINT`/reopen.
    Proceed,
    /// Arm D: rename the named sides aside to `.corrupted.<ts>` and reopen with
    /// `OpenProvenance::DiscardedUnreadableWal`. No `CHECKPOINT`.
    Quarantine { sides: SideSet },
    /// Too large to classify before the open: run the verified open as today.
    /// Accounting is only needed if that open fails, and a failed open may not
    /// `CHECKPOINT` on an unaccounted WAL.
    DeferToVerifiedOpen { sides: SideSet },
    /// Refuse before any `CHECKPOINT`, and keep both WALs. `restore` names the
    /// sides that lost **all** of their bytes and may therefore be restored from
    /// the preserved copy; a side with residual bytes must not be restored over
    /// the engine's truncation.
    Refuse { restore: SideSet },
}

/// Maps a verdict plus the observations to what the arm may do.
pub fn disposition(verdict: WalAccounting, pair: WalPairObservation) -> Disposition {
    match verdict {
        WalAccounting::ForeignWal { sides, .. } => Disposition::Quarantine { sides },
        WalAccounting::Deferred { sides, .. } => Disposition::DeferToVerifiedOpen { sides },
        WalAccounting::CommittedLost { .. } | WalAccounting::Unknown { .. } => {
            let mut restore = SideSet::EMPTY;
            if pair.active.pre > 0 && pair.active.post == 0 {
                restore = restore.union(SideSet::ACTIVE);
            }
            if pair.frozen.pre > 0 && pair.frozen.post == 0 {
                restore = restore.union(SideSet::FROZEN);
            }
            Disposition::Refuse { restore }
        }
        WalAccounting::NoWal
        | WalAccounting::NothingCommitted { .. }
        | WalAccounting::Replayed { .. } => Disposition::Proceed,
    }
}

impl WalAccounting {
    /// A stable machine-readable slug for logs and recovery telemetry.
    pub const fn slug(self) -> &'static str {
        match self {
            WalAccounting::NoWal => "no_wal",
            WalAccounting::NothingCommitted { .. } => "nothing_committed",
            WalAccounting::CommittedLost { .. } => "committed_lost",
            WalAccounting::ForeignWal { .. } => "foreign_wal",
            WalAccounting::Deferred { .. } => "deferred",
            WalAccounting::Replayed { .. } => "replayed",
            WalAccounting::Unknown { .. } => "unknown",
        }
    }

    /// Operator text for how the checkpoint claim is supported. `None` when the
    /// verdict carries no checkpoint claim at all.
    pub const fn checkpoint_label(self) -> Option<&'static str> {
        match self {
            WalAccounting::Replayed {
                checkpoint: Some(CheckpointEvidence::Observed),
                ..
            } => Some("a completed CHECKPOINT record was observed"),
            WalAccounting::Replayed {
                checkpoint: Some(CheckpointEvidence::InferredByDeletion),
                ..
            } => Some(
                "the engine applied at least one record of the frozen WAL and then removed the file \
                 (the applied-record count is emulated from the recovery facts: the engine does \
                 not report it)",
            ),
            WalAccounting::Replayed {
                pre_bytes,
                checkpoint: None,
                ..
            } if pre_bytes > 0 => {
                Some("the write-ahead log was replayed and its surviving bytes are still on disk")
            }
            _ => None,
        }
    }

    /// Whether the arm may continue to its reopen. `ForeignWal` proceeds through
    /// arm D's quarantine rather than a plain `CHECKPOINT`; callers must use
    /// [`disposition`] to choose.
    ///
    /// The funnel switches on [`Disposition`], which also separates `ForeignWal`
    /// (quarantine) and `Deferred` (no checkpoint); this stays as the predicate
    /// the table tests and future arms assert against.
    #[allow(dead_code)]
    pub const fn may_proceed(self) -> bool {
        matches!(
            self,
            WalAccounting::NoWal
                | WalAccounting::NothingCommitted { .. }
                | WalAccounting::ForeignWal { .. }
                | WalAccounting::Replayed { .. }
        )
    }

    /// Which sides the verdict is about.
    pub const fn sides(self) -> SideSet {
        match self {
            WalAccounting::CommittedLost { sides, .. }
            | WalAccounting::ForeignWal { sides, .. }
            | WalAccounting::Deferred { sides, .. }
            | WalAccounting::Unknown { sides, .. }
            | WalAccounting::NothingCommitted { sides, .. } => sides,
            WalAccounting::NoWal | WalAccounting::Replayed { .. } => SideSet::BOTH,
        }
    }
}

#[cfg(test)]
mod tests;
