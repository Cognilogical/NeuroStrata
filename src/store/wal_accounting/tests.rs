use super::*;

// ---- fixtures ----------------------------------------------------------

/// A WAL header as `WAL::writeHeader` lays it out, checksum included.
fn header(checksums: bool) -> Vec<u8> {
    let mut out = vec![0x2au8; 16]; // 16-byte database id
    out.push(u8::from(checksums));
    if checksums {
        let crc = wal_checksum(&out);
        out.extend_from_slice(&crc.to_ne_bytes());
    }
    out
}

/// One `serializeWithLength` frame with a real checksum trailer, matching
/// `WAL::addNewWALRecordNoLock`.
fn record(record_type: u8, owner: &str, checksums: bool) -> Vec<u8> {
    let fixed = fixed_prefix_len(record_type).unwrap_or(MIN_RECORD_LEN);
    let mut payload = vec![record_type];
    payload.extend(std::iter::repeat_n(0u8, (fixed - MIN_RECORD_LEN) as usize));
    payload.extend_from_slice(&(owner.len() as u64).to_ne_bytes());
    payload.extend_from_slice(owner.as_bytes());
    let mut out = (payload.len() as u64).to_ne_bytes().to_vec();
    out.extend_from_slice(&payload);
    if checksums {
        let crc = wal_checksum(&out);
        out.extend_from_slice(&crc.to_ne_bytes());
    }
    out
}

fn wal(checksums: bool, types: &[u8]) -> Vec<u8> {
    let mut out = header(checksums);
    for t in types {
        out.extend_from_slice(&record(*t, "", checksums));
    }
    out
}

fn truncate(bytes: &[u8], cut: usize) -> Vec<u8> {
    bytes[..bytes.len() - cut].to_vec()
}

/// `(length offset, type offset)` for every frame of a well-formed fixture.
fn frame_offsets(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut cursor = match read_header(bytes) {
        HeaderRead::Readable { header_bytes, .. } => header_bytes as usize,
        _ => return out,
    };
    while cursor + 8 <= bytes.len() {
        let record_length = read_u64(bytes, cursor) as usize;
        if cursor + 8 + record_length > bytes.len() {
            break;
        }
        out.push((cursor, cursor + 8));
        let trailer = if matches!(
            read_header(bytes),
            HeaderRead::Readable {
                checksums: true,
                ..
            }
        ) {
            8
        } else {
            0
        };
        cursor += 8 + record_length + trailer;
    }
    out
}

fn scan_no_commit() -> WalScan {
    scan_wal(&wal(true, &[1]))
}

fn scan_with_commit() -> WalScan {
    scan_wal(&wal(true, &[1, 2]))
}

fn scan_with_checkpoint() -> WalScan {
    scan_wal(&wal(true, &[1, 2, CHECKPOINT_RECORD_TYPE]))
}

fn scan_torn_no_commit() -> WalScan {
    scan_wal(&truncate(&wal(true, &[1, 30, 2]), 2))
}

fn scan_torn_unvalidated() -> WalScan {
    let mut bytes = wal(true, &[1]);
    bytes.extend_from_slice(&record(30, &"x".repeat(40), true));
    scan_wal(&truncate(&bytes, 5))
}

fn scan_unattributable() -> WalScan {
    let mut bytes = header(true);
    bytes.extend(std::iter::repeat_n(0xFFu8, 512));
    scan_wal(&bytes)
}

fn scan_oversized() -> WalScan {
    scan_wal_with_cap(&wal(true, &[1, 2]), 8)
}

fn scan_checksums_off_no_commit() -> WalScan {
    scan_wal(&wal(false, &[1]))
}

fn scan_checksums_off_commit() -> WalScan {
    scan_wal(&wal(false, &[1, 2]))
}

fn side(pre: u64, post: u64, scan: Option<WalScan>) -> SideObservation {
    SideObservation {
        pre,
        bytes_scanned: pre.min(MAX_SCAN_BYTES + 1),
        post,
        scan,
        foreign: false,
    }
}

/// A foreign WAL the scan can still attribute (readable committed records).
fn foreign_side(pre: u64, post: u64) -> SideObservation {
    SideObservation {
        pre,
        bytes_scanned: pre.min(MAX_SCAN_BYTES + 1),
        post,
        scan: Some(scan_checksums_off_commit()),
        foreign: true,
    }
}

/// A foreign attribution whose bytes cannot be attributed: a flipped
/// database id on an otherwise unreadable WAL looks exactly like this.
fn unattributable_foreign_side(pre: u64, post: u64) -> SideObservation {
    SideObservation {
        pre,
        bytes_scanned: pre.min(MAX_SCAN_BYTES + 1),
        post,
        scan: Some(scan_unattributable()),
        foreign: true,
    }
}

/// The pair entry the wiring uses: a frozen side consumed by a successful
/// open, built through the sealed [`ConsumedSides`].
fn frozen_consumed_verdict(pre: u64, post: u64, scan: Option<WalScan>) -> WalAccounting {
    let pair = WalPairObservation::new(SideObservation::empty(), side(pre, post, scan)).consumed(
        consumed_sides(
            &WalPairBytes {
                active: 0,
                frozen: pre,
            },
            &WalPairBytes {
                active: 0,
                frozen: post,
            },
            true,
        ),
    );
    classify_pair(pair)
}

/// `#228` IMPORTANT 1: after a **failed** open, a side that lost every
/// byte is a WAL the engine removed, so its verdict comes from the
/// removed-WAL truth table; a side that kept its bytes cannot be a loss.
#[test]
fn a_failed_open_classifies_a_removed_side_as_a_loss_and_a_surviving_side_as_not() {
    // The frozen side lost every byte and its walk proves a commit.
    let removed = classify_pair_after_failed_open(
        WalPairObservation::new(
            SideObservation::empty(),
            side(942, 0, Some(scan_with_commit())),
        ),
        AppliedRecords::Unavailable,
    );
    assert_eq!(
        removed,
        WalAccounting::CommittedLost {
            pre_bytes: 942,
            sides: SideSet::FROZEN
        }
    );
    assert!(!removed.may_proceed(), "a lost commit must never proceed");

    // The same bytes, still on disk: the failed open left them, so no loss
    // is proven.
    let surviving = classify_pair_after_failed_open(
        WalPairObservation::new(
            SideObservation::empty(),
            side(942, 942, Some(scan_with_commit())),
        ),
        AppliedRecords::Unavailable,
    );
    assert!(
        !matches!(surviving, WalAccounting::CommittedLost { .. }),
        "a surviving side is never a loss: {surviving:?}"
    );

    // A removed side that committed nothing lost nothing.
    let no_commit = classify_pair_after_failed_open(
        WalPairObservation::new(
            SideObservation::empty(),
            side(942, 0, Some(scan_wal(&wal(true, &[1])))),
        ),
        AppliedRecords::Unavailable,
    );
    assert!(
        matches!(no_commit, WalAccounting::NothingCommitted { .. }),
        "a lone BEGIN frame commits nothing, so nothing is lost: {no_commit:?}"
    );
}

/// `#1030`: after a **failed lenient replay**, a side that kept its bytes
/// and whose scan proves a commit, with nothing applied, is a loss --
/// the engine refused the replay and kept the WAL, so byte survival is
/// not a replay.
#[test]
fn a_failed_lenient_replay_that_kept_a_proven_commit_is_a_loss() {
    let verdict = classify_pair_after_failed_lenient_replay(WalPairObservation::new(
        SideObservation::empty(),
        side(942, 942, Some(scan_with_commit())),
    ));
    assert_eq!(
        verdict,
        WalAccounting::CommittedLost {
            pre_bytes: 942,
            sides: SideSet::FROZEN
        }
    );
    assert!(!verdict.may_proceed(), "a lost commit must never proceed");
}

/// `#1030` F2: a kept **active** side whose walk proves a commit is a
/// committed loss too; the failed-lenient guard is not frozen-only.
#[test]
fn a_failed_lenient_replay_on_a_kept_active_side_is_a_loss() {
    let verdict = classify_pair_after_failed_lenient_replay(WalPairObservation::new(
        side(942, 942, Some(scan_with_commit())),
        SideObservation::empty(),
    ));
    assert_eq!(
        verdict,
        WalAccounting::CommittedLost {
            pre_bytes: 942,
            sides: SideSet::ACTIVE
        }
    );
    assert!(!verdict.may_proceed(), "a lost commit must never proceed");
}

/// `#1030` F2: a frozen side removed after an observed CHECKPOINT is a
/// replay, but a kept active side whose walk proves a commit still outranks
/// it as a committed loss.
#[test]
fn a_kept_active_commit_outranks_a_frozen_checkpoint_replay() {
    let verdict = classify_pair_after_failed_lenient_replay(WalPairObservation::new(
        side(942, 942, Some(scan_with_commit())),
        side(942, 0, Some(scan_with_checkpoint())),
    ));
    assert_eq!(
        verdict,
        WalAccounting::CommittedLost {
            pre_bytes: 942,
            sides: SideSet::ACTIVE
        }
    );
}

/// `#1030` F2: a mixed pair with a foreign side and a kept side whose walk
/// proves a commit is a committed loss, not a foreign-only quarantine.
#[test]
fn a_kept_commit_outranks_a_foreign_peer() {
    let mixed = classify_pair_after_failed_lenient_replay(WalPairObservation::new(
        foreign_side(942, 942),
        side(942, 942, Some(scan_with_commit())),
    ));
    assert_eq!(
        mixed,
        WalAccounting::CommittedLost {
            pre_bytes: 942,
            sides: SideSet::FROZEN
        }
    );
}

/// A lone foreign side with no kept proven commit stays a foreign WAL for
/// arm D's quarantine.
#[test]
fn a_solo_foreign_side_stays_a_foreign_wal() {
    let verdict = classify_pair_after_failed_lenient_replay(WalPairObservation::new(
        SideObservation::empty(),
        foreign_side(942, 942),
    ));
    assert_eq!(
        verdict,
        WalAccounting::ForeignWal {
            pre_bytes: 942,
            sides: SideSet::FROZEN
        }
    );
}

/// `#1030`: a kept side whose walk proves no commit lost nothing the
/// accounting may refuse over.
#[test]
fn a_failed_lenient_replay_that_kept_no_commit_is_still_a_replay() {
    let verdict = classify_pair_after_failed_lenient_replay(WalPairObservation::new(
        SideObservation::empty(),
        side(942, 942, Some(scan_no_commit())),
    ));
    assert!(
        matches!(verdict, WalAccounting::Replayed { .. }),
        "no proved commit, no loss: {verdict:?}"
    );
}

/// `#1030`: a checksums-off WAL never *proves* a commit, so the
/// failed-lenient entry point never converts it -- refusal requires a
/// proved commit, the same bar the removed-WAL table uses.
#[test]
fn a_failed_lenient_replay_cannot_prove_a_checksums_off_commit() {
    let verdict = classify_pair_after_failed_lenient_replay(WalPairObservation::new(
        SideObservation::empty(),
        side(942, 942, Some(scan_checksums_off_commit())),
    ));
    assert!(
        matches!(verdict, WalAccounting::Replayed { .. }),
        "a checksums-off commit is seen, never proved: {verdict:?}"
    );
}

/// `#1030` F3: a walk that saw a commit frame but cannot prove it -- a
/// corrupt tail, or a checksums-on walk whose frames did not all verify --
/// must refuse rather than fall through to `Replayed`. Monotonicity: adding
/// a commit or a corrupt tail can never turn a refusal into a proceed.
#[test]
fn a_failed_lenient_replay_is_monotone_over_checksums_tail_and_commit() {
    let rows: [(&str, bool, bool, bool, &str); 8] = [
        (
            "checksums-on clean no-commit",
            true,
            false,
            false,
            "replayed",
        ),
        (
            "checksums-on clean commit",
            true,
            false,
            true,
            "committed_lost",
        ),
        (
            "checksums-on corrupt no-commit",
            true,
            true,
            false,
            "unknown",
        ),
        ("checksums-on corrupt commit", true, true, true, "unknown"),
        (
            "checksums-off clean no-commit",
            false,
            false,
            false,
            "replayed",
        ),
        ("checksums-off clean commit", false, false, true, "replayed"),
        (
            "checksums-off corrupt no-commit",
            false,
            true,
            false,
            "unknown",
        ),
        ("checksums-off corrupt commit", false, true, true, "unknown"),
    ];
    let mut results = Vec::new();
    for (name, checksums, corrupt_tail, commit, expected) in rows {
        let mut types = vec![BEGIN_TRANSACTION_RECORD_TYPE];
        if commit {
            types.push(COMMIT_RECORD_TYPE);
        }
        if corrupt_tail {
            types.push(0xAA);
        }
        let scan = scan_wal(&wal(checksums, &types));
        let verdict = classify_pair_after_failed_lenient_replay(WalPairObservation::new(
            SideObservation::empty(),
            side(942, 942, Some(scan)),
        ));
        assert_eq!(verdict.slug(), expected, "{name}");
        results.push(verdict.slug());
    }
    let refuses = |slug: &str| !matches!(slug, "replayed" | "nothing_committed");
    for base in [0usize, 4] {
        for (no_commit, commit) in [(0, 1), (2, 3)] {
            if refuses(results[base + no_commit]) {
                assert!(
                    refuses(results[base + commit]),
                    "adding a commit turned a refusal into a proceed"
                );
            }
        }
        for (clean, corrupt) in [(0, 2), (1, 3)] {
            if refuses(results[base + clean]) {
                assert!(
                    refuses(results[base + corrupt]),
                    "adding a corrupt tail turned a refusal into a proceed"
                );
            }
        }
    }
}

/// `#1030`: on removed sides (`post == 0`) the failed-lenient table agrees
/// with the pair table (which receives [`AppliedRecords::None`]) -- the
/// new rule is guarded to kept sides only, so removed-WAL verdicts do
/// not drift.
#[test]
fn the_failed_lenient_table_agrees_with_the_pair_table_on_removed_sides() {
    let scans = [
        scan_with_commit(),
        scan_with_checkpoint(),
        scan_no_commit(),
        scan_checksums_off_commit(),
        scan_checksums_off_no_commit(),
        scan_unattributable(),
        scan_torn_no_commit(),
    ];
    for scan in scans {
        let make_pair =
            || WalPairObservation::new(SideObservation::empty(), side(942, 0, Some(scan)));
        assert_eq!(
            classify_pair_after_failed_lenient_replay(make_pair()),
            classify_pair_with_applied(make_pair(), AppliedRecords::None),
            "removed sides must not drift (scan {scan:?})"
        );
    }
}

// ---- checksum port -----------------------------------------------------

#[test]
fn checksum_of_an_empty_buffer_is_the_dbs_seed() {
    // `common/checksum.cpp:73-76`: `result = 5381`, no blocks, no remainder.
    assert_eq!(wal_checksum(&[]), 5381);
}

#[test]
fn checksum_mixes_blocks_and_the_trailing_bytes() {
    // Eight zero bytes hash to the finalizer of 0, which is 0.
    assert_eq!(wal_checksum(&[0u8; 8]), 5381);
    assert_eq!(wal_checksum(&[0u8; 16]), 5381);
    // One non-zero byte goes through the remainder path only.
    assert_ne!(wal_checksum(&[1u8]), wal_checksum(&[2u8]));
    assert_ne!(wal_checksum(&[0u8; 9]), wal_checksum(&[0u8; 8]));
}

#[test]
fn our_fixtures_are_checksum_valid_for_the_engine_framing() {
    // Guards the fixture builder: if it ever writes a trailer the scanner
    // cannot verify, every test below would silently pass through `Unknown`.
    let scan = scan_with_commit();
    assert!(scan.header_verified);
    assert_eq!(scan.frames_parsed, 2);
    assert_eq!(scan.verified_frames, 2);
    assert_eq!(scan.tail, WalTail::Clean);
}

// ---- scanner: framing, validation, checksums ---------------------------

#[test]
fn scan_reads_a_checksummed_wal_frame_by_frame() {
    let scan = scan_wal(&wal(true, &[1, 30, 2]));
    assert_eq!(
        scan.header,
        HeaderRead::Readable {
            checksums: true,
            header_bytes: 25
        }
    );
    assert_eq!(scan.frames_parsed, 3);
    assert_eq!(scan.verified_frames, 3);
    assert_eq!(scan.commits, 1);
    assert_eq!(scan.last_complete_type, Some(COMMIT_RECORD_TYPE));
    assert_eq!(scan.tail, WalTail::Clean);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Some);
}

#[test]
fn scan_reads_a_plain_wal_frame_by_frame() {
    let scan = scan_wal(&wal(false, &[1, 31, 2, 2]));
    assert_eq!(
        scan.header,
        HeaderRead::Readable {
            checksums: false,
            header_bytes: 17
        }
    );
    assert_eq!(scan.frames_parsed, 4);
    assert_eq!(scan.verified_frames, 0, "no trailer to verify");
    assert_eq!(scan.commits, 2);
    assert_eq!(scan.tail, WalTail::Clean);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Some);
}

#[test]
fn scan_accepts_a_seventeen_byte_checksums_off_wal() {
    let scan = scan_wal(&header(false));
    assert_eq!(
        scan.header,
        HeaderRead::Readable {
            checksums: false,
            header_bytes: 17
        }
    );
    assert_eq!(scan.frames_parsed, 0);
    assert_eq!(scan.tail, WalTail::Clean);
    // A checksums-off WAL cannot prove the absence of a commit.
    assert_eq!(scan.commit_evidence(), CommitEvidence::Unverifiable);
}

#[test]
fn scan_treats_an_empty_file_as_no_records() {
    assert_eq!(scan_wal(&[]), WalScan::EMPTY);
    assert_eq!(scan_wal(&[]).commit_evidence(), CommitEvidence::None);
}

#[test]
fn scan_refuses_a_truncated_header() {
    let scan = scan_wal(&header(true)[..24]);
    assert_eq!(scan.header, HeaderRead::TooShort { bytes: 24 });
    assert_eq!(scan.commit_evidence(), CommitEvidence::Unknown);
}

#[test]
fn scan_refuses_a_header_whose_checksum_does_not_match() {
    let mut bytes = header(true);
    bytes[3] ^= 0x01;
    let scan = scan_wal(&bytes);
    assert_eq!(scan.tail, WalTail::Corrupt);
    assert!(!scan.header_verified);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Unknown);
}

#[test]
fn scan_sees_a_torn_commit_as_no_commit_after_a_sound_prefix() {
    let scan = scan_wal(&truncate(&wal(true, &[1, 30, 2]), 9));
    assert_eq!(scan.frames_parsed, 2);
    assert_eq!(scan.commits, 0);
    assert_eq!(scan.tail, WalTail::TornTail);
    assert_eq!(scan.commit_evidence(), CommitEvidence::None);
}

#[test]
fn scan_sees_a_commit_with_only_its_checksum_torn() {
    let scan = scan_wal(&truncate(&wal(true, &[1, 30, 2]), 2));
    assert_eq!(scan.commits, 0);
    assert_eq!(scan.tail, WalTail::TornTail);
    assert_eq!(scan.commit_evidence(), CommitEvidence::None);
}

#[test]
fn scan_calls_a_torn_variable_frame_unknown() {
    let scan = scan_torn_unvalidated();
    assert_eq!(scan.tail, WalTail::TornTailUnvalidated);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Unknown);
}

#[test]
fn scan_calls_an_unattributable_first_frame_unknown() {
    let scan = scan_unattributable();
    assert_eq!(scan.frames_parsed, 0);
    assert_eq!(scan.tail, WalTail::Corrupt);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Unknown);
}

#[test]
fn scan_rejects_a_record_shorter_than_the_minimum() {
    let mut bytes = header(false);
    bytes.extend_from_slice(&8u64.to_ne_bytes());
    bytes.extend_from_slice(&[COMMIT_RECORD_TYPE; 8]);
    let scan = scan_wal(&bytes);
    assert_eq!(scan.tail, WalTail::Corrupt);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Unknown);
}

#[test]
fn scan_rejects_an_implausible_declared_length() {
    let mut bytes = header(false);
    bytes.extend_from_slice(&(MAX_PLAUSIBLE_RECORD_BYTES + 1).to_ne_bytes());
    bytes.extend_from_slice(&[COMMIT_RECORD_TYPE; 16]);
    let scan = scan_wal(&bytes);
    assert_eq!(scan.tail, WalTail::Corrupt);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Unknown);
}

#[test]
fn scan_rejects_a_frame_whose_checksum_does_not_match() {
    let mut bytes = wal(true, &[1, 2]);
    // Flip a bit in the BEGIN payload, inside the checksummed frame.
    let (_, type_offset) = frame_offsets(&bytes)[0];
    bytes[type_offset] ^= 0x10;
    let scan = scan_wal(&bytes);
    assert_eq!(scan.tail, WalTail::Corrupt);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Unknown);
}

#[test]
fn scan_rejects_a_commit_whose_owner_trailer_does_not_match() {
    // Length 17 with ownerNameLen 0: `ownerLen != len - 9`, checksums off so
    // the trailer check is the only guard.
    let mut bytes = header(false);
    bytes.extend_from_slice(&17u64.to_ne_bytes());
    bytes.push(COMMIT_RECORD_TYPE);
    bytes.extend_from_slice(&0u64.to_ne_bytes());
    bytes.extend_from_slice(&[0u8; 8]);
    let scan = scan_wal(&bytes);
    assert_eq!(scan.tail, WalTail::Corrupt);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Unknown);
}

#[test]
fn scan_rejects_a_checkpoint_whose_trailer_does_not_match() {
    let mut bytes = header(false);
    bytes.extend_from_slice(&9u64.to_ne_bytes());
    bytes.push(CHECKPOINT_RECORD_TYPE);
    bytes.extend_from_slice(&0u64.to_ne_bytes());
    let scan = scan_wal(&bytes);
    assert_eq!(scan.tail, WalTail::Corrupt);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Unknown);
}

#[test]
fn scan_calls_an_unknown_record_type_corrupt() {
    let scan = scan_wal(&wal(false, &[1, 0xAA]));
    assert_eq!(scan.frames_parsed, 1);
    assert_eq!(scan.tail, WalTail::Corrupt);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Unknown);
}

#[test]
fn scan_keeps_commit_evidence_but_not_proof_when_the_tail_is_corrupt() {
    let scan = scan_wal(&wal(true, &[1, 2, 0xAA]));
    assert_eq!(scan.commits, 1);
    assert_eq!(scan.tail, WalTail::Corrupt);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Some);
    assert_eq!(scan.frames_parsed, 2);
    assert_eq!(
        scan.verified_frames, 3,
        "the corrupt frame's trailer verified before its type was rejected"
    );
    assert!(
        !scan.proved_commit(),
        "a corrupt tail makes the commit evidence unprovable (#1030 F3)"
    );
}

#[test]
fn scan_recognises_a_trailing_checkpoint() {
    let scan = scan_with_checkpoint();
    assert!(scan.ended_in_checkpoint());
    assert_eq!(scan.commit_evidence(), CommitEvidence::Some);
}

#[test]
fn scan_of_a_torn_record_after_a_checkpoint_still_ends_in_checkpoint() {
    let mut bytes = wal(true, &[1, 2, CHECKPOINT_RECORD_TYPE]);
    bytes.extend_from_slice(&[0u8; 3]);
    let scan = scan_wal(&bytes);
    assert_eq!(scan.tail, WalTail::TornTailUnvalidated);
    assert!(scan.ended_in_checkpoint());
}

#[test]
fn scan_marks_a_wal_over_the_cap_as_oversized() {
    let bytes = wal(true, &[1, 2]);
    let scan = scan_wal_with_cap(&bytes, 32);
    assert!(scan.oversized);
    assert_eq!(scan.tail, WalTail::Corrupt);
    assert_eq!(scan.commit_evidence(), CommitEvidence::Unknown);
}

// Both bounds are compile-time constants; asserting them is the point.
#[allow(clippy::assertions_on_constants)]
#[test]
fn the_default_cap_has_headroom_over_the_engine_checkpoint_threshold() {
    // `include/main/database.h:81`: checkpointThreshold defaults to 16 MiB
    // with autoCheckpoint on, so a healthy crash routinely leaves a WAL at
    // or above 16 MiB. The cap must not sit below it.
    assert!(
        MAX_SCAN_BYTES >= 64 << 20,
        "cap {MAX_SCAN_BYTES} must leave headroom over the 16 MiB threshold"
    );
    assert!(MAX_SCAN_BYTES > 16 << 20);
}

#[test]
fn a_seventeen_megabyte_wal_is_within_the_default_cap() {
    // Just over the engine's auto-checkpoint threshold: the walk is allowed
    // (it is refused as `Corrupt` only because the bytes are zeros, which is
    // irrelevant here - the assertion is that the cap did not fire).
    let bytes = vec![0u8; (17 << 20) as usize];
    let scan = scan_wal(&bytes);
    assert!(!scan.oversized, "17 MiB must be classifiable");
}

#[test]
fn an_oversized_wal_defers_to_the_verified_open() {
    let scan = scan_oversized();
    assert!(scan.oversized);
    let pair = WalPairObservation::new(side(140, 140, Some(scan)), SideObservation::empty());
    let verdict = classify_pair(pair);
    assert_eq!(
        verdict,
        WalAccounting::Deferred {
            pre_bytes: 140,
            sides: SideSet::ACTIVE
        }
    );
    assert_eq!(
        disposition(verdict, pair),
        Disposition::DeferToVerifiedOpen {
            sides: SideSet::ACTIVE
        }
    );
    assert!(
        !verdict.may_proceed(),
        "a deferred WAL is not permission to CHECKPOINT"
    );
    assert_eq!(verdict.slug(), "deferred");
}

#[test]
fn a_proven_loss_still_outranks_a_deferred_peer() {
    let pair = WalPairObservation::new(
        side(140, 140, Some(scan_oversized())),
        side(3103, 0, Some(scan_with_commit())),
    );
    assert!(matches!(
        classify_pair(pair),
        WalAccounting::CommittedLost { .. }
    ));
}

#[test]
fn every_single_byte_mutation_of_a_length_or_type_byte_is_refused() {
    // B1: 255 masks over every length-prefix byte and every type byte of a
    // committed checksums-on fixture. A flip must never produce
    // `NothingCommitted` (the pre-checksum walk could be walked past the
    // real COMMIT; `0x73` on the first length byte was one such mask).
    let bytes = {
        let mut out = header(true);
        out.extend_from_slice(&record(BEGIN_TRANSACTION_RECORD_TYPE, "", true));
        out.extend_from_slice(&record(30, &"x".repeat(40), true));
        out.extend_from_slice(&record(COMMIT_RECORD_TYPE, "", true));
        out
    };
    assert_eq!(scan_wal(&bytes).commit_evidence(), CommitEvidence::Some);
    let offsets = frame_offsets(&bytes);
    assert_eq!(offsets.len(), 3);

    for (length_offset, type_offset) in offsets {
        for offset in (0..8).map(|i| length_offset + i).chain([type_offset]) {
            for mask in 1u8..=255 {
                let mut mutated = bytes.clone();
                mutated[offset] ^= mask;
                let scan = scan_wal(&mutated);
                assert_ne!(
                    scan.commit_evidence(),
                    CommitEvidence::None,
                    "mask 0x{mask:02x} at byte {offset} hid the commit: {:?}",
                    scan
                );
                assert_ne!(
                    scan.commit_evidence(),
                    CommitEvidence::Unverifiable,
                    "a checksums-on WAL must never become unverifiable"
                );
                let verdict = classify_side(side(140, 0, Some(scan)));
                assert!(
                    !verdict_may_proceed(verdict),
                    "mask 0x{mask:02x} at byte {offset} produced {verdict:?}"
                );
                assert_ne!(
                    verdict,
                    SideVerdict::NothingCommitted {
                        uncommitted_bytes: 140
                    }
                );
            }
        }
    }
}

#[test]
fn every_single_byte_mutation_of_a_checksums_off_wal_is_refused_or_kept_open() {
    // Without trailers the walk can be walked past a commit, so the model
    // must never *accept* on a checksums-off side with no surviving bytes:
    // the evidence is `Unverifiable`, never `None`.
    let bytes = {
        let mut out = header(false);
        out.extend_from_slice(&record(BEGIN_TRANSACTION_RECORD_TYPE, "", false));
        out.extend_from_slice(&record(30, &"x".repeat(40), false));
        out.extend_from_slice(&record(COMMIT_RECORD_TYPE, "", false));
        out
    };
    for (length_offset, type_offset) in frame_offsets(&bytes) {
        for offset in (0..8).map(|i| length_offset + i).chain([type_offset]) {
            for mask in 1u8..=255 {
                let mut mutated = bytes.clone();
                mutated[offset] ^= mask;
                let scan = scan_wal(&mutated);
                assert_ne!(
                    scan.commit_evidence(),
                    CommitEvidence::None,
                    "mask 0x{mask:02x} at byte {offset} claimed a verified empty \
                     checksums-off walk: {:?}",
                    scan
                );
            }
        }
    }
}

fn verdict_may_proceed(verdict: SideVerdict) -> bool {
    !matches!(
        verdict,
        SideVerdict::CommittedLost { .. }
            | SideVerdict::Unknown { .. }
            | SideVerdict::Deferred { .. }
    )
}

// ---- per-side classification ------------------------------------------

// ---- consumption (a successful open only ever consumes the frozen side)

#[test]
fn consumed_sides_marks_only_the_frozen_side() {
    let pre = WalPairBytes {
        active: 0,
        frozen: 942,
    };
    let post = WalPairBytes::ZERO;
    let consumed = consumed_sides(&pre, &post, true);
    assert!(consumed.covers(WalSide::Frozen));
    assert!(!consumed.covers(WalSide::Active));
    assert!(!consumed.is_empty());
}

#[test]
fn consumed_sides_never_marks_the_active_side() {
    // The dangerous mutation: treating an active WAL truncated to zero as a
    // consumed checkpoint would accept a lost commit as a replay.
    let pre = WalPairBytes {
        active: 530,
        frozen: 0,
    };
    let post = WalPairBytes::ZERO;
    assert!(
        consumed_sides(&pre, &post, true).is_empty(),
        "the active side is never consumed"
    );

    let pre = WalPairBytes {
        active: 530,
        frozen: 942,
    };
    let post = WalPairBytes::ZERO;
    let consumed = consumed_sides(&pre, &post, true);
    assert!(
        consumed.covers(WalSide::Frozen) && !consumed.covers(WalSide::Active),
        "only the frozen side is consumed when both emptied"
    );
}

#[test]
fn consumed_sides_requires_a_successful_open() {
    let pre = WalPairBytes {
        active: 0,
        frozen: 942,
    };
    let post = WalPairBytes::ZERO;
    assert!(consumed_sides(&pre, &post, false).is_empty());
}

#[test]
fn consumed_sides_is_empty_for_an_empty_pair_or_a_residual_frozen_side() {
    assert!(consumed_sides(&WalPairBytes::ZERO, &WalPairBytes::ZERO, true).is_empty());
    let pre = WalPairBytes {
        active: 0,
        frozen: 942,
    };
    let post = WalPairBytes {
        active: 0,
        frozen: 400,
    };
    assert!(consumed_sides(&pre, &post, true).is_empty());
}

#[test]
fn no_wal_when_nothing_existed_before_or_after() {
    let verdict = classify_pair(WalPairObservation::new(
        SideObservation::empty(),
        SideObservation::empty(),
    ));
    assert_eq!(verdict, WalAccounting::NoWal);
    assert!(verdict.may_proceed());
}

#[test]
fn nothing_committed_when_the_uncommitted_bytes_held_no_commit() {
    let verdict = classify_side(side(530, 0, Some(scan_no_commit())));
    assert_eq!(
        verdict,
        SideVerdict::NothingCommitted {
            uncommitted_bytes: 530
        }
    );
}

#[test]
fn committed_lost_when_a_commit_existed_and_no_bytes_survive() {
    let verdict = classify_side(side(3103, 0, Some(scan_with_commit())));
    assert_eq!(verdict, SideVerdict::CommittedLost { pre_bytes: 3103 });
}

/// `#228`: a successful open is **not** evidence that the engine applied
/// the frozen WAL. The engine removes a frozen WAL whose replay stopped
/// before its first record (`wal_replayer.cpp:674-679`: "Nothing was
/// committed, so the frozen WAL holds nothing to keep"), so a consumed
/// frozen WAL whose scan proves a commit is a **loss**, not a replay.
#[test]
fn a_frozen_side_consumed_by_a_successful_open_is_not_a_replay() {
    let verdict = frozen_consumed_verdict(942, 0, Some(scan_with_commit()));
    assert_eq!(
        verdict,
        WalAccounting::CommittedLost {
            pre_bytes: 942,
            sides: SideSet::FROZEN
        }
    );
    assert!(!verdict.may_proceed(), "a lost commit must never proceed");
    assert_eq!(
        verdict.checkpoint_label(),
        None,
        "a loss carries no checkpoint claim"
    );
}

/// `#228` §6.1 — the truth table over the four inputs of the rule:
/// `(consumed_by_engine, post_bytes, CommitEvidence, applied_records)`.
///
/// A `Replayed` verdict for a *removed* frozen WAL requires positive
/// evidence — an observed `CHECKPOINT` record or an engine-confirmed
/// applied-record count. Without it the verdict is `CommittedLost` (a
/// proven commit) or `Unknown` (bytes that cannot be attributed), never
/// `Replayed`.
#[test]
fn the_removed_frozen_wal_truth_table() {
    let rows: [(&str, u64, WalScan, AppliedRecords, &str); 7] = [
        (
            "a removed WAL with a proven commit and no engine signal",
            0,
            scan_with_commit(),
            AppliedRecords::Unavailable,
            "committed_lost",
        ),
        (
            "a removed WAL with a proven commit and an engine-confirmed empty replay",
            0,
            scan_with_commit(),
            AppliedRecords::None,
            "committed_lost",
        ),
        (
            "a removed WAL with a proven commit and an applied-record count",
            0,
            scan_with_commit(),
            AppliedRecords::AtLeastOne,
            "replayed",
        ),
        (
            "a removed WAL with an observed CHECKPOINT record",
            0,
            scan_with_checkpoint(),
            AppliedRecords::Unavailable,
            "replayed",
        ),
        (
            "a removed WAL whose commit cannot be verified",
            0,
            scan_checksums_off_commit(),
            AppliedRecords::Unavailable,
            "unknown",
        ),
        (
            "a removed WAL that provably held no commit",
            0,
            scan_no_commit(),
            AppliedRecords::Unavailable,
            "nothing_committed",
        ),
        (
            "a surviving WAL with a proven commit",
            530,
            scan_with_commit(),
            AppliedRecords::Unavailable,
            "replayed",
        ),
    ];
    for (name, post, scan, applied, expected) in rows {
        let pair = WalPairObservation::new(SideObservation::empty(), side(942, post, Some(scan)))
            .consumed(consumed_sides(
                &WalPairBytes {
                    active: 0,
                    frozen: 942,
                },
                &WalPairBytes {
                    active: 0,
                    frozen: post,
                },
                true,
            ));
        let verdict = classify_pair_with_applied(pair, applied);
        assert_eq!(verdict.slug(), expected, "{name}");
    }
}

/// `#228`: the lone-`BEGIN` truth row.
///
/// A WAL whose only frame is a `BEGIN` commits nothing. The engine applies
/// nothing and retires the file, so the removed WAL is *not* a replay: the
/// truth row is `nothing_committed`, and the applied-record signal the
/// funnel emulates for it is `None`.
#[test]
fn a_lone_begin_wal_is_never_a_replay() {
    let scan = scan_no_commit();
    let applied = emulated_applied_records(false, Some(scan));
    assert_eq!(
        applied,
        AppliedRecords::None,
        "a lone BEGIN frame emulates no applied record"
    );
    let pair = WalPairObservation::new(SideObservation::empty(), side(942, 0, Some(scan)))
        .consumed(consumed_sides(
            &WalPairBytes {
                active: 0,
                frozen: 942,
            },
            &WalPairBytes {
                active: 0,
                frozen: 0,
            },
            true,
        ));
    let verdict = classify_pair_with_applied(pair, applied);
    assert_eq!(
        verdict.slug(),
        "nothing_committed",
        "a lone BEGIN frame loses nothing and replays nothing"
    );
}

/// `#228`: the emulated applied-record count is what keeps a
/// checksum-config mismatch from reading as a loss, and it must never read
/// a record-level failure as a replay.
#[test]
fn the_emulated_applied_record_count_never_reads_a_record_failure_as_a_replay() {
    assert_eq!(
        emulate_applied_records(true, AppliedEvidence::CommittedWork),
        AppliedRecords::None,
        "a record-level failure replays nothing: the lenient replay stops at the same record"
    );
    assert_eq!(
        emulate_applied_records(false, AppliedEvidence::CommittedWork),
        AppliedRecords::AtLeastOne,
        "a header-level failure or a torn tail leaves the records intact"
    );
    assert_eq!(
        emulate_applied_records(false, AppliedEvidence::NoCommittedWork),
        AppliedRecords::None,
        "a WAL with no committed work applies nothing, whatever the failure was"
    );
    assert_eq!(
        emulate_applied_records(true, AppliedEvidence::NoCommittedWork),
        AppliedRecords::None,
        "a broken record never raises the replay claim"
    );
}

/// `#228`: the emulation is built on **committed work**, never on "the WAL
/// held some frames".
///
/// A lone `BEGIN` frame commits nothing, so the engine applies nothing and
/// retires the file with `offsetDeserialized == 0`
/// (`wal_replayer.cpp:604-700`). A frame walk that cannot be trusted
/// proves nothing either.
#[test]
fn the_applied_record_emulation_needs_committed_work() {
    // The lone-BEGIN WAL: one `BEGIN` frame, no commit.
    let lone_begin = scan_no_commit();
    assert_eq!(
        lone_begin.frames_parsed, 1,
        "the fixture is a single BEGIN frame"
    );
    assert_eq!(
        lone_begin.commit_evidence(),
        CommitEvidence::None,
        "a lone BEGIN frame commits nothing"
    );
    assert_eq!(
        lone_begin.committed_work_evidence(),
        AppliedEvidence::NoCommittedWork,
        "a lone BEGIN frame is no evidence of committed work"
    );
    assert_eq!(
        emulated_applied_records(false, Some(lone_begin)),
        AppliedRecords::None,
        "a lone BEGIN frame must never emulate an applied record"
    );
    assert_eq!(
        emulated_applied_records(true, Some(lone_begin)),
        AppliedRecords::None,
        "a lone BEGIN frame applies nothing on a record failure either"
    );

    // A proven commit is committed work.
    assert_eq!(
        scan_with_commit().committed_work_evidence(),
        AppliedEvidence::CommittedWork,
        "a proven commit is committed work"
    );
    assert_eq!(
        emulated_applied_records(false, Some(scan_with_commit())),
        AppliedRecords::AtLeastOne,
        "a proven commit emulates an applied record"
    );

    // An observed CHECKPOINT record is committed work too: the engine
    // applies that checkpoint and only then retires the file.
    assert_eq!(
        scan_with_checkpoint().committed_work_evidence(),
        AppliedEvidence::CommittedWork,
        "an observed CHECKPOINT record is committed work"
    );

    // Bytes that could not be attributed prove nothing.
    assert_eq!(
        emulated_applied_records(false, Some(scan_unattributable())),
        AppliedRecords::None,
        "unattributable bytes are no evidence of committed work"
    );
    assert_eq!(
        emulated_applied_records(false, None),
        AppliedRecords::None,
        "a side that was never scanned is no evidence of committed work"
    );
}

/// `#228` IMPORTANT 2 with `#191`: a commit frame a sound walk **saw** but
/// could not authenticate is committed work.
///
/// A checksums-off WAL carries no trailer to verify, so its commit frame
/// can never be *proved* — but the engine's replay reads such a WAL under
/// the WAL header's own setting and applies the commit it finds. The
/// checksum-config mismatch therefore drains the WAL and reopens the
/// store (`#191`), and the emulation must say so.
///
/// It is still committed evidence, not "the WAL held some frames": a lone
/// `BEGIN` and a walk that found a corrupt frame both emulate nothing.
#[test]
fn an_unauthenticated_commit_frame_is_committed_work_for_the_emulation() {
    let scan = scan_checksums_off_commit();
    assert!(
        !scan.proved_commit(),
        "a checksums-off WAL proves nothing: it carries no trailer to verify"
    );
    assert_eq!(
        scan.committed_work_evidence(),
        AppliedEvidence::UnverifiedCommittedWork
    );
    assert_eq!(
        emulated_applied_records(false, Some(scan)),
        AppliedRecords::AtLeastOne,
        "the checksum-config mismatch drains the WAL and reopens the store (#191)"
    );
    assert_eq!(
        emulated_applied_records(true, Some(scan)),
        AppliedRecords::None,
        "a record-level failure still applies nothing"
    );

    // A checksums-off WAL with no commit applies nothing.
    assert_eq!(
        scan_checksums_off_no_commit().committed_work_evidence(),
        AppliedEvidence::NoCommittedWork
    );

    // A walk that found a corrupt frame proves nothing, whatever frames it
    // walked: the commit it saw cannot be trusted.
    let corrupt_tail = scan_wal(&wal(true, &[1, 2, 0xAA]));
    assert_eq!(corrupt_tail.commits, 1);
    assert_eq!(
        corrupt_tail.committed_work_evidence(),
        AppliedEvidence::NoCommittedWork
    );
}

/// `#228`: the operator text must never claim that a successful replay
/// consumed the WAL. The only claim left for a removed WAL is the
/// engine's own confirmation that it applied records.
#[test]
fn the_operator_text_never_claims_a_successful_replay() {
    let inferred = WalAccounting::Replayed {
        pre_bytes: 942,
        residual_bytes: 0,
        truncated_bytes: 942,
        checkpoint: Some(CheckpointEvidence::InferredByDeletion),
    };
    let label = inferred
        .checkpoint_label()
        .expect("an inferred deletion still carries a label");
    assert!(
        !label.contains("successful replay"),
        "the label must not claim a replay: {label}"
    );
    assert!(
        !label.contains("consumed by"),
        "the label must not claim the WAL was consumed by a replay: {label}"
    );

    let lost = WalAccounting::CommittedLost {
        pre_bytes: 942,
        sides: SideSet::FROZEN,
    };
    assert_eq!(lost.checkpoint_label(), None);
}

#[test]
fn consumption_never_rescues_an_unattributable_scan() {
    // The `#207` probe: the engine read nothing and deleted the frozen WAL.
    // Consumption must not launder that into a replay.
    let verdict = frozen_consumed_verdict(3103, 0, Some(scan_unattributable()));
    assert!(matches!(verdict, WalAccounting::Unknown { .. }));
    // Nor a checksums-off WAL with no commit found: that is `Unverifiable`.
    let verdict = frozen_consumed_verdict(530, 0, Some(scan_checksums_off_no_commit()));
    assert_eq!(
        verdict,
        WalAccounting::Unknown {
            reason: UnknownReason::UnverifiableWal,
            sides: SideSet::FROZEN
        }
    );
}

#[test]
fn consumption_does_not_apply_to_the_active_side() {
    // For the active WAL, `post == 0` means the engine truncated to zero
    // without replaying. `consumed_sides` is asked with an active-only
    // change and answers "nothing consumed", so the proven commit is a loss.
    let verdict = classify_pair(
        WalPairObservation::new(
            side(530, 0, Some(scan_with_commit())),
            SideObservation::empty(),
        )
        .consumed(consumed_sides(
            &WalPairBytes {
                active: 530,
                frozen: 0,
            },
            &WalPairBytes::ZERO,
            true,
        )),
    );
    assert_eq!(
        verdict,
        WalAccounting::CommittedLost {
            pre_bytes: 530,
            sides: SideSet::ACTIVE
        }
    );
}

#[test]
fn a_consumed_checkpoint_is_a_replay_not_a_loss() {
    let verdict = classify_side(side(3103, 0, Some(scan_with_checkpoint())));
    assert_eq!(
        verdict,
        SideVerdict::Replayed {
            pre_bytes: 3103,
            residual_bytes: 0,
            truncated_bytes: 3103,
            checkpoint: Some(CheckpointEvidence::Observed)
        }
    );
    let pair = WalPairObservation::new(
        SideObservation::empty(),
        side(3103, 0, Some(scan_with_checkpoint())),
    );
    assert_eq!(
        classify_pair(pair).checkpoint_label(),
        Some("a completed CHECKPOINT record was observed")
    );
}

#[test]
fn a_checkpoint_observed_in_the_scan_outranks_a_deletion_inference() {
    // One side observed a CHECKPOINT record; the other was inferred by the
    // engine removing it. The pair reports the stronger claim.
    let observed = side(3103, 0, Some(scan_with_checkpoint()));
    let inferred = side(0, 0, None);
    let pair = WalPairObservation::new(observed, inferred);
    assert_eq!(
        classify_pair(pair).checkpoint_label(),
        Some("a completed CHECKPOINT record was observed")
    );
}

#[test]
fn replayed_when_bytes_survive_untouched() {
    let verdict = classify_side(side(530, 530, Some(scan_with_commit())));
    assert_eq!(
        verdict,
        SideVerdict::Replayed {
            pre_bytes: 530,
            residual_bytes: 530,
            truncated_bytes: 0,
            checkpoint: None
        }
    );
}

#[test]
fn partial_active_truncation_is_a_replay_with_a_loss_report() {
    let verdict = classify_side(side(2530, 530, Some(scan_with_commit())));
    assert_eq!(
        verdict,
        SideVerdict::Replayed {
            pre_bytes: 2530,
            residual_bytes: 530,
            truncated_bytes: 2000,
            checkpoint: None
        }
    );
}

#[test]
fn a_fresh_wal_is_reported_not_refused() {
    let verdict = classify_pair(WalPairObservation::new(
        SideObservation::empty(),
        side(0, 25, None),
    ));
    assert_eq!(
        verdict,
        WalAccounting::Replayed {
            pre_bytes: 0,
            residual_bytes: 25,
            truncated_bytes: 0,
            checkpoint: None
        }
    );
    assert!(verdict.may_proceed());
}

#[test]
fn measuring_post_after_a_fresh_header_would_mask_a_loss() {
    // P2: the post snapshot must be taken immediately after `Database::new`.
    // If it is taken later, the fresh 25-byte header turns a proven loss
    // into a `Replayed` verdict.
    let lost = classify_side(side(3103, 0, Some(scan_with_commit())));
    let measured_late = classify_side(side(3103, 25, Some(scan_with_commit())));
    assert_eq!(lost, SideVerdict::CommittedLost { pre_bytes: 3103 });
    assert_eq!(
        measured_late,
        SideVerdict::Replayed {
            pre_bytes: 3103,
            residual_bytes: 25,
            truncated_bytes: 3078,
            checkpoint: None
        }
    );
    assert!(verdict_may_proceed(measured_late), "the hazard is real");
}

#[test]
fn unknown_when_a_positive_pre_has_no_scan_header() {
    // A caller that scanned nothing cannot claim `pre` bytes held no commit.
    let verdict = classify_side(side(530, 0, Some(WalScan::EMPTY)));
    assert_eq!(
        verdict,
        SideVerdict::Unknown {
            reason: UnknownReason::CommitEvidenceUnreadable
        }
    );
}

#[test]
fn unknown_when_the_bytes_cannot_be_attributed() {
    let verdict = classify_side(side(3103, 0, Some(scan_unattributable())));
    assert_eq!(
        verdict,
        SideVerdict::Unknown {
            reason: UnknownReason::CommitEvidenceUnreadable
        }
    );
}

#[test]
fn unknown_when_an_unreadable_side_still_has_residual_bytes() {
    let verdict = classify_side(side(900, 400, Some(scan_unattributable())));
    assert_eq!(
        verdict,
        SideVerdict::Unknown {
            reason: UnknownReason::CommitEvidenceUnreadable
        }
    );
}

#[test]
fn a_checksums_off_wal_with_no_surviving_bytes_is_unverifiable() {
    // B1.3 policy: no trailer means "nothing committed" is not provable.
    let verdict = classify_side(side(530, 0, Some(scan_checksums_off_no_commit())));
    assert_eq!(
        verdict,
        SideVerdict::Unknown {
            reason: UnknownReason::UnverifiableWal
        }
    );
}

#[test]
fn a_checksums_off_wal_with_a_commit_is_still_a_proven_loss() {
    let verdict = classify_side(side(530, 0, Some(scan_checksums_off_commit())));
    assert_eq!(verdict, SideVerdict::CommittedLost { pre_bytes: 530 });
}

#[test]
fn a_checksums_off_wal_with_residual_bytes_replays() {
    let verdict = classify_side(side(530, 400, Some(scan_checksums_off_no_commit())));
    assert!(matches!(verdict, SideVerdict::Replayed { .. }));
    assert!(verdict_may_proceed(verdict));
}

#[test]
fn committed_lost_when_a_frozen_loss_is_masked_by_a_residual_active_wal() {
    let verdict = classify_pair(WalPairObservation::new(
        side(300, 300, Some(scan_no_commit())),
        side(3103, 0, Some(scan_with_commit())),
    ));
    assert_eq!(
        verdict,
        WalAccounting::CommittedLost {
            pre_bytes: 3103,
            sides: SideSet::FROZEN
        }
    );
    assert!(!verdict.may_proceed());
}

#[test]
fn a_checkpoint_on_one_side_does_not_excuse_the_other() {
    let verdict = classify_pair(WalPairObservation::new(
        side(5000, 0, Some(scan_with_checkpoint())),
        side(3103, 0, Some(scan_with_commit())),
    ));
    assert_eq!(
        verdict,
        WalAccounting::CommittedLost {
            pre_bytes: 3103,
            sides: SideSet::FROZEN
        }
    );
}

#[test]
fn both_sides_lost_are_both_named() {
    let verdict = classify_pair(WalPairObservation::new(
        side(300, 0, Some(scan_with_commit())),
        side(3103, 0, Some(scan_with_commit())),
    ));
    assert_eq!(
        verdict,
        WalAccounting::CommittedLost {
            pre_bytes: 3403,
            sides: SideSet::BOTH
        }
    );
}

#[test]
fn unknown_outranks_replayed_but_not_a_proven_loss() {
    let replayed = side(530, 530, Some(scan_with_commit()));
    let unknown = side(900, 0, Some(scan_unattributable()));
    assert!(matches!(
        classify_pair(WalPairObservation::new(replayed, unknown)),
        WalAccounting::Unknown { .. }
    ));
    let lost = side(300, 0, Some(scan_with_commit()));
    assert!(matches!(
        classify_pair(WalPairObservation::new(lost, unknown)),
        WalAccounting::CommittedLost { .. }
    ));
}

// ---- B10: foreign WAL ----------------------------------------------

#[test]
fn a_foreign_wal_is_quarantined_not_refused() {
    // Arm D's contract: the donor WAL is renamed to `.corrupted.<ts>` and the
    // store reopens as `DiscardedUnreadableWal`.
    let pair = WalPairObservation::new(foreign_side(539, 0), SideObservation::empty());
    let verdict = classify_pair(pair);
    assert_eq!(
        verdict,
        WalAccounting::ForeignWal {
            pre_bytes: 539,
            sides: SideSet::ACTIVE
        }
    );
    assert!(verdict.may_proceed());
    assert_eq!(
        disposition(verdict, pair),
        Disposition::Quarantine {
            sides: SideSet::ACTIVE
        }
    );
}

#[test]
fn a_foreign_pair_quarantines_both_sides() {
    let pair = WalPairObservation::new(foreign_side(539, 0), foreign_side(2048, 0));
    let verdict = classify_pair(pair);
    assert_eq!(
        verdict,
        WalAccounting::ForeignWal {
            pre_bytes: 2587,
            sides: SideSet::BOTH
        }
    );
    assert_eq!(
        disposition(verdict, pair),
        Disposition::Quarantine {
            sides: SideSet::BOTH
        }
    );
}

#[test]
fn a_foreign_side_with_an_unattributable_scan_is_refused() {
    // `#207` C4: a one-byte flip in the database id of this store's own WAL
    // also trips verifyDatabaseID; quarantining unattributable bytes would
    // discard this store's data under a "another database" message.
    let verdict = classify_side(unattributable_foreign_side(539, 539));
    assert_eq!(
        verdict,
        SideVerdict::Unknown {
            reason: UnknownReason::CommitEvidenceUnreadable
        }
    );
    let pair = WalPairObservation::new(
        unattributable_foreign_side(539, 539),
        SideObservation::empty(),
    );
    assert!(matches!(classify_pair(pair), WalAccounting::Unknown { .. }));
}

#[test]
fn a_foreign_side_with_no_scan_is_refused() {
    let verdict = classify_side(SideObservation {
        pre: 539,
        bytes_scanned: 0,
        post: 539,
        scan: None,
        foreign: true,
    });
    assert!(matches!(verdict, SideVerdict::Unknown { .. }));
}

#[test]
fn a_proven_loss_outranks_a_foreign_peer() {
    let pair = WalPairObservation::new(
        foreign_side(539, 0),
        side(3103, 0, Some(scan_with_commit())),
    );
    assert_eq!(
        classify_pair(pair),
        WalAccounting::CommittedLost {
            pre_bytes: 3103,
            sides: SideSet::FROZEN
        }
    );
}

#[test]
fn an_unknown_side_outranks_a_foreign_peer() {
    let pair = WalPairObservation::new(
        foreign_side(539, 0),
        side(900, 0, Some(scan_unattributable())),
    );
    assert!(matches!(classify_pair(pair), WalAccounting::Unknown { .. }));
}

#[test]
fn a_foreign_wal_outranks_a_replayed_peer() {
    let pair = WalPairObservation::new(
        foreign_side(539, 0),
        side(530, 530, Some(scan_with_commit())),
    );
    assert!(matches!(
        classify_pair(pair),
        WalAccounting::ForeignWal { .. }
    ));
}

// ---- the corrected table, exhaustively --------------------------------

#[derive(Clone, Copy, Debug)]
enum Shape {
    NoScan,
    CleanNoCommit,
    CleanCommit,
    ConsumedCheckpoint,
    TornNoCommit,
    TornUnvalidated,
    Corrupt,
    ChecksumsOffNoCommit,
    ChecksumsOffCommit,
    Oversized,
    EmptyScan,
}

const SHAPES: [Shape; 11] = [
    Shape::NoScan,
    Shape::CleanNoCommit,
    Shape::CleanCommit,
    Shape::ConsumedCheckpoint,
    Shape::TornNoCommit,
    Shape::TornUnvalidated,
    Shape::Corrupt,
    Shape::ChecksumsOffNoCommit,
    Shape::ChecksumsOffCommit,
    Shape::Oversized,
    Shape::EmptyScan,
];

fn scan_shape(shape: Shape) -> Option<WalScan> {
    match shape {
        Shape::NoScan => None,
        Shape::CleanNoCommit => Some(scan_no_commit()),
        Shape::CleanCommit => Some(scan_with_commit()),
        Shape::ConsumedCheckpoint => Some(scan_with_checkpoint()),
        Shape::TornNoCommit => Some(scan_torn_no_commit()),
        Shape::TornUnvalidated => Some(scan_torn_unvalidated()),
        Shape::Corrupt => Some(scan_unattributable()),
        Shape::ChecksumsOffNoCommit => Some(scan_checksums_off_no_commit()),
        Shape::ChecksumsOffCommit => Some(scan_checksums_off_commit()),
        Shape::Oversized => Some(scan_oversized()),
        Shape::EmptyScan => Some(WalScan::EMPTY),
    }
}

/// What each shape's scan must report; a scanner change that alters a shape
/// fails the exhaustive table loudly.
fn shape_evidence(shape: Shape) -> (Option<CommitEvidence>, bool) {
    match shape {
        Shape::NoScan => (None, false),
        Shape::CleanNoCommit | Shape::TornNoCommit => (Some(CommitEvidence::None), false),
        Shape::CleanCommit | Shape::ChecksumsOffCommit => (Some(CommitEvidence::Some), false),
        Shape::ConsumedCheckpoint => (Some(CommitEvidence::Some), true),
        Shape::ChecksumsOffNoCommit => (Some(CommitEvidence::Unverifiable), false),
        Shape::TornUnvalidated | Shape::Corrupt | Shape::Oversized => {
            (Some(CommitEvidence::Unknown), false)
        }
        Shape::EmptyScan => (Some(CommitEvidence::None), false),
    }
}

/// An independent restatement of the per-side rules, over primitives.
fn reference_side(pre: u64, post: u64, shape: Shape, foreign: bool) -> SideVerdict {
    if pre == 0 {
        return if post == 0 {
            SideVerdict::NoWal
        } else {
            SideVerdict::FreshWal { bytes: post }
        };
    }
    if matches!(shape, Shape::EmptyScan) {
        return SideVerdict::Unknown {
            reason: UnknownReason::CommitEvidenceUnreadable,
        };
    }
    if matches!(shape, Shape::Oversized) {
        return SideVerdict::Deferred {
            pre_bytes: pre,
            reason: DeferralReason::ScanTooLarge,
        };
    }
    let (evidence, observed_checkpoint) = shape_evidence(shape);
    let checkpoint = if observed_checkpoint {
        Some(CheckpointEvidence::Observed)
    } else {
        None
    };
    let evidence = match evidence {
        Some(e) => e,
        None => {
            return SideVerdict::Unknown {
                reason: UnknownReason::CommitEvidenceUnreadable,
            };
        }
    };
    if foreign && !matches!(evidence, CommitEvidence::Unknown) {
        return SideVerdict::ForeignWal { pre_bytes: pre };
    }
    match (evidence, post == 0) {
        (CommitEvidence::None, false) | (CommitEvidence::Unverifiable, false) => {
            SideVerdict::Replayed {
                pre_bytes: pre,
                residual_bytes: post,
                truncated_bytes: pre.saturating_sub(post),
                checkpoint,
            }
        }
        (CommitEvidence::Some, false) => SideVerdict::Replayed {
            pre_bytes: pre,
            residual_bytes: post,
            truncated_bytes: pre.saturating_sub(post),
            checkpoint,
        },
        (CommitEvidence::None, true) => SideVerdict::NothingCommitted {
            uncommitted_bytes: pre,
        },
        (CommitEvidence::Unverifiable, true) => SideVerdict::Unknown {
            reason: UnknownReason::UnverifiableWal,
        },
        (CommitEvidence::Unknown, _) => SideVerdict::Unknown {
            reason: UnknownReason::CommitEvidenceUnreadable,
        },
        (CommitEvidence::Some, true) if checkpoint.is_none() => {
            SideVerdict::CommittedLost { pre_bytes: pre }
        }
        (CommitEvidence::Some, true) => SideVerdict::Replayed {
            pre_bytes: pre,
            residual_bytes: 0,
            truncated_bytes: pre,
            checkpoint,
        },
    }
}

#[test]
fn every_per_side_combination_matches_the_reference_table() {
    let mut rows = 0usize;
    for shape in SHAPES {
        for foreign in [false, true] {
            for pre in [0u64, 9, 530, 3103] {
                for post in [0u64, 25, 400, 530, 5000] {
                    let observed = classify_side(SideObservation {
                        pre,
                        bytes_scanned: pre.min(MAX_SCAN_BYTES + 1),
                        post,
                        scan: scan_shape(shape),
                        foreign,
                    });
                    assert_eq!(
                        observed,
                        reference_side(pre, post, shape, foreign),
                        "pre={pre} post={post} shape={shape:?} foreign={foreign}"
                    );
                    if pre > 0 && !matches!(shape, Shape::NoScan) {
                        let scan = scan_shape(shape).expect("pre>0 scans");
                        assert_eq!(
                            Some(scan.commit_evidence()),
                            shape_evidence(shape).0,
                            "shape {shape:?} must scan as its name says"
                        );
                        assert_eq!(
                            scan.ended_in_checkpoint(),
                            shape_evidence(shape).1,
                            "shape {shape:?} checkpoint flag"
                        );
                    }
                    rows += 1;
                }
            }
        }
    }
    assert_eq!(rows, 11 * 2 * 4 * 5);
}

#[test]
fn the_pair_fold_is_a_commutative_join() {
    for a in SHAPES {
        for b in SHAPES {
            let ab = classify_pair(WalPairObservation::new(
                side(530, 0, scan_shape(a)),
                side(3103, 0, scan_shape(b)),
            ));
            let ba = classify_pair(WalPairObservation::new(
                side(3103, 0, scan_shape(b)),
                side(530, 0, scan_shape(a)),
            ));
            assert_eq!(
                swap_accounting_sides(ab),
                ba,
                "fold({a:?}, {b:?}) is not symmetric under a side swap"
            );
        }
    }
}

fn swap_accounting_sides(verdict: WalAccounting) -> WalAccounting {
    match verdict {
        WalAccounting::CommittedLost { pre_bytes, sides } => WalAccounting::CommittedLost {
            pre_bytes,
            sides: swap_sides(sides),
        },
        WalAccounting::ForeignWal { pre_bytes, sides } => WalAccounting::ForeignWal {
            pre_bytes,
            sides: swap_sides(sides),
        },
        WalAccounting::Deferred { pre_bytes, sides } => WalAccounting::Deferred {
            pre_bytes,
            sides: swap_sides(sides),
        },
        WalAccounting::Unknown { reason, sides } => WalAccounting::Unknown {
            reason,
            sides: swap_sides(sides),
        },
        WalAccounting::NothingCommitted {
            uncommitted_bytes,
            sides,
        } => WalAccounting::NothingCommitted {
            uncommitted_bytes,
            sides: swap_sides(sides),
        },
        other => other,
    }
}

fn swap_sides(sides: SideSet) -> SideSet {
    let mut out = SideSet::EMPTY;
    if sides.contains(SideSet::ACTIVE) {
        out = out.union(SideSet::FROZEN);
    }
    if sides.contains(SideSet::FROZEN) {
        out = out.union(SideSet::ACTIVE);
    }
    out
}

#[test]
fn folding_never_proceeds_when_a_side_refuses() {
    for a in SHAPES {
        for b in SHAPES {
            let verdict = classify_pair(WalPairObservation::new(
                side(530, 0, scan_shape(a)),
                side(530, 0, scan_shape(b)),
            ));
            let side_proceeds = |shape: Shape| {
                !matches!(
                    classify_side(side(530, 0, scan_shape(shape))),
                    SideVerdict::CommittedLost { .. }
                        | SideVerdict::Unknown { .. }
                        | SideVerdict::Deferred { .. }
                )
            };
            assert_eq!(
                verdict.may_proceed(),
                side_proceeds(a) && side_proceeds(b),
                "fold({a:?}, {b:?}) = {verdict:?}"
            );
        }
    }
}

// ---- refusal protocol -------------------------------------------------

#[test]
fn refusal_restores_only_sides_that_lost_all_bytes() {
    let pair = WalPairObservation::new(
        side(530, 530, Some(scan_with_commit())),
        side(3103, 0, Some(scan_with_commit())),
    );
    let verdict = classify_pair(pair);
    assert!(matches!(verdict, WalAccounting::CommittedLost { .. }));
    assert_eq!(
        disposition(verdict, pair),
        Disposition::Refuse {
            restore: SideSet::FROZEN
        },
        "the active side still holds its residual bytes and must not be \
         restored over the engine's truncation"
    );
}

#[test]
fn refusal_restores_both_sides_when_both_are_empty() {
    let pair = WalPairObservation::new(
        side(300, 0, Some(scan_with_commit())),
        side(3103, 0, Some(scan_with_commit())),
    );
    assert_eq!(
        disposition(classify_pair(pair), pair),
        Disposition::Refuse {
            restore: SideSet::BOTH
        }
    );
}

#[test]
fn a_proceeding_verdict_never_restores() {
    for (pre, post, scan) in [
        (0u64, 0u64, None),
        (0, 25, None),
        (530, 0, Some(scan_no_commit())),
        (530, 530, Some(scan_with_commit())),
    ] {
        let pair = WalPairObservation::new(side(pre, post, scan), SideObservation::empty());
        let verdict = classify_pair(pair);
        assert!(verdict.may_proceed(), "{verdict:?}");
        assert_eq!(disposition(verdict, pair), Disposition::Proceed);
    }
}

// ---- telemetry --------------------------------------------------------

#[test]
fn every_verdict_has_a_stable_slug() {
    assert_eq!(WalAccounting::NoWal.slug(), "no_wal");
    assert_eq!(
        WalAccounting::NothingCommitted {
            uncommitted_bytes: 1,
            sides: SideSet::ACTIVE
        }
        .slug(),
        "nothing_committed"
    );
    assert_eq!(
        WalAccounting::CommittedLost {
            pre_bytes: 1,
            sides: SideSet::FROZEN
        }
        .slug(),
        "committed_lost"
    );
    assert_eq!(
        WalAccounting::ForeignWal {
            pre_bytes: 1,
            sides: SideSet::ACTIVE
        }
        .slug(),
        "foreign_wal"
    );
    assert_eq!(
        WalAccounting::Replayed {
            pre_bytes: 0,
            residual_bytes: 0,
            truncated_bytes: 0,
            checkpoint: None
        }
        .slug(),
        "replayed"
    );
    assert_eq!(
        WalAccounting::Unknown {
            reason: UnknownReason::UnverifiableWal,
            sides: SideSet::ACTIVE
        }
        .slug(),
        "unknown"
    );
}

#[test]
fn side_sets_label_themselves() {
    assert_eq!(SideSet::EMPTY.label(), "-");
    assert_eq!(SideSet::ACTIVE.label(), "active");
    assert_eq!(SideSet::FROZEN.label(), "frozen");
    assert_eq!(SideSet::BOTH.label(), "active+frozen");
}
