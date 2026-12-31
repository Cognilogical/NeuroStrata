# Linux Release glibc Floor Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make published Linux binaries run on Ubuntu 24.04, Debian 13, and Rocky Linux 10 by pinning publishing builds to Ubuntu 24.04, bounding ELF symbol requirements, and gating releases with `podman` container load checks.

**Architecture:** Keep required CI check names unchanged; pin only Linux publishing builds (`release.yml`, `nightly.yml`) to `ubuntu-24.04`/`ubuntu-24.04-arm`. Add a standard-library Python ELF requirement checker with explicit GNU readelf fixtures and fail-closed rules, run it plus `podman` container load checks in Linux build jobs, and add non-publishing `dry_run` dispatch paths to validate a PR branch before merge.

**Tech Stack:** GitHub Actions YAML, Python 3 standard library (`subprocess`, `argparse`, `re`), GNU `readelf --version-info`, `podman` (never `docker`), GNU readelf fixtures, Markdown docs.

**Spec:** `docs/superpowers/specs/2026-12-31-linux-release-glibc-floor-design.md`

## Global Constraints

- Owner must record sign-off on Ubuntu 24.04 / Debian 13 / Rocky Linux 10 as the supported Linux floor before implementation starts; if older distros are required, return to planning.
- Publishing runners: `release.yml` linux-amd64 `ubuntu-24.04`, linux-arm64 `ubuntu-24.04-arm`; `nightly.yml` Linux amd64 `ubuntu-24.04`. Never use `ubuntu-latest` for a Linux publishing build.
- ELF ceilings: `GLIBC_ <= 2.39`, `GLIBCXX_ <= 3.4.31`, `CXXABI_ <= 1.3.15`; these C++ ceilings match today's arm64 24.04 build.
- Every Linux publishing build runs the ELF check and clean-container `--version` load checks on `docker.io/library/ubuntu:24.04`, `docker.io/library/debian:13`, `docker.io/rockylinux/rockylinux:10` using `podman --network none` before packaging.
- Keep `ci.yml` required check contexts unchanged: `build (ubuntu-latest)`, `test (ubuntu)`, `gate-receipt`, `source-size-ratchet`.
- No new runtime dependencies; the ELF checker uses Python standard library only. Containers use `podman`, never `docker`.
- Issue #1143 stays open until a new release publishes archives that pass the new workflow checks; do not auto-close it on PR merge.

## Review Focus

- **Version comparison:** `2.100` must compare greater than `2.39` numerically, not lexicographically; negative tests must assert specific `FAIL:` text so tracebacks/missing-script exits do not satisfy them.
- **Section scoping and non-numeric names:** only `Name:` lines in `.gnu.version_r` count; ignore `.gnu.version_d`; any unrecognized non-numeric `GLIBC_*`/`GLIBCXX_*`/`CXXABI_*` name (e.g. `GLIBC_PRIVATE`, `GLIBC_ABI_DT_RELR`) fails closed exit 2; require at least one numeric `GLIBC_` entry.
- **Older tag dispatch:** `release.yml` dispatch of an old tag rebuilds that tag's source on 24.04 under the new gates and overwrites that release's assets/notes; it does not test the old binary; never dispatch an old tag as a test; checker still comes from `github.workflow_sha`.
- **Dry-run isolation:** `dry_run: true` with a non-empty `tag` is rejected; non-dry-run dispatch without `tag` is rejected; dry-run checkout uses `github.sha`; `release` publish job is skipped. Nightly branch dispatch cannot publish.
- **Container/version correctness:** every `podman run` uses its own runner architecture, prints image + output on failure, requires exact equality of the last whitespace field with the non-empty `Cargo.toml` version, and uses fully qualified image names with `--network none`.

## Milestones and execution order (spec-first, eval-first, TDD)

1. **M0 — Owner floor decision + spec baseline (Task 0).** Record supported distro floor sign-off; spec is the source of truth.  
   *Acceptance:* owner sign-off recorded; unsupported distros explicit; no code before decision.
2. **M1 — Eval/fixture harness + ELF checker (Task 1).** Capture real v1.19.1 readelf fixtures on Linux first; write failing tests then implement checker; wire self-test into `scripts (ubuntu)`.  
   *Acceptance:* fixtures captured in separate per-arch dirs; all fixture/fail-closed tests pass with exact `FAIL:` assertions; self-test gates `test (ubuntu)`.
3. **M2 — Pinned publishing builders + ELF gate (Task 2).** Pin release/nightly Linux runners; run checker from `workflow_sha` in release; document older-tag overwrite behavior.  
   *Acceptance:* no Linux publishing job uses `ubuntu-latest`; ELF gate runs before packaging; required check names unchanged.
4. **M3 — Podman container load checks (Task 3).** Ensure podman, load binary in Ubuntu 24.04/Debian 13/Rocky 10, compare exact version.  
   *Acceptance:* podman-only `--network none` loop present in both workflows; exact non-empty version check; YAML/YAML-grep checks pass.
5. **M4 — Dry-run and nightly safety gates (Task 4 + Task 5 dry-runs).** Add release dry_run input/validation/ref/sha/publish skip and nightly dry_run/main-only publish guard; execute dry-runs and negative guard dispatches.  
   *Acceptance:* expression/grep checks pass; dry-run passes both Linux arches and skips publish; guard-negative dispatches fail verify without publish; nightly dry-run skips publish and run URLs recorded.
6. **M5 — Evidence, §7.2 gap-family review, docs, draft PR, post-merge verification (Task 5).** Verify real v1.19.1 assets on Linux, record measured maxima and dry-run URLs, update docs/changelog, run §7.2 gap-family review before merge recommendation, open well-documented draft PR, and after release/nightly observe/close #1143.  
   *Acceptance:* real asset amd64 exit1/arm64 exit0 recorded; docs match measured evidence and keep smoke-test 26.04 harness; §7.2 review recorded; draft PR documents owner decision/pending checks; #1143 only closed after a new release passes.

---

### Task 0: Owner decision gate

**Files:** none

- [ ] **Step 1: Record owner sign-off**

In issue #1143 (or the PR description), record approval of:
- supported floor: Ubuntu 24.04, Debian 13, Rocky Linux 10;
- out of scope: Ubuntu 22.04, Debian 12, Rocky Linux 9, musl;
- ceilings: `GLIBC 2.39`, `GLIBCXX 3.4.31`, `CXXABI 1.3.15`.

If the owner does not approve this floor, stop and rewrite the plan for the chosen older floor.

---

### Task 1: ELF floor checker, fixtures, and self-test

**Files:**
- Create: `scripts/check-linux-elf-floor.py`
- Create: `scripts/test_check_linux_elf_floor.py`
- Create: `scripts/fixtures/readelf-v1.19.1-amd64.versions.txt` (captured from checksum-verified v1.19.1 amd64 asset)
- Create: `scripts/fixtures/readelf-v1.19.1-arm64.versions.txt` (captured from checksum-verified v1.19.1 arm64 asset)
- Modify: `.github/workflows/ci.yml` `scripts (ubuntu)` job, next to the zstd self-test (~line 921, inside job starting at ~line 857; **not** in `source-size-ratchet` at line 993)

**Interfaces:**
- CLI: `python3 -I scripts/check-linux-elf-floor.py --binary PATH [--max-glibc 2.39] [--max-glibcxx 3.4.31] [--max-cxxabi 1.3.15]`
- Exit codes: `0` pass, `1` version exceeds ceiling, `2` fail-closed error.
- Pass output: `linux ELF floor OK: binary=<path> GLIBC=<v> GLIBCXX=<v> CXXABI=<v>`
- Violation output: `FAIL: <path>: <family>_<version> exceeds ceiling <family> <ceiling>`
- Fail-closed output: `FAIL: <reason>` to stderr; no partial pass.
- `readelf` invocation uses `LC_ALL=C`, parses only `Name:` lines inside `Version needs section '.gnu.version_r'` until the next section header; recognises numeric `(GLIBC|GLIBCXX|CXXABI)_X(.Y)+`, rejects unknown non-numeric names in those families with exit 2, ignores other library families, and requires at least one numeric `GLIBC_` entry.

- [ ] **Step 0: Capture real readelf fixtures (Linux, before RED)**

On Linux (CI Ubuntu or a `podman` container with `binutils`; pulling an image or installing packages requires explicit authorization — do not bypass), download the checksum-verified `v1.19.1` archives into **separate per-architecture directories** and capture GNU readelf output:

```bash
mkdir -p /tmp/ns-v1191/amd64 /tmp/ns-v1191/arm64
cd /tmp/ns-v1191
gh release download v1.19.1 -R Cognilogical/NeuroStrata -p 'neurostrata-mcp-linux-*.tar.gz' -p SHA256SUMS
sha256sum -c --ignore-missing SHA256SUMS
tar -xzf neurostrata-mcp-linux-amd64.tar.gz -C amd64
tar -xzf neurostrata-mcp-linux-arm64.tar.gz -C arm64
LC_ALL=C readelf --version-info amd64/dist/linux/neurostrata-mcp > /path/to/scripts/fixtures/readelf-v1.19.1-amd64.versions.txt
LC_ALL=C readelf --version-info arm64/dist/linux/neurostrata-mcp > /path/to/scripts/fixtures/readelf-v1.19.1-arm64.versions.txt
```

This Mac has no `readelf`/`greadelf`/`llvm-readelf`; capture on Linux/CI. Expected maxima: amd64 GLIBC 2.43 (fails default ceiling), arm64 glibc ≤2.39; both GLIBCXX 3.4.31 / CXXABI 1.3.15.

- [ ] **Step 1: Write failing tests with GNU readelf fixtures**

Create `scripts/test_check_linux_elf_floor.py` with `unittest` and a helper that writes a fake `readelf` executable in a temp dir, prepends it to `PATH`, and runs the checker via `subprocess.run([sys.executable, "-I", SCRIPT, "--binary", ...], ...)`. Fixture text must use GNU `readelf` section headers:

```text
Version needs section '.gnu.version_r' contains 2 entries:
 Addr: 0x0000000000000000  Offset: 0x0008  Link: 5 (.dynstr)
  0x0010:   Name: GLIBC_2.39 (5)
  0x0020:   Name: GLIBCXX_3.4.31 (6)
  0x0030:   Name: CXXABI_1.3.15 (7)
```

Include tests asserting exact error text (not only exit code):
- `test_passes_at_ceiling`: output contains `linux ELF floor OK`, exit 0.
- `test_fails_on_glibc_2_43`: exit 1, stderr contains `GLIBC_2.43 exceeds ceiling GLIBC 2.39`.
- `test_compares_minor_versions_numerically`: `GLIBC_2.100` exits 1 with `GLIBC_2.100 exceeds ceiling GLIBC 2.39`, not a traceback.
- `test_fails_on_newer_glibcxx_and_cxxabi`: exit 1 with exact family/version message.
- `test_ignores_version_definition_section`: `GLIBC_2.43` under `Version definition section '.gnu.version_d'` is ignored while needs has `GLIBC_2.39`; exit 0.
- `test_rejects_non_numeric_names_fail_closed`: cases `GLIBC_PRIVATE`, `GLIBC_ABI_DT_RELR`, `GLIBC_ABI_GNU2_TLS` under needs; exit 2, stderr contains `FAIL:` and the offending name.
- `test_missing_glibc_requirement_fails_closed`: needs has only `GLIBCXX_3.4.31`; exit 2 with `no numeric GLIBC_`.
- `test_missing_binary_fails_closed`: `--binary /nonexistent` exits 2, stderr contains `FAIL: binary not found`.
- `test_missing_readelf_fails_closed`: PATH without `readelf`; exit 2, stderr contains `FAIL: readelf not found`.
- `test_readelf_nonzero_fails_closed`: fake `readelf` exits 3; exit 2, stderr contains `FAIL: readelf failed`.
- `test_no_version_needs_section_fails_closed`: fake `readelf` prints only a definition or headerless text; exit 2, stderr contains `FAIL: no Version needs section '.gnu.version_r'`.
- `test_empty_or_malformed_output_fails_closed`: exit 2 with `FAIL:` text.
- `test_sets_lc_all_c`: fake `readelf` writes `$LC_ALL` to a file and prints valid needs output; assert file contains `C`, exit 0.
- `test_real_v1_19_1_fixtures`: parse committed fixtures; amd64 max GLIBC is `2.43` (fails default ceiling), arm64 max glibc ≤ 2.39 and GLIBCXX 3.4.31/CXXABI 1.3.15 pass.

- [ ] **Step 2: Run tests to verify RED**

Run: `python3 -I scripts/test_check_linux_elf_floor.py`  
Expected: all tests FAIL/ERROR against missing checker; failures show intended checker behavior, not a traceback in test code.

- [ ] **Step 3: Implement `scripts/check-linux-elf-floor.py`**

Implement CLI and parser per Interfaces. Use version tuple parsing `(int(part) for part in version.split("."))`; compare tuples. `FailClosed` raises and prints `FAIL: ...` with exit 2. Ensure missing `readelf`/nonzero/empty output never exits 0/1.

- [ ] **Step 4: Wire self-test into `scripts (ubuntu)`**

In `.github/workflows/ci.yml` inside the `scripts` job (around line 921, after zstd self-test), add:

```yaml
      - name: Linux ELF floor checker self-test
        shell: bash
        run: python3 -I scripts/test_check_linux_elf_floor.py
```

- [ ] **Step 5: Run GREEN**

Run:
```bash
python3 -I scripts/test_check_linux_elf_floor.py
git diff --check
```
Expected: all tests PASS.

- [ ] **Step 6: Commit**

```bash
git add scripts/check-linux-elf-floor.py scripts/test_check_linux_elf_floor.py scripts/fixtures .github/workflows/ci.yml
git commit -m "feat(ci): add Linux ELF release floor checker"
```

---

### Task 2: Pin publishing runners and run ELF gate

**Files:**
- Modify: `.github/workflows/release.yml` matrix (`linux-amd64` at ~line 107; arm64 stays `ubuntu-24.04-arm`) and build job checkouts/steps (~lines 134-203)
- Modify: `.github/workflows/nightly.yml` matrix (`linux-amd64` at ~line 89) and build job steps (~lines 150-165)

**Interfaces:**
- Consumes: `scripts/check-linux-elf-floor.py` from Task 1.
- Produces: Linux publishing builds use explicit 24.04 runners; release build jobs run checker from `github.workflow_sha`; nightly runs checker from its checkout.

- [ ] **Step 1: Pin Linux publishing runners**

In `release.yml` change `linux-amd64` from `os: ubuntu-latest` to `os: ubuntu-24.04`; leave arm64 `ubuntu-24.04-arm`. Add comment: `ubuntu-latest` resolved to Ubuntu 26.04 on v1.19.1 and raised glibc to 2.43; pin publishing images.

In `nightly.yml` change Linux amd64 `os: ubuntu-latest` to `os: ubuntu-24.04` with same comment.

- [ ] **Step 2: Check out workflow-commit checker for release dispatch**

In `release.yml` `build` job after the main `Checkout` step, add a second sparse checkout:

```yaml
      - name: Checkout release floor checker
        uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          ref: ${{ github.workflow_sha }}
          path: .release-tools
          sparse-checkout: scripts
          sparse-checkout-cone-mode: false
```

- [ ] **Step 3: Add ELF gate to both Linux build jobs**

In both workflows after `Stage into the dist layout` and before `Smoke test`:

```yaml
      - name: Check Linux ELF floor
        if: runner.os == 'Linux'
        shell: bash
        run: python3 -I "$GITHUB_WORKSPACE/.release-tools/scripts/check-linux-elf-floor.py" --binary "dist/${{ matrix.distdir }}/${{ matrix.bin }}"
```

For `nightly.yml` use the checked-out repo script instead:
`python3 -I scripts/check-linux-elf-floor.py --binary "dist/${{ matrix.distdir }}/${{ matrix.bin }}"`.

Document that manual dispatch of an older tag **rebuilds that tag's source on `ubuntu-24.04` under the new gates** and then `gh release upload --clobber` / `gh release edit` **overwrites that release's assets and notes**; it does not test the old published binary. Never dispatch an older tag as a test. Old tag pushes continue using their original workflow; a dry-run rejects a non-empty `tag`.

- [ ] **Step 4: Verify structure and existing guards**

Run:
```bash
git diff --check
ruby -e 'require "yaml"; YAML.load_file(".github/workflows/release.yml"); YAML.load_file(".github/workflows/nightly.yml")'
python3 -I scripts/test_check_linux_elf_floor.py
bash scripts/test-rustc-memory-guard.sh
```
Expected: YAML parses, self-test PASS, workflow wrapper checks PASS.

- [ ] **Step 5: Commit**

```bash
git add .github/workflows/release.yml .github/workflows/nightly.yml
git commit -m "fix(release): pin Linux publishing runners to Ubuntu 24.04"
```

---

### Task 3: Add podman container load checks

**Files:**
- Modify: `.github/workflows/release.yml` Linux build steps after ELF gate
- Modify: `.github/workflows/nightly.yml` Linux build steps after ELF gate

**Interfaces:**
- Consumes: staged `dist/linux/neurostrata-mcp`, `Cargo.toml` version.
- Produces: Linux publishing builds fail unless the binary loads and reports exact version in Ubuntu 24.04, Debian 13, and Rocky Linux 10 containers.

- [ ] **Step 1: Ensure podman and run container load checks**

Add to both workflows after `Check Linux ELF floor` and before `Smoke test`:

```yaml
      - name: Ensure Podman
        if: runner.os == 'Linux'
        shell: bash
        run: |
          if ! command -v podman >/dev/null 2>&1; then
            sudo apt-get update -qq
            sudo apt-get install -y -qq podman
          fi
          podman --version

      - name: Smoke-test Linux binary in supported distributions
        if: runner.os == 'Linux'
        shell: bash
        run: |
          set -euo pipefail
          expected="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)"
          [ -n "$expected" ] || { echo "::error::could not read Cargo.toml version" >&2; exit 1; }
          for image in docker.io/library/ubuntu:24.04 docker.io/library/debian:13 docker.io/rockylinux/rockylinux:10; do
            if ! out="$(podman run --rm --network none -v "$PWD/dist/${{ matrix.distdir }}:/b:ro" "$image" "/b/${{ matrix.bin }}" --version)"; then
              echo "::error::$image failed to load /b/${{ matrix.bin }}" >&2
              exit 1
            fi
            echo "$image: $out"
            reported="$(printf '%s\n' "$out" | tr -d '\r' | awk '{print $NF}')"
            if [ "$reported" != "$expected" ]; then
              echo "::error::$image reported '$reported', expected '$expected'" >&2
              exit 1
            fi
          done
```

The check proves binary load and exact version reporting only, not daemon/embedding operation.

- [ ] **Step 2: Verify YAML/shell syntax and commit**

Run:
```bash
git diff --check
ruby -e 'require "yaml"; YAML.load_file(".github/workflows/release.yml"); YAML.load_file(".github/workflows/nightly.yml")'
git add .github/workflows/release.yml .github/workflows/nightly.yml
git commit -m "ci(release): load-test Linux artifacts in supported distributions"
```
(Container behavior is proven in Task 5 dry-run; do not claim it passed before that.)

---

### Task 4: Add dry-run validation and nightly publish guards

**Files:**
- Modify: `.github/workflows/release.yml` `workflow_dispatch` inputs (~lines 15-20), checkout refs (~lines 35, 137, 234), tag check (~line 38), publish job (~line 222), verify runner, release publish ref guard
- Modify: `.github/workflows/nightly.yml` `workflow_dispatch` inputs (~lines 19-20), publish job (~line 184), concurrency group
- Create: `scripts/test_release_linux_floor.py`
- Modify: `.github/workflows/ci.yml` `scripts (ubuntu)` job to run workflow guard test

**Interfaces:**
- `release.yml` dispatch inputs: `tag` optional string, `dry_run` optional boolean default false.
- `nightly.yml` dispatch input: `dry_run` optional boolean default false.
- Dry-run cannot combine with tag; non-dry-run dispatch requires tag; dry-run checks out `github.sha`; publish jobs skip on dry-run; nightly publish requires `github.ref == 'refs/heads/main'`.

- [ ] **Step 1: Update `release.yml` dispatch inputs and validation**

Under `on.workflow_dispatch.inputs`:

```yaml
      tag:
        description: 'Existing tag to build and attach assets to (e.g. v1.3.1)'
        required: false
        type: string
      dry_run:
        description: 'Build and run release checks without publishing'
        required: false
        default: false
        type: boolean
```

In `verify` job after `Checkout` add:

```yaml
      - name: Validate dispatch inputs
        if: github.event_name == 'workflow_dispatch'
        shell: bash
        env:
          DRY_RUN: ${{ inputs.dry_run }}
          TAG: ${{ inputs.tag }}
        run: |
          if [ "$DRY_RUN" = "true" ] && [ -n "$TAG" ]; then
            echo "::error::dry_run cannot be combined with tag" >&2
            exit 1
          fi
          if [ "$DRY_RUN" != "true" ] && [ -z "$TAG" ]; then
            echo "::error::tag is required when dry_run is false" >&2
            exit 1
          fi
```

Change `verify` to `runs-on: ubuntu-24.04` so the release test receipt runs on the supported floor. Change `release.yml` checkout `ref:` in `verify`, `build`, and `release` to:

```yaml
          ref: ${{ inputs.dry_run && github.sha || inputs.tag || github.ref_name }}
```

Add `if: ${{ !inputs.dry_run }}` to `Tag matches Cargo.toml` step and `if: ${{ !inputs.dry_run && (github.event_name == 'push' || github.ref == 'refs/heads/main') }}` to the `release` job so branch dispatch cannot publish.

- [ ] **Step 2: Add nightly dry-run and main-only publish guard**

Under `nightly.yml` `on.workflow_dispatch`:

```yaml
  workflow_dispatch:
    inputs:
      dry_run:
        description: 'Build and run nightly checks without publishing'
        required: false
        default: false
        type: boolean
```

On `nightly.yml` `publish` job add:

```yaml
    if: ${{ !inputs.dry_run && github.ref == 'refs/heads/main' }}
```

Set nightly concurrency group so dry/live runs cannot cancel each other:

```yaml
concurrency:
  group: nightly-${{ github.ref }}-${{ inputs.dry_run && 'dry' || 'live' }}
  cancel-in-progress: false
```

Create `scripts/test_release_linux_floor.py` asserting workflow invariants (24.04 pins, ELF/podman gates, image list, dry-run/tag guards, publish ref guards, nightly concurrency) and wire it into `scripts (ubuntu)` in `ci.yml`.

- [ ] **Step 3: Validate YAML and workflow expressions**

Run:
```bash
git diff --check
ruby -e 'require "yaml"; YAML.load_file(".github/workflows/release.yml"); YAML.load_file(".github/workflows/nightly.yml")'
python3 -I scripts/test_release_linux_floor.py
```
Expected: YAML parses; guard test PASS; normal `push` tag path has no inputs and still checks out tag and publishes.

- [ ] **Step 4: Commit**

```bash
git add .github/workflows/release.yml .github/workflows/nightly.yml
git commit -m "ci(release): add dry-run validation and nightly publish guard"
```

---

### Task 5: Real-asset evidence, pre-merge dry-runs, gap-family review, docs

**Files:**
- Modify: `docs/features-api/ops/building.md` (CI/release matrix ~lines 193-210, 278; add supported floor)
- Modify: `docs/features-api/ops/smoke-test.md:77` **without changing its `FROM docker.io/library/ubuntu:26.04`**: change "The published Linux builds need glibc 2.43" to "The v1.19.1 linux-amd64 binary needs glibc 2.43" and add new-build floor note
- Modify: `docs/releases/changelog/1.20.0.md` (Upgrade Notes bullet for Linux floor/pinned builders)

**Interfaces:**
- Consumes: measured ELF maxima and container outputs from dry-run.
- Produces: docs matching code, real v1.19.1 evidence, dry-run/guard evidence, gap-family review record, post-merge check.

- [ ] **Step 1: Verify real v1.19.1 assets on Linux**

On a Linux environment with `readelf` and the built checker (e.g. CI Ubuntu or a `podman` container with binutils; image pulls/package installs require explicit authorization), download checksum-verified v1.19.1 archives into separate per-architecture directories:

```bash
mkdir -p /tmp/ns-v1191/amd64 /tmp/ns-v1191/arm64
cd /tmp/ns-v1191
gh release download v1.19.1 -R Cognilogical/NeuroStrata -p 'neurostrata-mcp-linux-*.tar.gz' -p SHA256SUMS
sha256sum -c --ignore-missing SHA256SUMS
tar -xzf neurostrata-mcp-linux-amd64.tar.gz -C amd64
tar -xzf neurostrata-mcp-linux-arm64.tar.gz -C arm64
python3 -I /path/to/scripts/check-linux-elf-floor.py --binary amd64/dist/linux/neurostrata-mcp
python3 -I /path/to/scripts/check-linux-elf-floor.py --binary arm64/dist/linux/neurostrata-mcp
```

Record: amd64 exits **1** with `GLIBC_2.43 exceeds ceiling GLIBC 2.39`; arm64 exits **0** with maxima ≤ ceilings. Keep the two extracted directories separate because both archives contain `dist/linux/neurostrata-mcp`.

- [ ] **Step 2: Push branch, run dry-runs and guard-negative dispatches**

Push the branch and run (wait for each; allow well over an hour per release run; verify alone took ~44 min in v1.20.0):

```bash
gh workflow run release.yml --repo Cognilogical/NeuroStrata --ref <branch> -f dry_run=true
gh workflow run release.yml --repo Cognilogical/NeuroStrata --ref <branch> -f dry_run=true -f tag=v1.19.1
gh workflow run release.yml --repo Cognilogical/NeuroStrata --ref <branch> -f dry_run=false
gh workflow run nightly.yml --repo Cognilogical/NeuroStrata --ref <branch> -f dry_run=true
```

Confirm and record run URLs:
- release `dry_run=true` (no tag): both Linux builds on `ubuntu-24.04`/`ubuntu-24.04-arm`, ELF checker + three `podman` exact-version checks pass, `Publish release` skipped; record measured maxima for both arches.
- `dry_run=true -f tag=v1.19.1`: fails in `verify` with `dry_run cannot be combined with tag`; no publish.
- `dry_run=false` with no tag: fails in `verify` with `tag is required when dry_run is false`; no publish.
- nightly `dry_run=true`: Linux build/check passes; `Publish nightly` skipped; record run URL.
If any measured value exceeds ceilings, stop and report the blocker rather than changing ceilings. Never dispatch an actual older tag as a test.

- [ ] **Step 3: Update docs and changelog using measured evidence**

- `building.md`: add supported floor (Ubuntu 24.04, Debian 13, Rocky Linux 10; 2.39 is lowest of three, Debian 13 is 2.41); pinned release/nightly runners; measured ELF maxima ≤ ceilings; Ubuntu 22.04/Debian 12/Rocky 9 unsupported/follow-up. Note floor applies to builds after this fix; v1.19.1 remains broken.
- `smoke-test.md`: change only the lead sentence "The published Linux builds need glibc 2.43" to "The v1.19.1 linux-amd64 binary needs glibc 2.43"; **keep `FROM docker.io/library/ubuntu:26.04` and the old-binary harness**; add note: "The 24.04 floor applies to releases built after #1143; the v1.19.1 old-binary check above still uses 26.04 until a post-fix release becomes the old baseline."
- `1.20.0.md` Upgrade Notes: mention Linux builds target Ubuntu 24.04 floor (glibc ≤2.39, GLIBCXX ≤3.4.31, CXXABI ≤1.3.15), Ubuntu 22.04/Debian 12/Rocky 9 not supported; release/nightly builders pinned; podman container load check matrix.

- [ ] **Step 4: Run final local checks and commit docs**

Run:
```bash
git diff --check
python3 -I scripts/test_check_linux_elf_floor.py
bash scripts/test-rustc-memory-guard.sh
bash scripts/test-staged-quality.sh
```
Expected: self-test PASS; workflow guards PASS.

Commit:
```bash
git add docs/features-api/ops/building.md docs/features-api/ops/smoke-test.md docs/releases/changelog/1.20.0.md
git commit -m "docs: record Linux release library floor and pinned builders"
```

- [ ] **Step 5: Playbook §7.2 gap-family review before merge recommendation**

On the pinned feature-complete commit (after docs commit), run a read-only gap-family review per `GLOBAL_ENGINEERING_PLAYBOOK.md` §7.2:
- a dedicated code analyst plus an adversarial panel with different lenses (checks that pass when they should fail; inputs misread; claims in spec/tests that nothing enforces);
- every finding names a reproduction or is labelled unconfirmed; read-only/no Cargo or heavy workloads;
- parent verifies findings, fixes each family test-first, batches fixes into one push, records what remains open and why; no merge recommendation before the review record exists.

- [ ] **Step 6: Post-merge release/nightly verification**

After merge:
- Observe the first scheduled/main nightly run: passes; download its asset and run checker + one container load check; record in #1143.
- For the next `v*` release, verify downloaded amd64/arm64 archives pass container `--version` on Ubuntu 24.04, Debian 13, Rocky Linux 10; then close #1143 with evidence and note older distros remain follow-up. Do not close #1143 from PR merge alone.

---
## Test Plan

- **Unit/fixture tests:** `python3 -I scripts/test_check_linux_elf_floor.py` — ceilings pass, `GLIBC_2.43` fail, numeric `2.100` compare, `.gnu.version_d` ignore, non-numeric allowlist fail-closed, missing GLIBC fail-closed, missing binary/readelf/nonzero readelf/no Version needs section fail-closed with exact `FAIL:` text, `LC_ALL=C` passed to readelf, malformed output exit 2, real v1.19.1 fixture maxima.
- **Workflow/static checks:** YAML parse `release.yml`/`nightly.yml`/`ci.yml`; `python3 -I scripts/test_release_linux_floor.py` (pins, gate steps, image list, publish guards, concurrency); `bash scripts/test-rustc-memory-guard.sh`; `bash scripts/test-staged-quality.sh`; `git diff --check`; verify required check contexts unchanged.
- **Real asset evidence (Linux):** v1.19.1 amd64 checker exit 1 (`GLIBC_2.43`), arm64 exit 0; per-arch extraction dirs; record command/output.
- **Release dry-run:** `gh workflow run release.yml --ref <branch> -f dry_run=true` builds both Linux architectures on pinned runners, passes ELF floor + three podman container exact-version checks, skips publish; record run URL and maxima. Also run guard-negative dispatches (`dry_run=true -f tag=v1.19.1`; `dry_run=false` no tag) and confirm they fail in verify without publishing.
- **Nightly:** mandatory branch dry-run (`dry_run=true`) passes and skips publish; publish requires `refs/heads/main`; first post-merge main nightly checked with checker + container.
- **Gap-family review:** Playbook §7.2 code analyst + adversarial panel on pinned pre-merge commit recorded with reproductions/fixes before merge recommendation.
- **Docs:** `building.md`, `smoke-test.md` (keeps ubuntu:26.04 old-binary harness and rewords v1.19.1 sentence), `1.20.0.md` reviewed.

## Acceptance Criteria

- [ ] Owner sign-off for supported floor recorded in #1143/PR before implementation.
- [ ] Linux publishing builds pin `ubuntu-24.04` (amd64) and `ubuntu-24.04-arm` (arm64) in `release.yml`; `nightly.yml` Linux uses `ubuntu-24.04`; no Linux publishing job uses `ubuntu-latest`.
- [ ] Checker and self-test exist; all fixture cases pass; negative tests assert exact `FAIL:` text; parser rules include LC_ALL=C, needs-section-only, numeric compare, non-numeric fail-closed allowlist, required GLIBC entry.
- [ ] Self-test runs in `scripts (ubuntu)` job; required check names unchanged.
- [ ] `release.yml` uses `.release-tools` checker from `github.workflow_sha`; manual dispatch of an older tag is documented as rebuilding that tag on 24.04 and overwriting its release assets/notes, never dispatched as a test; old tag pushes keep their original workflow; dry-run rejects tag.
- [ ] Both publish workflows run ELF floor checker and `podman --network none` load checks for fully qualified Ubuntu 24.04/Debian 13/Rocky 10 images with exact version comparison and installed podman fallback.
- [ ] `release.yml` dry-run rejects tag combination, rejects missing tag when non-dry, uses `github.sha` for dry-run, skips publish; guard-negative dispatches (`dry_run=true -f tag=v1.19.1`, `dry_run=false` no tag) fail in verify without publishing; `nightly.yml` dry-run skips publish and publish requires `refs/heads/main`.
- [ ] Pre-merge release dry-run on PR branch passes both architectures and records measured maxima ≤ `GLIBC 2.39`, `GLIBCXX 3.4.31`, `CXXABI 1.3.15`; if exceeded, stopped and reported; mandatory nightly branch dry-run run URL recorded.
- [ ] Real v1.19.1 amd64 fails checker with `GLIBC_2.43`, arm64 passes; evidence recorded using separate per-architecture directories.
- [ ] Playbook §7.2 gap-family review is recorded on the pinned pre-merge commit before merge recommendation; findings fixed test-first in batched push or left open with reason.
- [ ] `scripts/test_release_linux_floor.py` workflow guard tests pass in `scripts (ubuntu)`, enforcing 24.04 pins, ELF/podman gates, image list, dry-run/tag guards, release/nightly publish ref guards, and nightly concurrency isolation.
- [ ] `building.md`, `smoke-test.md` (rewords "The v1.19.1 linux-amd64 binary needs glibc 2.43", keeps `FROM ubuntu:26.04` harness and explains new floor), `1.20.0.md` updated; #1143 left open until a new release passes checks; older distros explicitly follow-up.
