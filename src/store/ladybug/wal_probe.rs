/// Which WAL file of the pair a preservation or restore step is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WalSide {
    Active,
    Frozen,
}

impl WalSide {
    pub(super) fn path(self, local_path: &std::path::Path) -> std::path::PathBuf {
        let mut os = local_path.to_path_buf().into_os_string();
        os.push(self.suffix());
        std::path::PathBuf::from(os)
    }

    const fn suffix(self) -> &'static str {
        match self {
            WalSide::Active => ".wal",
            WalSide::Frozen => ".wal.checkpoint",
        }
    }

    pub(super) const fn artifact_marker(self) -> &'static str {
        match self {
            WalSide::Active => ".wal.unclean.",
            WalSide::Frozen => ".wal.checkpoint.unclean.",
        }
    }
}

/// True byte sizes of both WAL sides at one instant. An absent side is zero;
/// any other stat error is returned so capped admission cannot treat a live
/// WAL as smaller than it is (#453 review).
pub(super) fn try_wal_pair_sizes(local_path: &std::path::Path) -> std::io::Result<(u64, u64)> {
    let len = |side: WalSide| match std::fs::metadata(side.path(local_path)) {
        Ok(metadata) => Ok(metadata.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    };
    Ok((len(WalSide::Active)?, len(WalSide::Frozen)?))
}

/// Lenient WAL sizes for the accounting and checkpoint paths.
pub(super) fn wal_pair_sizes(local_path: &std::path::Path) -> (u64, u64) {
    try_wal_pair_sizes(local_path).unwrap_or((0, 0))
}
