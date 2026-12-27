# Store Test Strength Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add measured mutation, property and fuzz testing for the store modules.

**Architecture:** Build the measuring harness and its controls first, measure cost, record
a baseline per file, then add tests that shrink it. No production code changes. Fuzz
targets live in a separate `fuzz/` workspace that compiles the production source files.

**Tech Stack:** Rust 1.100.0, cargo-mutants 27.1.0, proptest 1.12.0, cargo-fuzz 0.13.2,
libfuzzer-sys 0.4.13, Python 3 standard library, GitHub Actions.

**Spec:** `docs/superpowers/specs/2026-12-23-store-test-strength-design.md`

## Global Constraints

- Nothing here goes into a store move PR, and no production code changes (R7).
- Every store test invocation passes `--test-threads=1`.
- `proptest = { version = "1.12", default-features = false, features = ["std"] }`, dev only.
  The `Cargo.lock` diff is that one edge on the root package and no new `[[package]]`.
- New jobs run on `ubuntu-latest`, set `timeout-minutes`, declare `contents: read` and are
  not required checks. Actions are pinned by 40-character SHA with the exact inline version
  comment that `tests/dependency_tracked_upgrades.rs` checks:
  `actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1`,
  `actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7.0.2`,
  `actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333 # v8.0.2`,
  `taiki-e/install-action@8ec25d6ca4de8cb6c8261af8377a9b9bab4fa112 # v2`.
- Tools: `cargo-mutants` 27.1.0 through the pinned install action (else
  `cargo install --locked`); `cargo install cargo-fuzz --version 0.13.2 --locked`, cached.
- The local pre-commit gate (`scripts/check-staged-quality.sh`, `--require-dep-info`)
  rejects a staged `.rs` file outside the root workspace. The fixture crate and `fuzz/` are
  allowed by name, with a test in `scripts/test-staged-quality.sh`, before they are added.
  Any other orphan `.rs` file stays rejected.
- Cargo run for the fixture crate or `fuzz/` sets `RUSTC_WRAPPER=""`: the root
  `.cargo/config.toml` names its wrapper by a relative path.
- Python gates run as `python3 -I`.
- Rust is compiled and run in CI, not on the developer host.

## Review Focus

1. `NEUROSTRATA_WRITE_TIMEOUT_SECS` with spaces or a sign (`" 45 "`, `"+45"`): today's
   result is pinned by a test, even where it differs from the queue-wait parser.
2. `current + incoming` overflowing `u64` with `cap == u64::MAX`: allowed, as today.
3. A WAL length field claiming more bytes than exist: a torn or corrupt tail, never a
   panic or an allocation of the claimed size.
4. A WAL of exactly `cap` bytes and of `cap + 1`: only the second is `oversized`.
5. A mutation run that stops part way: the ratchet exits 2 even though every mutant it did
   reach was caught.

## Milestones

| Milestone | Goal                                   | Tasks | Exit evidence                                       | Gate         |
| --------- | -------------------------------------- | ----- | --------------------------------------------------- | ------------ |
| M0        | Approved scope                         | 0     | Owner approval                                      | G0           |
| M1        | A measure that cannot pass by accident | 1, 2  | E1, E2 green; cost measured                         | G1           |
| M2        | Know the current strength              | 3     | Classified baselines                                | G2           |
| M3        | Close the gaps that matter             | 4, 5  | E4 green; no `gap` in `limits` and `wal_accounting` | G3 (with M4) |
| M4        | Fuzz untrusted input                   | 6     | Canary and two targets in CI                        | G3 (with M3) |
| M5        | Cover identity and migration           | 7     | Their baselines; cost report                        | G4           |

M3 and M4 are independent of each other; G3 needs both. Task 7 covers each new file after the slice that creates it merges.

---

### Task 0: Approval and tracking

- [ ] **Step 1:** Ask the owner to approve the spec, including each value in its section 4.
      Without approval, stop.
- [ ] **Step 2:** File one GitHub issue under #858 listing M1 to M5, and a NeuroStrata task
      per milestone.

### Task 1: Mutation ratchet, tests first

**Files:**

- Create: `scripts/mutation-ratchet.py`, `scripts/test_mutation_ratchet.py`,
  `eval/mutation-baseline/README.md`
- Modify: `.github/workflows/ci.yml` (`remediation-evals` job, which feeds `test (ubuntu)`)

**Interfaces:**

- `normalize(line: str) -> str` turns `path:LINE:COL: description` into
  `path: description`.
- CLI: `mutation-ratchet.py check --results DIR [DIR ...] --listed FILE --baseline FILE
[--forbid-gap] [--allow-all-unviable]` and `record --results DIR [DIR ...] --listed FILE
--out FILE`. `--listed` is the saved output of `cargo mutants --list` for the same file or
  diff. One baseline per source file; shard directories are combined.
- Each results directory is a `mutants.out`, holding `caught.txt`, `missed.txt`,
  `timeout.txt`, `unviable.txt` and its log directory (name confirmed in Task 2 Step 1).
- Baseline row: `class<TAB>count<TAB>mutant<TAB>reason<TAB>approved_by`, with `class` in
  `unclassified | gap | equivalent | accepted`. `record` writes `unclassified`.
- Exit 0: nothing new. Exit 1: a new missed mutant or higher count, an `unclassified` row,
  a classified row with no reason or approver, or a `gap` row under `--forbid-gap`.
- Exit 2: a missing outcome file; a missing or empty log directory; any timeout; the
  outcome lines of all shards, as a multiset, differing from `--listed`; no viable mutant
  (unless `--allow-all-unviable`, used only with a changed-lines run); a baseline log that
  is missing or reports 0 passed tests; or a log containing `Mmap for size`,
  `memory allocation of`, `signal: 9` or `SIGKILL`.

- [ ] **Step 1: Write failing tests**, one per exit condition above, plus: line and column
      changes are not new; a second identical mutant is new; a removed row exits 0 and is
      reported stale; one shard given twice with its peer missing (same total) exits 2.
- [ ] **Step 2:** `python3 -I scripts/test_mutation_ratchet.py` fails on the missing script.
- [ ] **Step 3:** Implement with the standard library.
- [ ] **Step 4:** Tests pass; add them to `remediation-evals`; commit.

### Task 2: Mutation workflow, control and cost

**Files:**

- Create: `.github/workflows/test-strength.yml`, `.cargo/mutants.toml`,
  `scripts/fixtures/mutation-control/{Cargo.toml,Cargo.lock,src/lib.rs}`
- Modify: `.gitignore` (`mutants.out*/`), `scripts/check-staged-quality.sh`,
  `scripts/test-staged-quality.sh`, `scripts/clippy-staged-diagnostics.mjs` (allowlist, before the
  fixture is added)

**Interfaces:**

- Full run: `cargo mutants --in-place --no-shuffle --cargo-arg=--locked --file <file>
--shard K/N -- --bin neurostrata-mcp -- --test-threads=1 store::` (shards numbered from 0).
- PR run: fetch `$base_sha` with `--depth=1` and write `pr.diff` with the two-argument
  `git diff "$base_sha" HEAD` (a shallow clone has no merge base for three dots). For each
  file with a baseline under `eval/mutation-baseline/`, run `--file <file> --in-diff
pr.diff` into its own `mutants.out` and check it against that baseline.
- cargo-mutants exit codes 0, 2 and 3 continue to the ratchet; any other fails the job.

- [ ] **Step 1: Confirm the flags** with `cargo mutants --help` at 27.1.0 in CI, including
      `--in-place` with `--shard` and `--in-diff`, and the log directory name. Record
      differences here. Create `.cargo/mutants.toml` with `test_tool = "cargo"` and no
      exclusions; a header comment requires a reason beside any exclusion added later.
- [ ] **Step 2: Control (E1).** The fixture is its own workspace with one function,
      `over(current: u64, cap: u64) -> bool` returning `current > cap`. A test that is always on
      asserts only `over(2, 1)`; a feature `strong` adds `!over(1, 1)` and `!over(0, 1)`.
      Without the feature, the run must list `over` in `missed.txt` and the ratchet must exit 1
      against an empty baseline. With `--cargo-arg=--features=strong`, `caught.txt` must be
      non-empty, `missed.txt` empty and the ratchet must exit 0.
- [ ] **Step 3: Measure (E6).** Save `--list` output for each in-scope file. Time the
      baseline test run and one shard of each of `limits.rs`, `wal_recovery.rs` and
      `wal_accounting.rs`. Choose N per file from the measured worst case.
- [ ] **Step 4:** If the projection exceeds a section 4 budget, stop and put the figures to
      the owner with the options: narrower test filters per file, or fewer files.
- [ ] **Step 5:** Add the weekly matrix (upload `mutants.out` with `if: always()`) and the
      ratchet job. The PR job reports "no mutable lines" and passes only when
      `--list --file <file> --in-diff` prints nothing for every baselined file.
- [ ] **Step 6:** Commit.

### Task 3: Baselines for the M2 files

**Files:**

- Create: `eval/mutation-baseline/{limits,checkpoint,wal_probe,wal_recovery,turn,wal_header,wal_accounting}.tsv`

- [ ] **Step 1:** Dispatch the full run on a named `main` commit. Record the commit, counts
      and durations in the README. A shard with a timeout is retried once; if it times out
      again, file it as a defect and do not baseline that file.
- [ ] **Step 2:** `record` one baseline per file and commit them unchanged.
- [ ] **Step 3:** Classify each row. `gap`: a test can kill it. `equivalent`: state why the
      behavior is identical. `accepted`: state why it is not worth a test.
- [ ] **Step 4:** A second reviewer approves every row, `gap` included, and is named in
      `approved_by`.
- [ ] **Step 5:** `check` passes on the recorded run; commit.

### Task 4: Limits and budgets

**Files:**

- Modify: `Cargo.toml`, `Cargo.lock`, `src/store/ladybug.rs` (one top-level
  `#[cfg(test)] mod limits_properties;`), `eval/registry.json`,
  `.github/workflows/test-strength.yml`
- Create: `src/store/ladybug/limits_properties.rs`

**Interfaces:**

- Consumes from `super::limits`: `parse_write_queue_wait_ms`, `resolve_store_limits`,
  `would_exceed_cap`, `write_timeout`, `WriteTimeoutEnvGuard`, `estimate_field_row_bytes`,
  `estimate_bulk_delete_bytes`, `estimate_maintenance_wal_bytes`, `size_cap_backstop`,
  and the constants `MAX_WRITE_BUDGET_SECS`, `MIN_BUFFER_POOL_BYTES`,
  `ENGINE_MIN_DB_BYTES`, `MAX_POWER_OF_TWO_U64`, `ROW_OVERHEAD_BYTES`.

- [ ] **Step 1: Pin timeout parsing** with a table test through `WriteTimeoutEnvGuard`:
      `""`, `"0"`, `"-1"`, `" 45 "` give 30 s; `"45"` and `"+45"` give 45 s; `u64::MAX` as
      text gives `MAX_WRITE_BUDGET_SECS`.
- [ ] **Step 2: Control (E4), before any property.** A plain test builds `(cap - i, i,
cap)` with `0 < i <= cap`, uses a `TestRunner` with a deterministic RNG and
      `failure_persistence: None`, runs it against the wrong oracle
      `current.saturating_add(incoming) >= cap`, and asserts `Err(TestError::Fail(..))`. It
      writes nothing under `proptest-regressions/`.
- [ ] **Step 3: Write the properties.**

```rust
// parse_write_queue_wait_ms: result in 1..=60_000; a string whose trim() parses as a
//   positive u64 n (leading '+' allowed) gives n.min(60_000); everything else (None,
//   blank, 0, negative, non-numeric, above u64::MAX) gives 250
// resolve_store_limits: pool == 0 || pool >= MIN_BUFFER_POOL_BYTES;
//   cap == the env value if it is non-blank and valid, else configured, else 0;
//   notes is empty iff no non-blank env value fails to parse and the pool before the
//   floor was not in 1..MIN_BUFFER_POOL_BYTES
// size_cap_backstop(cap, current): None iff cap == 0; else Some(b) with b a power of two,
//   ENGINE_MIN_DB_BYTES <= b <= MAX_POWER_OF_TWO_U64,
//   b >= cap.max(current).min(MAX_POWER_OF_TWO_U64)
// would_exceed_cap(c, i, cap) == (cap != 0 &&
//   c.checked_add(i).map_or(cap < u64::MAX, |s| s > cap))
// estimate_field_row_bytes(f) == f.len-sum saturating-added to ROW_OVERHEAD_BYTES
// estimate_maintenance_wal_bytes(f, rows)
//   == ROW_OVERHEAD_BYTES.saturating_mul(rows.max(1) as u64) saturating-added to f.len-sum
// estimate_bulk_delete_bytes(f, r, e)
//   == ROW_OVERHEAD_BYTES.saturating_mul(r.saturating_add(e).max(1))
//      saturating-added to f.len-sum
```

- [ ] **Step 4:** CI green; the `Cargo.lock` diff is one edge and no new `[[package]]`. Add
      suite `store-test-strength` to `eval/registry.json` with these test names and
      `--test-threads=1`. In `test-strength.yml`, run
      `bash scripts/remediation-eval.sh store-test-strength` on PRs (256 cases) and weekly with
      `PROPTEST_CASES=10000` (E4).
- [ ] **Step 5:** Kill each `gap` row in `limits.tsv` with a named test, shrink the
      baseline, commit.

### Task 5: WAL scanner

**Files:**

- Modify: `src/store/wal_accounting.rs` test module, `eval/registry.json`,
  `eval/mutation-baseline/wal_accounting.tsv`

- [ ] **Step 1: Pin the counter semantics:** `scan_wal(&wal(true, &[0xAA]))` has
      `tail == WalTail::Corrupt`, `verified_frames == 1`, `frames_parsed == 0`.
- [ ] **Step 2: Write the properties** over arbitrary bytes and over WALs built with the
      existing `wal(checksums, types)` helper, then truncated or altered. The checksums-on and
      byte-flip properties start from `wal(true, types)` with 1 to 8 types drawn from
      `KNOWN_RECORD_TYPES`, assert a clean parse before altering, and XOR with a non-zero mask:

```rust
// never panics, for any bytes and cap
// tail != Corrupt && checksums on  => verified_frames == frames_parsed
// always                           => verified_frames <= frames_parsed + 1
// readable header                  => oversized == (bytes.len() as u64 > cap)
// flipping a payload byte of a checksummed WAL with n >= 1 frames
//                                  => tail == Corrupt && verified_frames < n
```

- [ ] **Step 3:** A property that fails on current code is a finding: keep the shrunk
      input, file it, and follow R7.
- [ ] **Step 4:** Kill the `gap` rows in `wal_accounting.tsv`, commit any
      `proptest-regressions` file a finding created, add the test names to suite
      `store-test-strength`, commit.

### Task 6: Fuzz targets

**Files:**

- Create: `fuzz/Cargo.toml` (own `[workspace]`; `[package.metadata] cargo-fuzz = true`;
  `check-cfg = ['cfg(kani)']` under `[lints.rust] unexpected_cfgs`;
  `libfuzzer-sys = "=0.4.13"`; one `[[bin]]` per target with `test`, `doc` and `bench` off),
  `fuzz/Cargo.lock`, `fuzz/rust-toolchain.toml`, `fuzz/src/lib.rs`,
  `fuzz/src/store/mod.rs`, `fuzz/fuzz_targets/{canary,wal_scan,shell_exemption}.rs`,
  `fuzz/seeds/{wal_scan,shell_exemption}/`
- Modify: `.github/workflows/test-strength.yml`, `.github/workflows/ci.yml` (audit job),
  `.gitignore` (`fuzz/target/`, `fuzz/corpus/`, `fuzz/artifacts/`),
  `scripts/check-staged-quality.sh`, `scripts/test-staged-quality.sh`

**Interfaces:**

- `fuzz/src/lib.rs`: `#[path = "../../src/formal_kernel.rs"] pub mod formal_kernel;` and
  `pub mod store;`. `fuzz/src/store/mod.rs`: `pub mod wal_header;` and
  `pub mod wal_accounting;`, each by `#[path = "../../../src/store/<name>.rs"]`.
- CI reads `channel` from `fuzz/rust-toolchain.toml`, installs it with
  `rustup toolchain install "$channel" --profile minimal` and exports `RUSTUP_TOOLCHAIN`.
- Run from the repository root, after `mkdir -p fuzz/corpus/<target>`:
  `cargo fuzz run <target> fuzz/corpus/<target> fuzz/seeds/<target> -- -max_total_time=<60|1800>`.
  Canary: `cargo fuzz run canary fuzz/corpus/canary -- -runs=1 -max_total_time=30`.

- [ ] **Step 1: Canary (E5) first.** It panics with `canary tripped` on any input. The job
      succeeds only if an artifact exists under `fuzz/artifacts/canary/` and the log contains
      that text, so a build failure does not count. Pin the dated nightly here.
- [ ] **Step 2: `wal_scan`,** two modes chosen by the first byte: raw bytes into
      `scan_wal_with_cap`; or bytes turned into frame types and payloads framed with a valid
      header and `wal_checksum` trailers, so frame validation is reached. Assert the Task 5
      invariants.
- [ ] **Step 3: `shell_exemption`:** UTF-8 input into `evaluate_shell_exemption`. Assert no
      panic, and `false` for an input that does not start with `{` after trimming and contains
      a backtick, `$(`, `>` or `<`. The depth limit is already tested by
      `shell_exemption_json_depth_limit_fails_closed` in `tests/lean_parity_test.rs`. Seeds:
      the payload shapes in that file and one JSON value nested 65 deep.
- [ ] **Step 4:** Extend the standalone-workspace allowlist to `fuzz/` with its test, confirm
      `staged-production` stays green on changed `fuzz/` files under 1.100.0, and add
      `cargo audit --file fuzz/Cargo.lock` to the audit job.
- [ ] **Step 5:** The PR job (canary, then 60 s per target) runs when a PR changes
      `src/store/wal_accounting.rs`, `src/store/wal_header.rs`, `src/formal_kernel.rs`,
      `fuzz/**` or `test-strength.yml`; nightly runs canary and 1800 s per target. A crash
      uploads the artifact and becomes a unit test before any fix.
- [ ] **Step 6:** Commit.

### Task 7: Identity and migration, and the cost report

After M3b-2, add fuzz targets for `src/store/ladybug/migration/codec.rs`, as section 7 of the
M3 plan describes, with the canary and seeds rules of Task 6.

**Files:**

- Create: baselines for `identity.rs` and each file under `migration/`
- Modify: `.github/workflows/test-strength.yml`

- [ ] **Step 1:** Run `python3 -I scripts/verify-store-split.py layout --root .` and take the
      production files `identity.rs` and `migration/**/*.rs` under `src/store/ladybug/` (not
      `ladybug.rs`, not `#[cfg(test)]` modules). Baseline and classify them as in Task 3.
- [ ] **Step 2:** Properties, added to suite `store-test-strength`:
      `needs_primary_key_rebuild(cols)` is `false` only when exactly one column is a primary key
      and it is named `id`. The `EmbeddingIdentityRefusal` property lives in
      `identity_properties.rs` (M3 plan, section 7).
- [ ] **Step 3:** Report catch rate per file and job durations against E6. The owner
      decides whether any job becomes required.
