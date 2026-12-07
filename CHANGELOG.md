# 📓 NeuroStrata Changelog

All notable changes to the NeuroStrata project will be documented in this file.

---

## [Unreleased]

### Changed

- **`lbug` (LadybugDB) 0.22.3 → 0.23.1 (`Cargo.toml`, `Cargo.lock`, `crates/ontobug/Cargo.toml`).** In 0.23.1 a query result row is fallible: iterating a `QueryResult` yields `Result<Vec<Value>, ConversionError>` where 0.22.3 yielded `Vec<Value>` and unwrapped inside the iterator, so a row that failed to materialize panicked. The row-consumption adaptation for that API landed separately in #562 (the `RowResult` seam, with per-site dispositions); this change is the pin itself and touches no Rust source. Two store test assertions are recalibrated for 0.23.1 behaviour in a follow-up commit on the PR (the failed-checkpoint growth bound and the `SystemConfig` Debug rendering); no production code changes. The lockfile's only package version change is the `lbug` hunk (version and checksum); the package count is unchanged, and re-resolution re-points five `rand` edges in the oxigraph family between versions already in the lock.
  - **CI and release builds pin the engine archive to match (`.github/workflows/ci.yml`, `nightly.yml`, `release.yml`).** `LBUG_VERSION` moves 0.22.3 → 0.23.1 on every build/test job, per the standing rule recorded with the 0.22.3 bump: the engine the lbug build script downloads matches the crate version in `Cargo.lock`.
- **Plugin file-recall path resolution and labels (`plugins/core/index.ts`, #536).** Relative tool file paths are joined onto the agent's working folder before requesting file-governing rules, so recall resolves the same file the agent is editing. Recall labels prefer the daemon's `resolved_path` (falling back to the requested path) and recall is split across the two-folder boundary (agent folder vs. governing-rule source) to avoid misattributed labels.

---

## [1.19.1] - 2026-11-24

### Added

- **Daemon-native incremental AST freshness watcher (`src/ingest_watch.rs`, `src/main.rs`, `src/daemon.rs`, #359).** Registers watched roots with strict v1 JSON persistence, J6 caller-path re-check on load and at fire time, debounced coalesced ingest, bounded exponential backoff, and fail-closed activation retry. A root swapped for an out-of-bound path while events are pending is refused before ingestion; failed triggers schedule retries from completion; stored-but-inactive roots retry activation (#396, #397, #398).
- **Namespace-scoped CLI and hook routing (`src/main.rs`, `src/task/harness_plugins.rs`, `src/task/push_namespaces.rs`, #374, #388).** Adds namespace resolution for hooks, makes the push gate cover every pushed path's namespace, and restores the hardening lost in the earlier merge.

### Fixed

- **Connector idempotency and kernel receipt alignment (`src/connectors/mod.rs`, `src/kernel/mod.rs`, #362, #399).** Persisted connector keys now include the action receipt, matching the kernel's effect dedup triple in both connector implementations and hydration, so a retry under a different receipt names a distinct effect instead of silently returning an earlier result.
- **Code-scanning remediation (`src/root_marker.rs`, `src/daemon.rs`, `src/guard/validator.rs`, `src/handlers/taxonomy.rs`, `src/synaptic_mesh/worker.rs`, #400, #402).** Canonical containment is re-verified at the marker read site; MCP envelopes are bounded and nesting-checked before typed deserialization; guard and taxonomy parsing use validated objects. Main's open code-scanning alerts are **0**, confirmed after re-analysis of the merge commit.
