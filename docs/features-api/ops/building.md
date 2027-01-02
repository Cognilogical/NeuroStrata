# Building neurostrata-mcp

cargo builds this, but not on its own: `lbug` (LadybugDB) compiles a C++ graph
engine from vendored source, so a build also needs CMake and a C++20 toolchain.
Both surface minutes in, as errors naming neither cargo nor NeuroStrata.

That is what the scripts in `scripts/` are for. They locate the toolchain, check
the versions this build is sensitive to, and hand off to cargo. They install
nothing.

| Route                        | Command                                                      |
| ---------------------------- | ------------------------------------------------------------ |
| Linux / macOS                | `scripts/build.sh`                                           |
| Windows                      | `powershell -ExecutionPolicy Bypass -File scripts\build.ps1` |
| Container, no host toolchain | see [Dockerfile.build](../../../Dockerfile.build)            |

`--check` / `-CheckOnly` reports the resolved toolchain and builds nothing.
Output lands in `target/release/` (`.exe` on Windows).

## Fast linking on Linux

`.cargo/config.toml` sets `rustflags = ["-C", "link-arg=-fuse-ld=lld"]` for the
`x86_64-unknown-linux-gnu` target, so Linux dev/test links use lld instead of
the system default linker. This is a rustflags-only setting: the repo installs
no linker — the host still needs `ld.lld` available for the flag to take
effect. The setting is scoped to that single target, so Windows and macOS
builds are unaffected; remove or override the file if the environment's lld
is unavailable.

## Bounded compiler concurrency

On Unix, `.cargo/config.toml` sets `build.jobs = 2` and points
`build.rustc-wrapper` at `scripts/rustc-memory-guard.sh`. The wrapper serializes
rustc invocations behind a file-lock semaphore under
`/var/tmp/neurostrata-rustc-$UID`; `NEUROSTRATA_RUSTC_LOCK_DIR` overrides that
lock directory. The default is 2 slots, which is the measured OOM-safety bound.
Concurrent `cargo build` and `cargo test` runs across worktrees therefore never
exceed the configured number of rustc processes at once. The wrapper locks with
the `flock` command. On a host without `flock`, such as macOS, the wrapper takes the
same lock through `python3` instead. A host with neither fails closed rather than
running an unbounded compiler. The cap covers one host; do not rely on a shared
lock directory to extend it to a VM or another machine.

`NEUROSTRATA_RUSTC_SLOTS` overrides the slot count (default `2`, accepted integer
`1..=16`). The value is validated fail-closed before invoking the compiler and
before touching the lock directory: an explicitly set empty, non-integer, `0`,
or `>16` value exits nonzero with a diagnostic naming the variable, the invalid
value, and the accepted range.

Raising the slot cap increases peak memory and OOM risk. `CARGO_BUILD_JOBS` can
be raised independently to parallelize C++/build-script work while the wrapper
still caps live `rustc` processes; raising either value increases peak memory
and OOM risk. Example for a larger host:

```bash
NEUROSTRATA_RUSTC_SLOTS=4 CARGO_BUILD_JOBS=8 cargo build --release --locked
```

The wrapper creates a missing lock directory. It fails closed when both `flock`
and `python3` are unavailable, when an existing path is not a directory, or when
the slot files cannot be opened and locked, so an unusable lock location stops
the build rather than spawning unbounded compilers. Slot files persist so lock
state is not a build artifact.

Adding the wrapper changes Cargo's artifact fingerprints, so the first build
after rollout may recompile dependencies; normal incremental behavior resumes
afterward.

`CARGO_TARGET_DIR` keeps its full authority: an explicit target-directory
override wins over the repo default for every invocation, unchanged by the
wrapper or the job bound. The wrapper only gates compiler execution; where
cargo places build outputs is still decided by cargo's normal target-dir
resolution.

On macOS, a direct `cargo build` or `cargo test` uses the wrapper like Linux does;
nothing needs to be set. If an earlier version of this guide had you export an
empty `RUSTC_WRAPPER`, unset it, because the empty value disables the wrapper and
drops the cap. `scripts/build.sh` still clears the wrapper on macOS, so builds
through that script are bounded only by `jobs = 2`.

Windows cannot run the Bash wrapper. PR/push CI (`ci.yml`) builds Linux and
Windows, while `release.yml` builds all 4 targets including macOS arm64 and
runs the gating `neurostrata-mcp` binary test suite on `macos-15` after
clearing `RUSTC_WRAPPER`, uploading `test-receipt-macos.txt` as proof. The
CI jobs clear `RUSTC_WRAPPER` to an empty value on Windows and macOS, which
overrides the config wrapper and disables it; `jobs = 2` still applies.
`scripts/build.ps1` passes
`--config "build.rustc-wrapper=''"` to Cargo instead, because assigning `''` to
`$env:RUSTC_WRAPPER` deletes the variable in Windows PowerShell 5.1 and Cargo
then runs the config wrapper. Direct Cargo users on Windows must disable the
wrapper too. In PowerShell, remove any inherited `RUSTC_WRAPPER` and
`CARGO_BUILD_RUSTC_WRAPPER` (they outrank `--config`) and pass the override on
each call:

```powershell
Remove-Item Env:RUSTC_WRAPPER, Env:CARGO_BUILD_RUSTC_WRAPPER -ErrorAction SilentlyContinue
cargo --config "build.rustc-wrapper=''" build --release
```

## Staged-quality cache

`scripts/check-staged-quality.sh` is the pre-commit/staged quality gate. It
materializes the exact staged index into a disposable tree and runs
format/lint/clippy checks against that snapshot, never writing project files or
the Git index.

On Linux hosts with `flock`, Clippy uses a persistent per-worktree cache:

- Cache root: `${XDG_CACHE_HOME:-$HOME/.cache}/neurostrata/staged-quality/<git-dir-hash>/`
  (`<git-dir-hash>` is SHA-256 of the canonical worktree git dir).
- `tree/` is recreated from the staged index on every run (exact staged content,
  including partial staging and staged deletions).
- `target/` is reused as `CARGO_TARGET_DIR` for Clippy dependency/build-script
  artifacts. Logs stay in an ephemeral temp directory and are cleaned by the
  script's trap; the persistent cache is never deleted on failure.
- Same-worktree concurrent runs are serialized by an exclusive `flock` on
  `lock`; different worktrees use different cache dirs.

Environment:

- `NEUROSTRATA_STAGED_QUALITY_CACHE_DIR` — absolute or `$ROOT`-relative cache
  root override.
- `NEUROSTRATA_STAGED_QUALITY_NO_CACHE=1` — force the ephemeral temp-workspace
  behavior.

Safety/fallback: a cache root inside the repository is rejected before any cache
directory is created. Missing `flock`, an unusable/unwritable cache root, or an
unopenable lock falls back to the existing ephemeral workspace with an explicit
warning (no-cache mode is silent by design). The script never fails a correct
commit because the cache is unavailable.

Cleanup:

```bash
rm -rf "${XDG_CACHE_HOME:-$HOME/.cache}/neurostrata/staged-quality"
```

## Docker runtime volumes

`Dockerfile.build` is a runtime toolchain image; source is bind-mounted at build
time and the named `/target` and `/cargo` volumes already persist build outputs.
Cargo-chef/BuildKit layer caching does not apply to that runtime workflow.

---

## What a build needs

**CMake 3.15 or newer**, the highest `cmake_minimum_required` in the vendored
tree. CMake 4 works: the one sub-3.5 declaration is in a re2 branch guarded by
`BUILD_SHARED_LIBS`, which is off here, so it is never evaluated. Built against
4.3.1 with MSVC and 4.4.0 with Clang, both with no policy override.

**A C++20 standard library with `<format>`.** `common/assert.h` includes it.
This is a toolset-version floor rather than a language-level one — the compilers
below all accept `-std=c++20`:

|       | works                                  | fails                                                 |
| ----- | -------------------------------------- | ----------------------------------------------------- |
| GCC   | 13+                                    | 12 — `fatal error: format: No such file or directory` |
| MSVC  | 14.40+                                 | 14.37 — `C1001` internal compiler error ~848 files in |
| Clang | Apple clang on macOS 15, arm64 and x64 | —                                                     |

`build.sh` compiles a probe instead of parsing `--version`, since the gap is in
the standard library rather than the compiler. The MSVC failure is a front-end
ICE in `PackExpander.cpp`, so a lower optimisation level does not avoid it.

**A generator.** Make or Ninja on Linux and macOS; on Windows, Ninja
specifically — see the quirks below.

**perl and pkg-config, on Linux only.** `openssl` is vendored there and its
`Configure` is perl. `Cargo.toml` gates the dependency out on Windows and Apple
targets, which have a system TLS stack.

Rust itself is often installed but off `PATH`, so both scripts check
`CARGO_HOME` and `~/.cargo/bin` before reporting cargo missing.
`NEUROSTRATA_CMAKE` and `NEUROSTRATA_NINJA` replace discovery for a tool and are
authoritative: an unusable one is an error rather than a fallback.

---

## Toolchain versions

Tested here:

| Component | Good                                | Bad   |
| --------- | ----------------------------------- | ----- |
| Rust      | 1.98.0                              | —     |
| CMake     | 3.28.3, 3.31.12, 4.3.1, 4.4.0       | —     |
| GCC       | 13.3, 14                            | 12.4  |
| MSVC      | 14.44.35207, 14.51.36231            | 14.37 |
| Ninja     | 1.11.1, 1.13.2                      | —     |
| Clang     | Apple clang, macOS 15 arm64 and x64 | —     |

The Good column is what CI builds on every push and pull request. The `ci.yml`
`build` matrix runs 2 runners (`ubuntu-latest` and `windows-latest`); macOS
arm64 is built in `release.yml` only. The Bad column comes from local machines
— CI has never been handed a GCC 12 or an MSVC 14.37 to fail on.

The container route needs none of this on the host: `Dockerfile.build` pins
Debian trixie (GCC 14, CMake 3.31) and proves `<format>` at image build time. If
a container build dies with `unexpected EOF`, that is usually the VM running out
of memory; the file's header covers that and the named-volume setup.

---

## CI

| Workflow      | Trigger        | Publishes                                                                                                                                                                                                                                                                                |
| ------------- | -------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ci.yml`      | push, PR       | nothing — a `--release --locked` build on Linux and Windows (`ubuntu-latest`, `windows-latest`), plus a version assertion                                                                                                                                                                |
| `nightly.yml` | cron, dispatch | linux + windows amd64 → the `nightly` tag, prerelease (Linux built on `ubuntu-24.04`)                                                                                                                                                                                                    |
| `release.yml` | `v*` tags      | all four targets → that tag (linux amd64 + linux arm64, darwin arm64, windows amd64); Linux amd64 built on `ubuntu-24.04`, arm64 on `ubuntu-24.04-arm`; there is no macOS x64 target (`ort` rc.13, pinned by `fastembed >= 5`, ships no prebuilt ONNX Runtime for `x86_64-apple-darwin`) |

Both publishing workflows attach `SHA256SUMS`, and they target separate tags;
the nightly archives also carry `nightly` in their filenames. Each archive and
`SHA256SUMS` also carries a GitHub build-provenance attestation (ns-750).

Published Linux binaries are built on Ubuntu 24.04 and target Ubuntu 24.04,
Debian 13, and Rocky Linux 10: the ELF requirement ceiling is glibc 2.39
(lowest of the three; Debian 13 ships 2.41), GLIBCXX 3.4.31, and CXXABI 1.3.15.
Linux build jobs run `scripts/check-linux-elf-floor.py` and load-test the
binary with podman in `docker.io/library/ubuntu:24.04`,
`docker.io/library/debian:13`, and `docker.io/rockylinux/rockylinux:10`.
Ubuntu 22.04, Debian 12, and Rocky Linux 9 are not supported by these builds
(follow-up: neurostrata-fbv3). The v1.19.1 and v1.20.0 `linux-amd64` archives predate this floor
and do not load on Ubuntu 24.04; their arm64 archives do.

The checker refuses a `GLIBC_*`, `GLIBCXX_*` or `CXXABI_*` name that has no version number, such as
`GLIBC_ABI_DT_RELR` (`FAIL: ... unrecognised non-numeric version name`). If a build legitimately
needs one, confirm that all three supported images provide it, add the exact name to
`NON_NUMERIC_ALLOWLIST` in `scripts/check-linux-elf-floor.py`, and add a test for it.

To rebuild a published tag, dispatch `release.yml` with `tag` set, from `main` or from that same tag.
A dispatch from any other branch or tag builds and checks but does not publish. A dispatch from the
tag, or re-running its old run, uses the workflow file stored in that tag. Tags up to and including
`v1.20.0` predate the library floor: rebuild them only from `main`, and never re-run their old runs,
which would upload `linux-amd64` binaries that need glibc 2.43 again.

Verify a downloaded release archive (and the checksum file) against the workflow
identity that built it (ns-750):

```sh
# Verify release archive provenance
gh attestation verify neurostrata-mcp-linux-amd64.tar.gz \
  --repo Cognilogical/NeuroStrata \
  --signer-workflow Cognilogical/NeuroStrata/.github/workflows/release.yml

# Verify SHA256SUMS provenance
gh attestation verify SHA256SUMS \
  --repo Cognilogical/NeuroStrata \
  --signer-workflow Cognilogical/NeuroStrata/.github/workflows/release.yml

# Verify archive checksums (Linux)
sha256sum -c SHA256SUMS
# Verify archive checksums (macOS; stock macOS ships shasum, not sha256sum)
shasum -a 256 -c SHA256SUMS
```

For nightly assets, use the nightly signer workflow for both the archive and
`SHA256SUMS` (ns-750):

```sh
gh attestation verify neurostrata-mcp-nightly-linux-amd64.tar.gz \
  --repo Cognilogical/NeuroStrata \
  --signer-workflow Cognilogical/NeuroStrata/.github/workflows/nightly.yml

gh attestation verify SHA256SUMS \
  --repo Cognilogical/NeuroStrata \
  --signer-workflow Cognilogical/NeuroStrata/.github/workflows/nightly.yml
```

Expected signing identity: GitHub Actions build provenance for
`Cognilogical/NeuroStrata`, signed by
`Cognilogical/NeuroStrata/.github/workflows/release.yml` (versioned `v*` releases) or
`Cognilogical/NeuroStrata/.github/workflows/nightly.yml` (the rolling `nightly` prerelease) (ns-750).
A release whose attestation step fails does not publish (ns-750).

Cross-compilation is impractical for releases — vendored OpenSSL, `cxx-build`,
and ONNX via `fastembed` — so each target builds on its own native runner.

CI pins `Swatinem/rust-cache` (Rust dependency artifacts, not workspace crates)
across 6 jobs: `build`, `build-tests`, `capability-ledger`,
`capability-ledger-mutate`, `remediation-evals`, and `test-report`. The jobs
share `release` (`${{ matrix.os }}-release`) and `linux-test` keys and save
caches on `main` only (`build` and `build-tests`; the other 4 set
`save-if: false`). CI pins
`actions/cache` across 3 jobs (6 steps): `~/.elan` and `proofs/.lake` in
`lean-parity` (2) and `formal` (2), Kani install artifacts in `formal` (1), and
the PR-only staged-quality Clippy target (`~/.cache/neurostrata/staged-quality`)
plus Cargo registry/git caches in `staged-production` (1). The Kani step reuses
restored install artifacts when the driver/toolchain-version/wrapper are valid
for the pinned version and only downloads/extracts on cache miss or invalid
artifacts; it still ensures the pinned Kani Rust toolchain/component is present
and runs the smoke/extract checks. Cache keys are scoped to
toolchain/lockfile/proof inputs; caches are subject to GitHub Actions' 10 GiB
per-repository cache eviction (least-recently-used).

Observed cold-run timings on GitHub-hosted runners (no cache hit): Linux
~18-24 min, Windows ~61 min, and macOS arm64 ~20 min. In `ci.yml`, the 2 build
runners (Linux and Windows) run concurrently, so a full CI build cycle is
bounded by Windows. `release.yml` builds 4 targets (Linux amd64, Linux arm64,
macOS arm64, Windows amd64), including macOS arm64 at ~20 min. Warm-cache runs
should be materially faster, but cold timings remain the reference for cache
misses and eviction.

---

## Installing it

`cargo build` leaves the binary in `target/release/`. To put it on `PATH`, where
an MCP client will find it:

```
cargo install --path . --force --locked
```

**All three flags matter.**

`--locked` is the important one. Without it `cargo install` ignores `Cargo.lock`
and re-resolves dependencies, which picks up whatever newer `lbug` has been
published -- installing a release newer than the 0.24.1 the lockfile pins. That
silently swaps the storage engine underneath an existing database. The pin is
deliberate: WAL behaviour is governed by `strict_wal_verification()` in
`src/store/ladybug.rs`, which refuses an unauthenticated WAL by default
(`NEUROSTRATA_STRICT_WAL=1`) and only falls back to the unverified recovery
open (`unverified_config()`) when the operator explicitly opts out, and the
engine version that behaviour was measured against is the one in the lockfile.

`--force` is needed because the binary already exists after the first install;
without it cargo stops with "binary `neurostrata-mcp.exe` already exists".

Installing also needs the C++ toolchain on `PATH`, exactly as a build does. A
bare `cargo install` outside a Developer Command Prompt fails inside the `lbug`
build script with:

```
CMake Error: CMake was unable to find a build program corresponding to "Ninja".
CMAKE_MAKE_PROGRAM is not set.
```

On Windows, run it from a Developer PowerShell, or import the environment the
way `scripts/build.ps1` does before calling cargo.

**Stop the daemon first.** The running daemon _is_ the binary being replaced, so
the install fails with `Access is denied. (os error 5)` while it is up -- and
that error arrives after a successful compile, which makes it look like a build
failure rather than a lock. `neurostrata-mcp shutdown` stops it and checkpoints;
never kill it -- writes that only reached the WAL are discarded if the process
dies before a checkpoint. Any stdio proxy started by an MCP client
holds the installed binary too, and has to stop for the same reason.

### Choosing the embedding model at setup

On a fresh install, while the store is still empty, the first interactive
command offers a one-time choice of embedding model. Daemon and serving
processes never prompt: when the built-in default configuration is first
materialized they only record that a choice is pending, and the next
interactive command surfaces it. The offer presents the top three candidates
in the table below. Keeping the built-in default, `NomicEmbedTextV15`, is one
of the outcomes: explicitly declining the offer — or never being asked —
leaves the default in place, and a declined install is not asked again. (An
answer that is neither a pick nor a decline leaves the choice pending for the
next interactive command.)

The pick is recorded in `embedders.json` in the configuration directory, as
the first entry, followed by the built-in default entry. The choice is
one-way once data exists. The offer renders this warning verbatim:

> This choice is permanent for this database: the store refuses any other model once data exists. Changing later requires a new database.

| Model                    | Dimensions | Context limit |                ONNX file size |
| :----------------------- | ---------: | ------------: | ----------------------------: |
| `NomicEmbedTextV15Q`     |        768 |  8,192 tokens | 137,296,292 bytes (130.9 MiB) |
| `BGESmallENV15Q`         |        384 |    512 tokens |   66,465,124 bytes (63.4 MiB) |
| `SnowflakeArcticEmbedMQ` |        768 |    512 tokens | 110,084,023 bytes (105.0 MiB) |
| `BGESmallENV15`          |        384 |    512 tokens | 133,093,490 bytes (126.9 MiB) |
| `BGEBaseENV15Q`          |        768 |    512 tokens | 217,824,172 bytes (207.7 MiB) |

`NomicEmbedTextV15Q` is the standard default's model, int8-quantized, with
dimensions and context unchanged; `BGESmallENV15Q` is the smallest download.
For every 512-token candidate the offer also renders this warning verbatim:

> This model's context is 512 tokens. About 6% of the items in a measured reference store exceed that and would be embedded truncated — silently, and permanently for those items.

The precise figure behind that "about 6%" is 6.08% (18 of 296) of the
reference store's memories exceeding 512 tokens.

#### Measured example figures

Measured on a 7.9 GiB CPU-only VM against a ~1,400-memory store, 2026-11, on a development build; your figures will differ. These are example figures
from one machine, not a ranking of the candidates.

- **Resident memory:** after a batch, `NomicEmbedTextV15Q` ran at 330/332 MiB
  against the FP32 default's 947/938 MiB — a measured saving of 606 MiB (the
  smaller of two paired deltas, 617 MiB and 606 MiB).
- **Embedding drift (60 texts):** FP32-to-quantized mean cosine
  0.948 for `NomicEmbedTextV15Q`; top-5 overlap against FP32 was 0.873 for
  `NomicEmbedTextV15Q` and 0.667 for `BGESmallENV15Q`.
- **Recall (30 blind-judged queries):** FP32 22/30,
  `NomicEmbedTextV15Q` 23/30. The one-query difference sits well inside the
  ±0.214 noise band, so it is not evidence that either model recalls better.
- **Not measured:** `SnowflakeArcticEmbedMQ` — resident memory and recall
  were not measured. `BGESmallENV15Q` — resident memory was not measured.
  `BGESmallENV15` and `BGEBaseENV15Q` — neither resident memory nor quality
  was measured.

#### How the configured model is resolved

Resolution is unchanged by the setup choice; it is stated here because it is
what makes the choice durable. Each process resolves its model in this order:

1. `NEUROSTRATA_MODEL`, when it names an entry in the acceptable-embedder
   list (case-insensitively). A value that names no acceptable entry is
   ignored and resolution falls through — it is not an error.
2. The first entry of `embedders.json` — the user-edited file, in which a
   setup pick is written first.
3. The built-in default (`NomicEmbedTextV15`) — used when the file is absent
   or an empty list, and as the in-memory fallback when the file cannot be
   parsed.

#### Idle unload (develop branch only)

`NEUROSTRATA_EMBEDDER_IDLE_UNLOAD_SECS` is a capability of the develop
branch; it is not a feature of this build, and setting it here has no effect.
On the develop branch it unloads the embedder session after that many seconds
idle; the session is dropped and reloaded on the next embedding access rather
than by a timer while the daemon sits idle. Unset or `0` means off. To use it
there, the variable must be set in the environment of the path that starts
the daemon — setting it in a client shell afterwards changes nothing — and a
running daemon's setting can be checked by inspecting the daemon process's
environment (on Linux, its `/proc/<pid>/environ`). Honestly: measured in
2026-11 on a development build, in the same measurement series as the figures
above, it released no resident memory while idle — drops of 0 MiB and −1 MiB
across two idle windows — and resident memory grew across reload cycles
(921 MiB loaded, 1,637 MiB after the first reload, 2,263 MiB after the
second).

#### If `embedders.json` is corrupted

If `embedders.json` is corrupted or otherwise unparseable, the loader falls
back to the built-in default in memory without overwriting the file. If that
default's identity differs from the model the store recorded, a store with
recorded data then refuses to open under the different model identity. The
store itself is undamaged. To recover: restore `embedders.json` with the store's recorded model as the first entry (an entry carrying `model_name` and
`dimensions`, plus its `model_sha256` pin if the entry was setup-written),
then start again. Backups and restores preserve the store's recorded model
identity, so a restored store opens under the same model it was backed up
with.

---

## Moving Worktrees to Disk

OpenCode's `worktree.directory` setting controls where **new** worktrees are
created. Setting it to a disk-backed directory such as
`/var/tmp/<agent>-worktrees` keeps new build artifacts on disk instead of the
`/tmp` tmpfs. Existing worktrees remain registered at their current paths;
changing this setting does not move or delete them.

The setting lives in the per-user config `~/.config/opencode/opencode.json`,
which is not tracked in the repository, so each host must apply it once by
adding the key and restarting OpenCode:

```json
{
  "worktree": { "directory": "/var/tmp/<agent>-worktrees" }
}
```

A host that has not applied this keeps creating worktrees at OpenCode's
default location and gets no disk-backed placement.

Before reclaiming space in an existing worktree, confirm that its session and
processes are idle, record the source checkout status, and remove only its
generated `target` directory. Never remove the source checkout to reclaim
build space.

## Windows quirks

None of this affects a Linux or macOS build.

**Nothing is on `PATH`.** Visual Studio keeps `cl.exe`, CMake and Ninja inside
its own tree, so none of them resolve on an ordinary shell even with the full
C++ workload installed — a Developer Command Prompt is a different environment.
`build.ps1` imports what `vcvars64.bat` produces rather than assembling `PATH`
itself, since `cl.exe` also needs `INCLUDE`, `LIB` and `LIBPATH`.

**CMake comes from Visual Studio.** VS 2026 bundles 4.3.1, and `vcvars64.bat`
puts it on `PATH`, so that is normally the one used — it builds this fine. For
a VS install without the CMake component, `build.ps1` also looks in
`%USERPROFILE%\.local\tools\`, where an extracted zip needs no admin rights and
no `PATH` change. `NEUROSTRATA_CMAKE` overrides both.

**Ninja is required rather than optional**, because the `cmake` crate selects
that generator here. Without it, configuration fails with `CMake was unable to
find a build program corresponding to "Ninja"`. Visual Studio bundles one.

**`build.ps1` defines `NOMINMAX`.** lbug 0.24.1's `lbug_rs.cpp` calls
`numeric_limits<uint64_t>::max()`, which the `max` macro from `windows.h` breaks
(`C2589`). The script adds `-DNOMINMAX` to `CXXFLAGS` for the build, keeps any
flags already set, and restores the variable afterwards. The workflows set the
same flag. If you call cargo directly, add `-DNOMINMAX` to `CXXFLAGS` yourself and
keep any flags it already has.

**zstd must match lbug's bundled copy.** The static `lbug.lib` carries its own
zstd (1.5.7 in lbug 0.24.1), and `zstd-sys` (under the `zstd` crate that tantivy
and `src/compression` use) builds another. MSVC keeps the first definition of
each duplicated `ZSTD_` symbol (`warning LNK4006`) and takes the rest from
`zstd-sys`, so different releases end up mixed in one binary. `Cargo.lock` pins
`zstd`, `zstd-safe` and `zstd-sys` to the releases that build lbug's zstd.

The engine lbug links is the prebuilt archive `LBUG_VERSION` names (unset, lbug
downloads the newest release), and its zstd is the one that counts. So
`.cargo/config.toml` sets `LBUG_VERSION` for every cargo build, local or CI,
with `force = true`, to the lbug release in `Cargo.lock`. Move it with the lbug
crate. Cargo reads that file from the directory it runs in and its parents, so
run cargo from inside the checkout: `--manifest-path` from elsewhere skips it,
and lbug fetches the newest engine. A higher-priority Cargo config (such as a
`--config` table on the command line) can still override it; a `--config
env.LBUG_VERSION="..."` string conflicts with it. A build without `--locked`
can resolve a newer lbug than the pin; CI's `--locked` builds
and the check below keep the two equal.

CI runs `scripts/check-zstd-match.py`, which fails when lbug's zstd and
`zstd-sys`'s differ or when the config pin names another lbug than `Cargo.lock`.
Because the config is the one place the engine is chosen, it also fails when a
workflow, `scripts/build.sh` or `scripts/build.ps1` names `LBUG_VERSION` at all,
or any of `LBUG_PRECOMPILED_RUN_ID`, `LBUG_LIBRARY_DIR`, `LBUG_SOURCE_DIR` and
`LBUG_GITHUB_REPOSITORY`, which pick another archive or source tree (in any
case, comments included), and when the config sets one of those. It also fails on
`ZSTD_SYS_USE_PKG_CONFIG` or a zstd-sys `pkg-config` / `rust-backend` feature,
which link a zstd other than the vendored copy it reads (`pkg-config` is allowed
with `vendored`, which wins). A plain source
build (`LBUG_BUILD_FROM_SOURCE`) compiles the same bundled zstd, so it is
allowed. When a lbug or zstd bump trips
it, pick the `zstd-sys` release `<v>+zstd.<lbug's zstd>`, a `zstd-safe` whose
`zstd-sys` requirement allows it, and a `zstd` whose `zstd-safe` requirement
allows that, then pin all three from the top: `cargo update -p zstd --precise
<a>`, then `zstd-safe`, then `zstd-sys`. Pinning `zstd-sys` alone fails to
resolve when the `zstd-safe` above it requires a newer one. The LNK4006 warnings
remain; with matching releases the duplicates are the same zstd release, not the
same build. zstd-sys enables legacy (pre-1.0 format) decoding, which tantivy's
default zstd features turn on, and lbug's copy does not; that changes the layout
of zstd's decompression state. In the Windows build at this pin, every LNK4006
warning names zstd-sys's `zstd_compress` object, which suggests decompression
runs on lbug's copy alone; a link map has not confirmed it. Neither build is
multithreaded or uses assembly, so the compressor's layout matches. If a future link pulls in
zstd-sys's decompression objects too, the two copies would disagree on that
layout, and a legacy (pre-1.0) frame already fails to decode on Windows, since
lbug's decoder has no legacy support. After a zstd or lbug bump, check which
zstd-sys objects the linker takes, from a link map (`-C link-arg=/MAP`) or a
library trace (`-C link-arg=/VERBOSE:LIB`), not only from the LNK4006 warnings:
an object that adds only new symbols is linked without a warning.

**A debug build does not link.** `cargo build` without `--release` compiles the
vendored C++ with full debug info, and the resulting static `lbug.lib` passes the
4 GiB ceiling for a COFF image:

```
lbug.lib : fatal error LNK1248: image size (1000AA2B0) exceeds maximum allowable size (FFFFFFFF)
```

Release is unaffected — the same tree links to a 44.5 MB binary — so both scripts
and all three workflows build release on Windows.

**`-VcToolsVersion 14.44`** picks a specific toolset when several are installed.

**`C1056: cannot update the time date stamp field`** on a single `.obj` is a
file lock, characteristic of real-time antivirus rather than a toolchain
problem. Ninja resumes on a re-run.

## Runtime memory knobs

- `NEUROSTRATA_EMBED_ARENA`: ONNX Runtime's CPU memory arena is disabled by default (`0` / unset) so transient embedding bursts release memory back to the OS instead of ratcheting up the resident set; set `NEUROSTRATA_EMBED_ARENA=1` (or `true`/`yes`/`on`) to opt back into the arena allocator (`neurostrata-igg4`).
- `NEUROSTRATA_BUFFER_POOL_BYTES`: Caps the LadybugDB buffer pool in bytes (default `402653184`, 384 MiB); set a positive integer to size the pool explicitly or `0` to use the engine's uncapped default. Any other value below the 128 MiB floor is raised to that floor, and an unparseable value is ignored in favour of the configured `store.buffer_pool_bytes` value (384 MiB by default), which is then treated exactly like a directly set value (`0` stays uncapped, a value below the floor is raised to it). The buffer pool is configured in bytes only. The former `storage_hygiene.buffer_pool_mb` key and `NEUROSTRATA_BUFFER_POOL_MB` variable are no longer accepted settings: loading a config that contains the key, or starting with the variable set, fails with an actionable error naming the exact byte replacement (`store.buffer_pool_bytes=<mb * 1048576>` or `NEUROSTRATA_BUFFER_POOL_BYTES=<mb * 1048576>`). They are recognized solely to produce that error and never configure the pool (`#414`, owner ruling 2026-11-27, `#453`).
- `NEUROSTRATA_MAX_DB_BYTES`: Caps the store's on-disk size in bytes, counting `ladybug.db` plus both WAL sides. `0` or unset means no cap. A write that would carry the store past the cap is refused before it reaches the engine with `ERROR [STORE_FULL]`, naming the current size and the cap, so the store's contents are unchanged. The only supported remedies are raising `store.max_db_bytes` deliberately and restarting, or deleting one specific known-hallucination id with `neurostrata-mcp delete`; bulk deletion and removing the store are not supported. An over-cap store still opens for reads and for raising its cap (`#414`, `#453`).
- `NEUROSTRATA_PROFILE`, `NEUROSTRATA_RSS_LOG_MB` (default `50`, `0` disables per-call rows), and `NEUROSTRATA_RSS_SAMPLE_SECS` (default `600`, `0` disables periodic sampling) for opt-in `memory-growth.log` profiling (`neurostrata-igg4`).

## Daemon memory backstop (systemd drop-in)

The daemon runs as a systemd user service (`neurostrata.service`) with `Restart=always` and `RestartSec=2`. To bound its resident set as a last-resort backstop — not a leak diagnosis — add a drop-in at `$HOME/.config/systemd/user/neurostrata.service.d/memory.conf` containing:

```
[Service]
MemoryHigh=5G
MemoryMax=6G
```

systemd applies these limits to the **service cgroup's** charged memory (`MemoryCurrent`), not the daemon process's RSS alone — the cgroup total also includes page cache the service has touched, so the two figures differ. `MemoryHigh` triggers kernel memory reclaim and throttling as the cgroup approaches 5 GiB. `MemoryMax` is a hard ceiling at 6 GiB; when the cgroup reaches it the OOM killer terminates the daemon and systemd restarts it per the existing restart policy. An OOM kill bypasses the daemon's graceful checkpoint, so writes made since the last successful checkpoint are lost on restart — treat it as crash recovery, not a data-safe restart. These limits are a safety boundary for unexpected growth; they do not replace investigating the root cause.

### Apply the drop-in

```bash
systemctl --user daemon-reload
systemctl --user restart neurostrata.service
```

Wait for the restart policy to settle; do not repeatedly restart a failing service.

### Verify limits applied

```bash
systemctl --user show neurostrata.service -p MemoryCurrent -p MemoryHigh -p MemoryMax
# MemoryHigh=5368709120 (5G)
# MemoryMax=6442450944 (6G)
```

Confirm daemon health with `neurostrata-mcp status`; a healthy response says one daemon is serving every console. Query the `neurostrata_storage_status` MCP tool for storage and process evidence; expect `process.role="daemon"`, `process.rss_available=true`, current RSS figures, and no new checkpoint failure.

### Future-growth investigation commands

If the daemon approaches these bounds again, use these commands to investigate:

```bash
# Current memory accounting from systemd
systemctl --user show neurostrata.service -p MemoryCurrent -p MemoryHigh -p MemoryMax

# Daemon liveness/build handshake
neurostrata-mcp status

# Also query neurostrata_storage_status through MCP for daemon RSS,
# checkpoint failures, storage size, and WAL hygiene.

# Recent journal for the service (or project-equivalent log source)
journalctl --user -u neurostrata.service --since today --no-pager
```

Runtime verification on 2026-11-30 confirmed the drop-in path, `MemoryHigh=5368709120`, `MemoryMax=6442450944`, a clean checkpoint during shutdown, and a healthy daemon after one restart. Authenticated `neurostrata_storage_status` reported `process.role="daemon"`, `rss_available=true`, RSS 1358 MiB, peak RSS 1542 MiB, and zero checkpoint failures.
