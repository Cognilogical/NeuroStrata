# Linux release glibc floor design

**Issue:** [#1143](https://github.com/Cognilogical/NeuroStrata/issues/1143)
**Status:** refined after Planning Wringer Phase 2
**Date:** 2026-12-31

## Problem

Published Linux binaries inherit the glibc/libstdc++ of the runner that built
them. At `v1.19.1`, `linux-amd64` was built on `ubuntu-latest` (Ubuntu 26.04)
and requires `GLIBC_2.43`, so it fails to load on Ubuntu 24.04 and Debian 13.
`linux-arm64` is built on `ubuntu-24.04-arm` and runs on Ubuntu 24.04, Debian
13, and Rocky Linux 10, but needs `GLIBC_2.38`/`GLIBC_2.39`,
`GLIBCXX_3.4.31`, and `CXXABI_1.3.15`, so it fails on Ubuntu 22.04, Debian 12,
and Rocky Linux 9. `nightly.yml` Linux amd64 also uses `ubuntu-latest`; the CI
test-profile binary at `159448f1` has the same `GLIBC_2.43` requirement.

## Owner decision gate

Issue #1143 asks which distributions the downloads should support. Before
implementation, the owner must record approval of the recommended floor below
(Ubuntu 24.04, Debian 13, Rocky Linux 10) in the issue/PR. If the owner
requires older distributions, this plan must be rebuilt: a lower floor needs an
older build image and likely an older or source-built ONNX Runtime, not just a
runner pin.

## Decision (assumed after owner sign-off)

### Supported Linux distributions for published binaries

The target floor is **Ubuntu 24.04, Debian 13, and Rocky Linux 10**. Their
glibc levels are 2.39 (Ubuntu 24.04 and Rocky Linux 10) and 2.41 (Debian 13);
**2.39 is the lowest of the three**, so the ceiling uses 2.39. Their libstdc++
satisfies the symbols already required by the arm64 24.04 build.

**Out of scope:** Ubuntu 22.04, Debian 12, Rocky Linux 9, and musl. Supporting
them requires a separate follow-up (neurostrata-fbv3); #1143 remains open until a new release
publishes working artifacts because `v1.19.1` stays the current latest release
until then.

### Pinned publishing runners

- `release.yml` `linux-amd64`: `runs-on: ubuntu-24.04` (explicit, never
  `ubuntu-latest`).
- `release.yml` `linux-arm64`: `runs-on: ubuntu-24.04-arm`.
- `nightly.yml` Linux amd64: `runs-on: ubuntu-24.04`.

Do not change `ci.yml` required-check names (`build (ubuntu-latest)`,
`test (ubuntu)`, `gate-receipt`, `source-size-ratchet`); CI test-profile
binaries are not release artifacts. Floating `ubuntu-latest` must not be used
for a Linux publishing build because GitHub image updates can silently raise
the runtime floor.

### ELF requirement ceiling

Published Linux binaries must satisfy the highest required versions:

| Family     | Maximum allowed | Rationale                                                          |
| ---------- | --------------- | ------------------------------------------------------------------ |
| `GLIBC_`   | `2.39`          | Lowest glibc in the supported distro set (Ubuntu 24.04 / Rocky 10) |
| `GLIBCXX_` | `3.4.31`        | Highest requirement of today's arm64 24.04 build                   |
| `CXXABI_`  | `1.3.15`        | Highest requirement of today's arm64 24.04 build                   |

The C++ ceilings reflect the current build's requirements, not the maximum
available in target distros; a future increase must be evaluated and recorded
in review. If an amd64 build pinned to `ubuntu-24.04` measures above any
ceiling, stop and report the measurement before claiming the fix; do not raise
the ceiling silently.

### Checker contract

`scripts/check-linux-elf-floor.py` is a standard-library Python 3 script:

```
python3 -I scripts/check-linux-elf-floor.py --binary PATH
```

Defaults: `--max-glibc 2.39`, `--max-glibcxx 3.4.31`, `--max-cxxabi 1.3.15`.
Exit codes:

- `0`: all required versions are at or below the ceilings;
- `1`: one or more `GLIBC_`/`GLIBCXX_`/`CXXABI_` requirements exceed a ceiling;
- `2`: fail-closed error: missing binary (`FAIL: binary not found: <path>`),
  missing/failing `readelf` (`FAIL: readelf not found` or
  `FAIL: readelf failed: ...`), unparsable output, no `.gnu.version_r` section
  (`FAIL: no Version needs section '.gnu.version_r'`), no version-needs
  entries, no numeric `GLIBC_` entry, or an unrecognised non-numeric
  `GLIBC_*`/`GLIBCXX_*`/`CXXABI_*` name.

Parsing rules:

- Invoke `readelf --version-info` with `LC_ALL=C`.
- Parse only `Name:` lines inside `Version needs section '.gnu.version_r'`;
  stop at the next section header (e.g. `Version definition section`).
- Numeric version names `(GLIBC|GLIBCXX|CXXABI)_<digits>(.<digits>)+` are
  compared numerically (tuples), not lexicographically.
- Non-numeric version names beginning `GLIBC_`, `GLIBCXX_`, or `CXXABI_`
  (e.g. `GLIBC_PRIVATE`, `GLIBC_ABI_DT_RELR`, `GLIBC_ABI_GNU2_TLS`) fail
  closed with exit 2 unless present in an explicit allowlist that starts
  empty; an allowlist entry requires evidence it exists on every supported
  floor image.
- Other libraries' version names (e.g. `GCC_*`) are ignored.
- Require at least one numeric `GLIBC_` requirement.

### Release and nightly compatibility gates

Each Linux publishing build (`release.yml` and `nightly.yml`) runs, after
staging the binary and before packaging:

1. **ELF floor checker** on `dist/linux/neurostrata-mcp`.
2. **Clean-container load check** using `podman` (never `docker`) with fully
   qualified images and `--network none`:
   - `docker.io/library/ubuntu:24.04`
   - `docker.io/library/debian:13`
   - `docker.io/rockylinux/rockylinux:10`

The step runs `podman --version` (installing `podman` only if absent on the
runner), then for each image runs
`podman run --rm --network none -v "$PWD/dist/linux:/b:ro" <image>
/b/neurostrata-mcp --version`, prints the image and output, and fails unless
the last whitespace-separated field equals the exact non-empty version from
`Cargo.toml`. This proves binary load/version only, not daemon or embedding
operation.

### Dispatch and dry-run behavior

`release.yml`:

- Add `dry_run` boolean input (default false); make `tag` optional for
  dispatch.
- Reject `dry_run: true` combined with a non-empty `tag`; reject non-dry-run
  dispatch without a tag (explicit guard).
- Checkout ref for verify/build/release:
  `${{ inputs.dry_run && github.sha || inputs.tag || github.ref_name }}`.
- Skip the tag-matches-Cargo.toml check and the `release` publish job when
  `dry_run: true`.
- Linux build jobs check out `scripts/` from `github.workflow_sha` into a
  separate `.release-tools` directory (sparse checkout) and run the checker
  from there, so manual dispatch of any tag can run the current workflow's
  checker instead of failing on a missing script. Dispatching an older tag
  **rebuilds that tag's source on ubuntu-24.04 under the new gates** and then
  `gh release upload --clobber` / `gh release edit` **overwrites that release's
  assets and notes**; it does not test the old published binary. Never dispatch
  an older tag as a test. A dry-run rejects a non-empty `tag`; old tag pushes
  continue using their original workflow.
- A dry run is a required pre-merge verification step and a documented
  pre-tag step; budget well over an hour (the v1.20.0 `verify` job alone took
  44 minutes).

`nightly.yml`:

- Add `dry_run` boolean input for safe branch/dispatch validation.
- Guard `publish` with `if: ${{ !inputs.dry_run && github.ref == 'refs/heads/main' }}`
  so a branch dispatch can never replace the public nightly.
- Give dry-run/branch nightly runs a concurrency group separate from live main
  (`nightly-${{ github.ref }}-${{ inputs.dry_run && 'dry' || 'live' }}`) so a
  dry run cannot cancel a pending scheduled nightly.
- Guard `release.yml` `release` publish with
  `if: ${{ !inputs.dry_run && (github.event_name == 'push' || github.ref == 'refs/heads/main') }}`
  so branch dispatch cannot publish; run `verify` tests on `ubuntu-24.04` so the
  release test receipt runs on the supported floor.
- Add `scripts/test_release_linux_floor.py` workflow guard tests (run in
  `scripts (ubuntu)`) asserting runner pins, ELF/container gate steps, dry-run
  input guards, publish ref guards, and nightly concurrency group.
- After merge, observe the first scheduled/main nightly run and check its
  downloaded asset with the floor checker.

### Documentation

- `docs/features-api/ops/building.md`: pinned Linux release/nightly runners,
  supported floor (2.39/3.4.31/1.3.15, measured actuals recorded), older distro
  non-support; release floor applies to builds after this fix.
- `docs/features-api/ops/smoke-test.md`: **keep `FROM
docker.io/library/ubuntu:26.04`** in the existing upgrade smoke harness
  because it loads the old `v1.19.1` amd64 binary (`GLIBC_2.43`). Reword the
  line "The published Linux builds need glibc 2.43" to "The v1.19.1
  linux-amd64 binary needs glibc 2.43", keep the 26.04 `FROM`, and add a note that published builds after this
  fix target the 24.04 floor; update the `FROM` only once a post-fix release
  becomes the old-binary baseline.
- `docs/releases/changelog/1.20.0.md`: add an Upgrade Note for the Linux
  library floor and pinned release builders.

## Acceptance criteria

- [ ] Owner sign-off for the supported Linux floor is recorded in #1143/PR
      before implementation starts.
- [ ] `release.yml` Linux amd64 uses `ubuntu-24.04`; arm64 uses
      `ubuntu-24.04-arm`; `nightly.yml` Linux amd64 uses `ubuntu-24.04`; no Linux
      publishing job uses `ubuntu-latest`.
- [ ] `scripts/check-linux-elf-floor.py` and
      `scripts/test_check_linux_elf_floor.py` pass; fail-closed fixtures cover
      non-numeric names, `.gnu.version_d` exclusion, numeric comparison, missing
      `readelf`, malformed output, and missing `GLIBC_`; negative tests assert
      specific `FAIL:` text.
- [ ] Self-test is wired into the `scripts (ubuntu)` job (not
      `source-size-ratchet`), and required check names are unchanged.
- [ ] Linux release/nightly builds run the ELF checker (release uses the
      `github.workflow_sha` checker checkout) and the `podman` load checks for
      `docker.io/library/ubuntu:24.04`, `docker.io/library/debian:13`, and
      `docker.io/rockylinux/rockylinux:10`, comparing exact
      version output.
- [ ] `release.yml` dry-run on the PR branch (with `dry_run: true`, no `tag`)
      builds both Linux architectures, passes floor + container checks, skips
      publish, and is recorded before merge; guard-negative dispatches
      (`dry_run=true -f tag=v1.19.1` and `dry_run=false` with no tag) fail in
      `verify` without publishing; normal tag/non-dry-run publishing remains
      documented (older-tag dispatch behavior documented, never dispatched as a
      test).
- [ ] `scripts/test_release_linux_floor.py` workflow guard tests pass and are
      wired into `scripts (ubuntu)`, enforcing runner pins, ELF/podman gates,
      dry-run/publish ref guards, and nightly concurrency isolation.
- [ ] `nightly.yml` branch dry-run is run and recorded (publish skipped);
      a separate branch dispatch cannot publish (publish requires
      `refs/heads/main`); after merge the first nightly run and its asset floor
      check are observed.
- [ ] Playbook §7.2 gap-family review on the pinned pre-merge commit (code
      analyst + adversarial panel, read-only) is recorded before a merge
      recommendation.
- [ ] Real checksum-verified `v1.19.1` assets are checked on Linux: amd64
      fails with `GLIBC_2.43` (exit 1), arm64 passes (exit 0); measured maxima for
      both new architectures are ≤ ceilings and recorded. If exceeded, implementation
      stops and reports rather than changing ceilings.
- [ ] Docs (`building.md`, `smoke-test.md`, `1.20.0.md`) match the verified
      behavior; `smoke-test.md` keeps the Ubuntu 26.04 old-binary harness and
      explains why.
- [ ] Issue #1143 stays open until a new release's archives pass the new
      workflow checks; it is not auto-closed by the PR merge.
