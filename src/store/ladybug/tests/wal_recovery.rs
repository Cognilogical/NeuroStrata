use super::*;

mod preservation;
mod provenance;
mod strict_mode;
mod unverified_replay;

pub(in crate::store::ladybug::tests) fn write_wal_header(
    path: &std::path::Path,
    checksums: bool,
    len: usize,
) {
    let mut bytes = vec![0x2au8; 16];
    bytes.push(u8::from(checksums));
    if checksums {
        bytes.extend_from_slice(&[0u8; 8]);
    }
    bytes.resize(len.max(bytes.len()), 0);
    std::fs::write(path, &bytes).unwrap();
}

/// A minimal checksums-off WAL with one committed record.
pub(in crate::store::ladybug::tests) fn checksums_off_scan_with_commit(
) -> crate::store::wal_accounting::WalScan {
    fn frame(record_type: u8) -> Vec<u8> {
        let mut payload = vec![record_type];
        payload.extend_from_slice(&0u64.to_ne_bytes());
        let mut out = (payload.len() as u64).to_ne_bytes().to_vec();
        out.extend_from_slice(&payload);
        out
    }
    let mut bytes = vec![0u8; 16];
    bytes.push(0); // 17-byte checksums-off header
    bytes.extend_from_slice(&frame(1)); // BEGIN
    bytes.extend_from_slice(&frame(2)); // COMMIT
    crate::store::wal_accounting::scan_wal(&bytes)
}
