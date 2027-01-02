use super::LadybugStore;
use super::PathBuf;
use super::Result;
use super::db_alias_key;
use super::escape_ladybug_string;

impl LadybugStore {
    /// The snapshot retention budget `export_database` prunes with. The
    /// operator override `NEUROSTRATA_SNAPSHOT_RETENTION_COUNT` wins over
    /// the hygiene config, floored at one snapshot: a configured count below
    /// the config's five must be honoured, not raised to it (issue #89).
    /// An unset or unparseable override falls through to the hygiene
    /// config loaded from the default `config.json` path, so the persisted
    /// `storage_hygiene.snapshot_retention_count` is honoured.
    pub(crate) fn configured_snapshot_retention_count() -> usize {
        std::env::var("NEUROSTRATA_SNAPSHOT_RETENTION_COUNT")
            .ok()
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or_else(|| {
                crate::config::Config::from_default_path()
                    .ok()
                    .map(|c| c.storage_hygiene.snapshot_retention_count)
                    .unwrap_or_else(|| {
                        crate::storage::snapshot::StorageHygieneConfig::default()
                            .snapshot_retention_count
                    })
            })
            .max(1)
    }

    /// Snapshot the on-disk database files (`<source>`, `<source>.wal`, and
    /// `<source>.store-state.json`) into `dir` without opening the database.
    /// Used both by `export_database` (after an online `CHECKPOINT`) and by
    /// `neurostrata-mcp backup --no-open` when strict WAL verification refuses
    /// to open the store (`#196`).
    ///
    /// This is the uncoordinated entry point: the caller does not hold the
    /// store, so the manifest records `coordinated: false` (#209).
    pub fn export_database_files(source: &std::path::Path, dir: &std::path::Path) -> Result<()> {
        Self::export_database_files_with_provenance(source, dir, false)
    }

    /// [`Self::export_database_files`] that reports every copied member to
    /// `during_copy` as it is written (#241).
    ///
    /// The observer runs while the copy is still in flight, so a caller can
    /// observe the store *during* the copy window instead of only before or
    /// after it. That is what makes "the store lock is held across the whole
    /// window" a fact a caller can check rather than a claim it has to
    /// believe.
    pub fn export_database_files_observed(
        source: &std::path::Path,
        dir: &std::path::Path,
        during_copy: &dyn Fn(&str),
    ) -> Result<()> {
        Self::export_database_files_with_provenance_observed(source, dir, false, during_copy)
    }

    /// [`Self::export_database_files`] with an explicit provenance: `true`
    /// only when the caller holds the store for the whole copy (the online
    /// `export_database` path).
    pub(super) fn export_database_files_with_provenance(
        source: &std::path::Path,
        dir: &std::path::Path,
        coordinated: bool,
    ) -> Result<()> {
        Self::export_database_files_with_provenance_observed(source, dir, coordinated, &|_| {})
    }

    /// [`Self::export_database_files_with_provenance`] that reports each
    /// copied member to `during_copy` (#241).
    fn export_database_files_with_provenance_observed(
        source: &std::path::Path,
        dir: &std::path::Path,
        coordinated: bool,
        during_copy: &dyn Fn(&str),
    ) -> Result<()> {
        Self::export_database_files_inner(source, dir, coordinated, during_copy, &mut |_| {})
    }

    /// Test-only entry point that runs `between_copy` between each member
    /// copy and its post-copy stat, so the retry/abort arithmetic is
    /// testable without racing a real writer (#209).
    #[cfg(test)]
    pub(super) fn export_database_files_with_copy_hook(
        source: &std::path::Path,
        dir: &std::path::Path,
        between_copy: &mut dyn FnMut(&std::path::Path),
    ) -> Result<()> {
        Self::export_database_files_inner(source, dir, false, &|_| {}, between_copy)
    }

    /// [`Self::export_database_files_with_provenance_observed`] with an
    /// explicit between-copy hook. Production passes a no-op, so its
    /// behavior is unchanged.
    fn export_database_files_inner(
        source: &std::path::Path,
        dir: &std::path::Path,
        coordinated: bool,
        during_copy: &dyn Fn(&str),
        between_copy: &mut dyn FnMut(&std::path::Path),
    ) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let target = dir.join("ladybug.store");
        // Bracketed copy: an external writer mutating the file between the
        // stat calls means the copy is torn, so retry once and abort the
        // snapshot if it still changes (issue #95).
        copy_file_bracketed_with(source, &target, "source store", &mut *between_copy)?;
        during_copy("ladybug.store");

        // A WAL left behind after the checkpoint (or before recovery in
        // `--no-open` mode) rides along, so a restore replays or preserves it.
        // Its role is recorded (#209): `.wal` is active, `.wal.checkpoint` is
        // the frozen WAL of a crashed checkpoint, and a mixed pair carries
        // BOTH byte streams (`wal_kind: both`) — the frozen side is never
        // silently dropped. The copies get the same bracket as the database: a
        // WAL copied at a different instant than the database is exactly the
        // tear this snapshot must refuse.
        let wal_role = WalRole::on_disk(source)?;
        let dest_wal = dir.join("ladybug.store.wal");
        let dest_checkpoint_wal = dir.join("ladybug.store.wal.checkpoint");
        // A member this export does not produce must not survive from an
        // earlier export into the same directory.
        let remove_stale = |path: &std::path::Path| -> Result<()> {
            if path.exists() {
                std::fs::remove_file(path).map_err(|e| {
                    anyhow::anyhow!(
                        "could not remove the stale snapshot member {}: {}",
                        path.display(),
                        e
                    )
                })?;
            }
            Ok(())
        };
        match wal_role {
            WalRole::None => {
                remove_stale(&dest_wal)?;
                remove_stale(&dest_checkpoint_wal)?;
            }
            WalRole::Active | WalRole::Frozen => {
                let wal_suffix = if wal_role == WalRole::Frozen {
                    ".wal.checkpoint"
                } else {
                    ".wal"
                };
                copy_file_bracketed_with(
                    &append_suffix(source, wal_suffix),
                    &dest_wal,
                    "write-ahead log",
                    &mut *between_copy,
                )?;
                during_copy("ladybug.store.wal");
                remove_stale(&dest_checkpoint_wal)?;
            }
            WalRole::Both => {
                copy_file_bracketed_with(
                    &append_suffix(source, ".wal"),
                    &dest_wal,
                    "active write-ahead log",
                    &mut *between_copy,
                )?;
                during_copy("ladybug.store.wal");
                copy_file_bracketed_with(
                    &append_suffix(source, ".wal.checkpoint"),
                    &dest_checkpoint_wal,
                    "frozen write-ahead log",
                    &mut *between_copy,
                )?;
                during_copy("ladybug.store.wal.checkpoint");
            }
        }
        // The pair must not have moved under the copies: if a side appeared
        // or vanished while the snapshot ran, the recorded role describes a
        // different instant than the copied WAL.
        let wal_role_after = WalRole::on_disk(source)?;
        if wal_role_after != wal_role {
            return Err(anyhow::anyhow!(
                "the write-ahead log role changed during the snapshot copy ({} -> {}); the snapshot is aborted (#209)",
                wal_role.as_manifest(),
                wal_role_after.as_manifest()
            ));
        }

        // The checkpoint shadow and its pinned marker are the engine's record
        // of a checkpoint that had committed but not yet been applied (#209):
        // without them a restored crashed store cannot replay the
        // checkpointed prefix, so they ride along under their own names.
        for (suffix, member, label) in [
            (".shadow", "ladybug.store.shadow", "checkpoint shadow"),
            (
                ".pinned.tmp",
                "ladybug.store.pinned.tmp",
                "pinned-checkpoint marker",
            ),
        ] {
            let from = append_suffix(source, suffix);
            let to = dir.join(member);
            if from.exists() {
                copy_file_bracketed_with(&from, &to, label, &mut *between_copy)?;
                during_copy(member);
            } else if to.exists() {
                std::fs::remove_file(&to).map_err(|e| {
                    anyhow::anyhow!(
                        "could not remove the stale {} from the snapshot: {}",
                        member,
                        e
                    )
                })?;
            }
        }

        let sidecar = crate::model_choice::store_state_path(&db_alias_key(source));
        let dest_sidecar = dir.join("ladybug.store.store-state.json");
        if sidecar.exists() {
            std::fs::copy(&sidecar, &dest_sidecar).map_err(|e| {
                anyhow::anyhow!(
                    "could not copy the store-state sidecar into the snapshot: {}",
                    e
                )
            })?;
            during_copy("ladybug.store.store-state.json");
        } else if dest_sidecar.exists() {
            std::fs::remove_file(&dest_sidecar).map_err(|e| {
                anyhow::anyhow!(
                    "could not remove the stale store-state sidecar from the snapshot: {}",
                    e
                )
            })?;
        }
        let provenance = if coordinated {
            crate::storage::snapshot::PROVENANCE_COORDINATED
        } else {
            crate::storage::snapshot::PROVENANCE_UNVERIFIED
        };
        let manifest = serde_json::json!({
            "format": crate::storage::snapshot::SNAPSHOT_FORMAT,
            "version": crate::storage::snapshot::SNAPSHOT_VERSION,
            "created_at": chrono::Utc::now().to_rfc3339(),
            "source": source.display().to_string(),
            "bytes": std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0),
            "coordinated": coordinated,
            "provenance": provenance,
            "wal_kind": wal_role.as_manifest(),
        });
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest)?,
        )?;
        crate::storage::snapshot::write_checksums(dir)
            .map_err(|e| anyhow::anyhow!("could not write snapshot checksums: {}", e))?;

        if let Some(parent) = dir.parent() {
            let keep = Self::configured_snapshot_retention_count();
            let expired = crate::storage::snapshot::select_expired_snapshots(parent, keep);
            if let Ok(expired) = expired
                && !expired.is_empty()
            {
                tracing::debug!("{} expired snapshots eligible for pruning", expired.len());
            }
            if std::env::var("NEUROSTRATA_PRUNE_SNAPSHOTS").is_ok()
                && let Err(e) = crate::storage::snapshot::prune_expired_snapshots(parent, keep)
            {
                tracing::warn!("prune_expired_snapshots failed: {e}");
            }
        }
        Ok(())
    }
    /// Clear a relink pending marker only while the pointer still names
    /// `generation` and carries that generation's provenance. An empty tree
    /// has nothing to replay but is still a completed relink.
    pub(super) async fn clear_pending_relink_if_active(
        &self,
        namespace: &str,
        source_key: &str,
        generation: u64,
    ) -> Result<()> {
        let pointer_id = escape_ladybug_string(&crate::parser::ingest::generation_key(
            namespace, source_key,
        ));
        let lease = escape_ladybug_string(&crate::parser::generation::stage_lease_id(
            namespace, source_key, generation,
        ));
        let safe_ns = escape_ladybug_string(namespace);
        let safe_sk = escape_ladybug_string(source_key);
        self.write_with_deadline("clearing a no-work relink marker", move |conn| {
            // Legacy rows predate leases: their owner columns are the only
            // provenance available, so they still get a guarded clear.
            let clear = format!(
                "MATCH (g:IngestGeneration) WHERE g.id = '{pointer_id}' AND g.active_generation = {generation} AND (g.stage_lease_id = '{lease}' OR (g.stage_lease_id = '' AND g.namespace = '{safe_ns}' AND g.source_key = '{safe_sk}')) SET g.relink_pending = false, g.stage_lease_id = '{lease}'"
            );
            conn.query(&clear)?;
            Ok(())
        })
        .await
    }
}

/// Append a literal suffix to a path (never `with_extension`, which would
/// rewrite a name that already carries one).
pub(super) fn append_suffix(base: &std::path::Path, suffix: &str) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Copy one snapshot member, bracketed by its source `(len, mtime)` (#95, #209).
///
/// A writer mutating the member between the stat calls means the copied bytes
/// are not one instant. One observed change is retried (the second attempt may
/// catch a settled file); a second change aborts the snapshot rather than
/// pairing a torn member with the rest of the set.
pub(super) fn copy_file_bracketed_with<F: FnMut(&std::path::Path)>(
    source: &std::path::Path,
    dest: &std::path::Path,
    label: &str,
    mut between: F,
) -> Result<()> {
    let stamp = |path: &std::path::Path| -> Result<(u64, Option<std::time::SystemTime>)> {
        let meta = std::fs::metadata(path).map_err(|e| {
            anyhow::anyhow!(
                "could not stat the {} {:?} during the snapshot copy: {}",
                label,
                path,
                e
            )
        })?;
        Ok((meta.len(), meta.modified().ok()))
    };

    let mut attempts = 0u8;
    loop {
        let before = stamp(source)?;
        std::fs::copy(source, dest).map_err(|e| {
            anyhow::anyhow!(
                "could not copy the {} {:?} into the snapshot: {}",
                label,
                source,
                e
            )
        })?;
        // Production runs no hook; the seam exists so the retry/abort
        // arithmetic is testable without racing a real writer.
        between(source);
        let after = stamp(source)?;
        if before == after {
            return Ok(());
        }
        attempts += 1;
        if attempts > 1 {
            return Err(anyhow::anyhow!(
                "the {} {:?} changed during the snapshot copy twice; its bytes are not one instant, so the snapshot is aborted (#209)",
                label,
                source
            ));
        }
    }
}

/// Which WAL sides a store presents on disk right now (#209).
///
/// A store does **not** always have at most one side: the engine's
/// `preflight_wal_headers` accepts a mixed pair (both sides parse and agree on
/// the checksum flag) as a usable single store. So a snapshot records `Both`
/// and carries both byte streams; preferring the active side here would drop
/// committed data from the copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WalRole {
    Active,
    Frozen,
    Both,
    None,
}

impl WalRole {
    /// Which WAL sides the store presents on disk right now (#209).
    ///
    /// A side is either absent or a regular file. A symlink is not "the WAL
    /// is somewhere else" -- it is a pointer, and following it would copy
    /// whatever it points at into the snapshot under the WAL's name (#241).
    /// A broken symlink is still a symlink, so it is refused rather than
    /// read as "there is no WAL here" (which would write a manifest
    /// claiming a role the store does not have). Anything that is not a
    /// regular file is refused for the same reason.
    fn on_disk(source: &std::path::Path) -> Result<Self> {
        let side = |suffix: &str| -> Result<bool> {
            let path = append_suffix(source, suffix);
            match std::fs::symlink_metadata(&path) {
                Ok(meta) => {
                    let file_type = meta.file_type();
                    if file_type.is_symlink() {
                        return Err(anyhow::anyhow!(
                            "the write-ahead log side {:?} is a symlink; refusing to copy it into the snapshot (#241)",
                            path
                        ));
                    }
                    if !file_type.is_file() {
                        return Err(anyhow::anyhow!(
                            "the write-ahead log side {:?} is not a regular file; refusing to copy it into the snapshot (#241)",
                            path
                        ));
                    }
                    Ok(true)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(anyhow::anyhow!(
                    "could not stat the write-ahead log side {:?}: {}",
                    path,
                    e
                )),
            }
        };
        match (side(".wal")?, side(".wal.checkpoint")?) {
            (true, true) => Ok(WalRole::Both),
            (true, false) => Ok(WalRole::Active),
            (false, true) => Ok(WalRole::Frozen),
            (false, false) => Ok(WalRole::None),
        }
    }

    /// The `wal_kind` value this role records in the manifest.
    fn as_manifest(self) -> &'static str {
        match self {
            WalRole::Active => crate::storage::snapshot::WAL_KIND_ACTIVE,
            WalRole::Frozen => crate::storage::snapshot::WAL_KIND_FROZEN,
            WalRole::Both => crate::storage::snapshot::WAL_KIND_BOTH,
            WalRole::None => crate::storage::snapshot::WAL_KIND_NONE,
        }
    }
}
