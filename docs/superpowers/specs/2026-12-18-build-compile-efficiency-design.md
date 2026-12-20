# Build/compile efficiency — staged-quality cache, rustc slots, CI caches

## Metadata

- Date: 2026-12-18
- Task: `neurostrata-oh3y` (namespace `NeuroStrata`)
- Branch: `perf/build-compile-efficiency` (base `origin/main` `a4751936`)
- Status: design/spec (implementation follows the paired plan)
- Scope: local staged-quality pre-commit path, local rustc wrapper configurability, CI cache steps/docs.

## Purpose

Reduce repeated compile cost in three measured hot paths without weakening any
safety, correctness, or verification gate:

1. `scripts/check-staged-quality.sh` currently materializes the staged index in a
   fresh `mktemp` tree and runs `cargo clippy --workspace --all-targets --locked`
   with a fresh `CARGO_TARGET_DIR` under that temp dir, then deletes it on exit.
   Every commit hook cold-compiles all Rust deps and native build scripts
   (OpenSSL/lbug/ort) — ~20 minutes observed.
2. `scripts/rustc-memory-guard.sh` hardcodes two slots. The two-slot default is a
   measured OOM-safety invariant and must remain the default, but operators need a
   validated override for larger hosts.
3. `.github/workflows/ci.yml` cold-builds Rust deps, Lean (`~/.elan`, `proofs/.lake`),
   and Kani on every run. Docs currently state "every run cold — nothing is cached".

## Non-goals

- No new Cargo dependencies, no sccache, no Docker cargo-chef/BuildKit cache
  mounts (Dockerfile.build is a runtime toolchain image; source is bind-mounted at
  runtime and the named `/target` + `/cargo` volumes already persist).
- No TLS/OpenSSL, linker, Cargo profile, `opt-level`, debug-assertion,
  overflow-check, debug-info, or feature changes.
- No default `jobs`/slot change (default remains 2). No crate split.
- No skipped tests, no weakened assertions, no `#[allow]`, no stubs, no deferral.
- No CI gate/verification step removed or reordered semantically; no
  `continue-on-error` added. No PR publication.
- No changes to workflow files other than `.github/workflows/ci.yml`.

## Current evidence (verified)

### Staged quality hook

- `scripts/check-staged-quality.sh` (`set -euo pipefail`) resolves `ROOT`,
  classifies staged files (NUL-delimited, excludes `.NeuroStrata/`, deleted,
  unstaged-only), then when staged files exist creates
  `tmpdir=$(mktemp -d "${TMPDIR:-/tmp}/staged-quality.XXXXXX")`, sets
  `CHECK_ROOT="$tmpdir/tree"`, materializes the full staged index with
  `git checkout-index --all --prefix="$CHECK_ROOT/"`, and installs a trap that
  removes `$STAGED_LIST` and `$tmpdir`.
- Rustfmt runs in `CHECK_ROOT`; Clippy runs in `CHECK_ROOT` with
  `CARGO_TARGET_DIR="$tmpdir/clippy-target"`, piped as NDJSON to
  `node scripts/clippy-staged-diagnostics.mjs --root "$CHECK_ROOT" --dep-info-root "$clippy_target_dir" --staged ...`.
  Any nonzero cargo exit is fatal; node exit 2 means malformed NDJSON, other
  nonzero means staged diagnostics or unbuilt staged Rust. Logs
  (`clippy-stderr.log`, `filter-stderr.log`) live in `$tmpdir`.
- ESLint runs from `$CHECK_ROOT/web-ui` after optionally symlinking
  `$ROOT/web-ui/node_modules` into the staged snapshot; Prettier/Shellcheck run
  in `$CHECK_ROOT`. The script promises never to write project files or the Git
  index.
- `scripts/test-staged-quality.sh` contains 28 named tests covering routing,
  whitespace safety, filtering, missing-tool diagnostics, failure propagation,
  unchanged index/worktree hashes, clippy filtering/exit handling, local-only
  Prettier/ESLint, hook delegation, staged/worktree mismatch, type-change,
  edition selection, repo-absence fail-closed, and CI wiring.

### Rustc memory guard

- `.cargo/config.toml`: `jobs = 2`, `rustc-wrapper = "scripts/rustc-memory-guard.sh"`;
  Linux target uses `-C link-arg=-fuse-ld=lld`.
- `scripts/rustc-memory-guard.sh` hardcodes `SLOT1=.../slot-1`, `SLOT2=.../slot-2`,
  default lock dir `/var/tmp/neurostrata-rustc-$UID`, `NEUROSTRATA_RUSTC_LOCK_DIR`
  override, fail-closed checks (`flock` required, lock dir must be dir, slot files
  writable, flock rc!=1 is operational error), mode 0700, inherited lock fd, child
  process-group cleanup on INT/TERM/HUP, and exit-code preservation.
- `scripts/test-rustc-memory-guard.sh` has 9 tests (empty invocation, arg/exit
  preservation, max active 2, slot reacquire after termination, descendant reap,
  missing flock fail-closed, unusable lock dir fail-closed, Cargo config
  assertions, Windows override/build.ps1 assertions).

### CI

- `ci.yml` jobs: `build` (ubuntu/windows/macos-15 release build + smoke/version),
  `test` (ubuntu: guard, Lean/elan install + `lake --dir proofs build`, Kani
  0.68.0 install + smoke + extract + mutation checks, `cargo test --locked -- --test-threads=1`,
  wasm tests, remediation evals), `test-report` (windows/macos-15 release tests,
  report-only, `continue-on-error: true` step-level), `plugins`, `web-ui`,
  `scripts`, `staged-quality`.
- Actions are pinned by full SHA. Existing pins: checkout
  `3d3c42e5aac5ba805da76410c181273ba90b1` (v7.0.1), setup-node
  `949feb2413d6458794dcd2491c4babbbce0c15c1` (v7.1.0). No Rust/Lean/Kani cache.
- Cache action pins to use (verified): `Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0`
  (v2.9.3), `actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9` (v6.1.0).
- `rust-cache` caches `~/.cargo` and dependency target artifacts only (not
  workspace crates), keys by toolchain/OS/job/Cargo.lock/Cargo.toml/.cargo config
  (auto), sets `CARGO_INCREMENTAL=0` by default, and is subject to the 10 GiB
  repo cache limit. Windows/macOS clear `RUSTC_WRAPPER` before cargo.

## Design

### A. Persistent staged-quality Clippy cache

#### A1. Configuration and safety

`check-staged-quality.sh` gains:

- `NEUROSTRATA_STAGED_QUALITY_CACHE_DIR` — absolute or relative path override for
  the cache root. Relative paths are resolved against `$ROOT` before validation.
- `NEUROSTRATA_STAGED_QUALITY_NO_CACHE=1` — explicit escape hatch; uses the
  existing ephemeral temp checkout/target behavior.
- Default cache root: `${XDG_CACHE_HOME:-$HOME/.cache}/neurostrata/staged-quality`.

The script resolves the selected cache root to a canonical path when possible:

- `repo_real` = `cd "$ROOT" && pwd -P`.
- `cache_root_raw` = override or default.
- If the path exists, `cache_root_real` = `cd "$cache_root_raw" && pwd -P`; if it
  does not exist, resolve its nearest existing ancestor with `pwd -P` and append
  the leftover suffix lexically (no `mkdir` before validation).
- Reject/fallback when `cache_root_real == repo_real` or
  `cache_root_real` is under `repo_real/` (cache-inside-repo). Emit explicit
  warning to stderr naming the rejected path and "falling back to ephemeral
  staged-quality workspace".
- Reject/fallback when cache root cannot be created (`mkdir -p`) or is not
  writable. Emit explicit warning; never fail a correct commit because cache is
  unavailable.

`flock` is required only for the persistent-cache path. If `flock` is unavailable
(e.g. macOS default environment), emit an explicit notice to stderr and use the
existing ephemeral temp checkout/target behavior. No unsafe concurrent persistent
cache mode is added.

#### A2. Per-worktree key and layout

Per-worktree key source: `git rev-parse --absolute-git-dir` when supported,
otherwise `git rev-parse --git-dir` resolved to an absolute path (`cd "$git_dir" && pwd -P`).
The key is the SHA-256 hex digest of that canonical git-dir path:

```bash
cache_key_for_git_dir() {
    local git_dir="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        printf '%s' "$git_dir" | sha256sum | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        printf '%s' "$git_dir" | shasum -a 256 | awk '{print $1}'
    else
        # POSIX fallback; collision resistance is not security-critical here.
        printf '%s' "$git_dir" | cksum | awk '{print $1}'
    fi
}
```

Cache layout:

```text
$CACHE_ROOT/<git-dir-sha256>/
  lock      # flock target, mode-restricted by umask/dir context; never deleted
  tree/     # staged snapshot, recreated from exact index on every run
  target/   # persistent CARGO_TARGET_DIR for clippy dep/build artifacts
```

No cache state is written inside the repository/worktree.

#### A3. Execution flow

When staged files exist:

1. Create `STAGED_LIST` temp file as today.
2. Decide mode:
   - `ephemeral` when no-cache is set, cache rejected/unusable, or flock missing.
   - `cached` otherwise.
3. Always create ephemeral `tmpdir` for logs (`clippy-stderr.log`,
   `filter-stderr.log`) and preserve existing trap cleanup of `$STAGED_LIST` and
   `$tmpdir` only. The trap never removes the persistent cache directory.
4. For `ephemeral` mode, preserve current behavior exactly:
   - `CHECK_ROOT="$tmpdir/tree"`, `clippy_target_dir="$tmpdir/clippy-target"`.
5. For `cached` mode:
   - `CACHE_DIR="$CACHE_ROOT/$key"`
   - `mkdir -p "$CACHE_DIR"`
   - open lock fd on `"$CACHE_DIR/lock"` and `flock -x "$fd"` (blocking, exclusive).
     Hold until process exit (fd closes on exit). Contention is normal
     serialization, not an error.
   - `CHECK_ROOT="$CACHE_DIR/tree"`
   - `clippy_target_dir="$CACHE_DIR/target"`
   - `rm -rf "$CHECK_ROOT"` then `mkdir -p "$CHECK_ROOT"`
   - `mkdir -p "$clippy_target_dir"`
6. Materialize the exact staged index:
   `git checkout-index --all --prefix="$CHECK_ROOT/"` (same command/semantics).
   Because `tree/` is removed/recreated before checkout-index, deleted staged files
   cannot survive.
7. Run the same checks with the same args/exit-code rules:
   - rustfmt in `$CHECK_ROOT` with staged Rust files.
   - `CARGO_TARGET_DIR="$clippy_target_dir" cargo clippy --workspace --all-targets --locked --message-format=json`
     in `$CHECK_ROOT`, piped to
     `node "$CLIPPY_FILTER" --root "$CHECK_ROOT" --dep-info-root "$clippy_target_dir" --staged "${ClippyStaged[@]}"`.
   - Prettier/ESLint/Shellcheck/Bash checks against `$CHECK_ROOT` as today.
8. On any failure, exit nonzero as today; temp logs are cleaned by trap; persistent
   cache is left intact for inspection/reuse.

The stable `CHECK_ROOT`/`CARGO_TARGET_DIR` paths are required so Cargo dep-info
references remain valid across warm runs. Workspace crates may recompile when the
recreated snapshot changes; the measured win comes from persistent dependency/native
build-script artifacts.

#### A4. Concurrency and corruption safety

- Same-worktree concurrent invocations: serialized by exclusive flock on
  `$CACHE_DIR/lock`; no partial/stale snapshot is visible to cargo.
- Different worktrees: different git-dir hashes => different cache dirs => may run
  in parallel; global rustc semaphore (`scripts/rustc-memory-guard.sh`) still caps
  live rustc processes.
- Cache is never deleted by trap on failure/signal; lock fd release is handled by
  process exit/kernel.

#### A5. Observability / fallback

Warnings/notices are explicit and actionable:

- cache-inside-repo rejection: names path + fallback.
- unusable cache root: names path + syscall/context + fallback.
- no flock: states persistent cache disabled for this run, ephemeral fallback used.
- no-cache env: no warning required (explicit operator choice).

No new noisy output on the happy cached path.

### B. Configurable rustc slots

#### B1. Configuration

`scripts/rustc-memory-guard.sh` keeps default 2 and adds:

- `NEUROSTRATA_RUSTC_SLOTS` — positive integer slot count.
- Accepted range: `1..=16` (upper bound prevents accidental fork storms /
  fd/path mistakes; still large enough for big hosts).
- Default when unset: `2`.
- Validation is fail-closed before invoking the compiler:
  - empty/whitespace-only value when explicitly set => error.
  - non-decimal-integer value => error.
  - `0` or `>16` => error.
  - error message names the variable, the invalid value, and the accepted range.

The lock dir remains `NEUROSTRATA_RUSTC_LOCK_DIR` default
`/var/tmp/neurostrata-rustc-$UID`, mode 0700, fail-closed.

#### B2. Dynamic slots

Replace hardcoded `SLOT1`/`SLOT2` with dynamic paths `"$NEUROSTRATA_RUSTC_LOCK_DIR/slot-$i"`
for `i=1..N`.

Acquisition loop:

```bash
while true; do
    i=1
    while [ "$i" -le "$SLOTS" ]; do
        slot="$NEUROSTRATA_RUSTC_LOCK_DIR/slot-$i"
        if exec {fd}>"$slot"; then
            flock -n "$fd" && { SLOT_FD=$fd; break 2; }
            rc=$?
            exec {fd}>&- 2>/dev/null || true
            [ "$rc" -eq 1 ] || die "flock failed on $slot (exit $rc); failing closed" 1
        else
            die "cannot open slot file $slot; failing closed" 1
        fi
        i=$((i + 1))
    done
    sleep 0.1
done
```

Preserved invariants: no compiler command => exit 1; flock required; lock dir must
be a directory; mode 0700; slot files created/writable; flock rc!=1 is operational
error; inherited lock fd held for compiler lifetime; SIGINT/TERM/HUP kill the
compiler process group, reap descendants, release slot, exit 128; wrapper exits
with child exit code.

No slot files are pre-created in a separate loop except the on-demand open during
acquisition (current script pre-creates both; implementation may keep an explicit
preflight create/write check for every slot or rely on open-time checks — either is
acceptable if fail-closed behavior is identical).

#### B3. Cargo jobs relationship

Docs must explain that `CARGO_BUILD_JOBS` overrides Cargo `build.jobs` and can widen
C++/build-script parallelism while the wrapper still caps live `rustc` processes.
The default remains `jobs=2` and wrapper slots=2; raising either increases memory
pressure and must be treated as an operator-local measured choice.

### C. CI caching (`.github/workflows/ci.yml` only)

#### C1. Rust dependency cache

Add `Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0` (v2.9.3, pinned
SHA) to jobs `build`, `test`, and `test-report`.

Placement:

- `build`: after "Disable Rustc wrapper on Windows and macOS..." and before
  "Guard include_str targets" / "Build". This keeps wrapper-clearing before cargo
  and allows cache restore before compilation.
- `test`: after "Guard include_str targets" and before "Install Lean 4 toolchain".
  (Cache does not need Lean; placing before Lean keeps Rust deps ready for later
  cargo steps; placement before any cargo invocation is the invariant.)
- `test-report`: after "Guard include_str targets" and before "Test (report-only)".

Configuration:

- Use defaults (`cache-targets: true`, default `shared-key` = job). No
  `cache-all-crates` unless justified; default dependency-only behavior is desired.
- Set explicit `workspaces` only if needed; default workspace is root.
- Do not set `save-if: false` except where policy requires; accept that fork PRs
  may restore read-only caches but not save (GitHub cache isolation).
- Do not add `continue-on-error`.
- The action's automatic key already includes toolchain/OS/job and relevant Cargo
  manifests/config; no manual key that defeats invalidation.

Linux keeps the existing wrapper/cap semantics (`jobs=2`, wrapper active). Windows
and macOS keep `RUSTC_WRAPPER=` cleared by the existing step before cargo;
rust-cache must not re-enable the wrapper.

#### C2. Lean/Kani caches (test job)

Add `actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9` (v6.1.0) steps in
`test`:

1. **Lean toolchain cache** (`~/.elan`)

   - `id: cache-elan`
   - `path: ~/.elan`
   - `key: ${{ runner.os }}-elan-${{ hashFiles('proofs/lean-toolchain') }}`
   - before "Install Lean 4 toolchain (elan)".

2. **Lean build cache** (`proofs/.lake`)

   - `path: proofs/.lake`
   - `key: ${{ runner.os }}-lake-${{ hashFiles('proofs/lean-toolchain', 'proofs/lakefile.lean', 'proofs/lake-manifest.json', 'proofs/**/*.lean') }}`
   - `restore-keys: ${{ runner.os }}-lake-${{ hashFiles('proofs/lean-toolchain', 'proofs/lakefile.lean', 'proofs/lake-manifest.json') }}-`
   - before "Install Lean 4 toolchain (elan)". The full key includes proof sources
     to avoid restoring stale proof build outputs; restore-key is a prefix fallback
     only for same manifest/toolchain shape and still requires a passing `lake build`.

3. **Kani cache** (`~/.kani`, `~/.cargo/bin/kani`)
   - `path: |
     ~/.kani
     ~/.cargo/bin/kani
   - `key: ${{ runner.os }}-kani-0.68.0-${{ hashFiles('proofs/scripts/extract-aeneas.sh', 'scripts/kani-mutation-check.sh') }}`
   - before "Install and run Kani Rust Verifier (formal_kernel.rs)".
   - Do not cache `~/.rustup` wholesale. The existing install step keeps installing
     the Kani rustup toolchain component as today; cache saves download/extract of
     the Kani bundle and wrapper script.

The install commands remain unchanged and must remain idempotent under cache hits
(`rm -rf "$HOME/.kani/kani-${KANI_VER}"` remains; cache restore happens before
this step so the step still owns correctness).

#### C3. Invalidation / limits

- Rust cache invalidates via rust-cache's built-in key inputs (Cargo.lock,
  Cargo.toml manifests, toolchain, target, env vars, `.cargo/config.toml`).
- Lean invalidates on toolchain/manifest/proof-source hash.
- Kani invalidates on pinned version or verification-script hash.
- GitHub Actions cache limit is 10 GiB per repo; eviction is LRU. Docs must state
  this.

## D. Docs (`docs/features-api/ops/building.md`)

Update the Building doc:

- Replace "Timings ... every run cold — nothing is cached between them" with
  accurate behavior: CI uses pinned `rust-cache` for Rust dependency artifacts in
  `build`/`test`/`test-report` and pinned `actions/cache` for Lean/Kani inputs in
  `test`; caches are best-effort, key-invalidated, and subject to GitHub's 10 GiB
  cache eviction. Keep the timing sentence as observed cold-run context or label it
  "cold-run" explicitly.
- Add staged-quality cache subsection: default path, `NEUROSTRATA_STAGED_QUALITY_CACHE_DIR`,
  `NEUROSTRATA_STAGED_QUALITY_NO_CACHE=1`, per-worktree key, fallback behavior,
  and cleanup command (`rm -rf "${XDG_CACHE_HOME:-$HOME/.cache}/neurostrata/staged-quality"`).
- Add `NEUROSTRATA_RUSTC_SLOTS` docs next to existing wrapper section: default 2,
  accepted range, fail-closed validation, memory risk, and that `CARGO_BUILD_JOBS`
  can be raised independently for C++/build-script parallelism while rustc remains
  slot-capped.
- Note Docker workflow already uses named `/target` and `/cargo` volumes and that
  cargo-chef/BuildKit layer caching is not applicable to the bind-mounted source
  workflow.

## Rejected approaches

| Approach                                        | Reason                                                                                                                |
| ----------------------------------------------- | --------------------------------------------------------------------------------------------------------------------- |
| `sccache`                                       | New external dependency/service/install surface; not needed for first win.                                            |
| Docker cargo-chef / BuildKit cache mounts       | Dockerfile.build is a runtime toolchain image; source is bind-mounted and named volumes already persist target/cargo. |
| Change TLS/OpenSSL/linker/profiles/features     | Behavior/security/perf-tuning risk outside scope; no evidence needed.                                                 |
| Change default jobs/slots                       | Measured OOM-safety invariant; default remains 2.                                                                     |
| Split crates / workspace restructuring          | Large architecture change for a build-speed task; out of scope.                                                       |
| Cache workspace crates in CI via rust-cache     | `rust-cache` intentionally excludes workspace crates; caching them is stale-risky.                                    |
| Share one staged-quality cache across worktrees | Unsafe cross-worktree contamination/races; per-git-dir key is required.                                               |
| Unsafe persistent cache without flock           | Would risk corrupt/partial snapshot under concurrent hooks.                                                           |

## Security / safety invariants

- No weakening of clippy/rustfmt/prettier/eslint/shellcheck checks, exit codes, or
  staged-vs-worktree semantics.
- No writes inside the repository or Git index by the staged-quality path.
- No persistent cache deletion on failure.
- Cache-inside-repo is refused.
- Default rustc slot cap remains 2; invalid slot config fails closed.
- CI action pins remain full commit SHAs.

## Acceptance criteria

- A warm staged-quality run on the same worktree reuses stable cache `tree/` and
  `target/` paths and avoids cold dependency rebuilds (proved by tests/logs).
- Exact staged content is checked (including partial-stage and staged deletion).
- Concurrent same-worktree runs serialize safely; different worktrees do not share
  a cache key.
- No project/index writes and no temp-log leakage.
- `NEUROSTRATA_RUSTC_SLOTS` default/override/fail-closed behavior is tested.
- `ci.yml` contains pinned rust-cache in all five Rust jobs (build, test-shards,
  capability-ledger, remediation-evals, test-report) and pinned Lean caches in
  test-shards and formal (Kani cache in formal); YAML valid; existing gates
  unchanged.
- `docs/features-api/ops/building.md` matches behavior.
- `bash -n`/shellcheck pass for touched scripts; staged-quality and rustc guard
  test suites pass; real pre-commit hook commit passes without `--no-verify`.
