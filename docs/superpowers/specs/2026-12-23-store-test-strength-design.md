# Store test strength: mutation, property and fuzz testing

Status: draft for review. Relates to the store module split (#858); it is not part of any
move slice.

## 1. Problem

The split is proved by move conservation, which shows code did not change. It does not
show how well that code is tested. The repository has Kani proofs in
`src/formal_kernel.rs`, but no mutation tool, no property tests and no fuzz targets. The
M2 mutation evidence is nine hand-picked faults.

## 2. Scope

| In                                                                                                                                          | Out                                                                                         |
| ------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| Mutation: `src/store/ladybug/{limits,checkpoint,wal_probe,wal_recovery,turn}.rs`, `src/store/{wal_header,wal_accounting}.rs`                | Any change inside a move PR                                                                 |
| Properties: limit resolution and cap arithmetic, `scan_wal_with_cap`                                                                        | Any production code change                                                                  |
| Fuzzing: `scan_wal_with_cap`, `evaluate_shell_exemption` (parses a caller-supplied payload to decide whether an action skips the task gate) | The database engine's C++ replayer                                                          |
| `identity.rs` and `migration/`, each file after its slice merges; fuzzing `migration/codec.rs`                                              | `read_header` as a fuzz target: its tests already cover each length boundary and flag value |

## 3. Requirements

- **R1** A mutation run over every in-scope file, reproducible in CI, with no change to
  `Cargo.toml` for the tool itself.
- **R2** A ratchet: a change may not add a missed mutant to a file with a recorded
  baseline.
- **R3** A truncated, crashed or resource-starved run is an error, never a pass.
- **R4** Property tests for the pure functions in section 2.
- **R5** Fuzz targets built from the production source files, with no new production
  library target.
- **R6** Each tool has a deterministic negative control.
- **R7** Production code does not change. A defect any tool finds is fixed in its own
  change, with the failing input as a test first.
- **R8** New CI jobs are not required checks until an owner changes the ruleset. The
  ratchet's own unit tests run in a job that already feeds a required check.

## 4. Tools, versions and budgets (owner approval at G0)

| Item                   | Value                                                                                            |
| ---------------------- | ------------------------------------------------------------------------------------------------ |
| `cargo-mutants`        | 27.1.0, pinned CI install                                                                        |
| `proptest`             | 1.12.0 dev-dependency, `default-features = false`, `features = ["std"]`; already in `Cargo.lock` |
| `cargo-fuzz`           | 0.13.2, `cargo install --locked` in CI                                                           |
| `libfuzzer-sys`        | 0.4.13, in the separate `fuzz/` workspace only                                                   |
| Fuzzing toolchain      | one dated nightly in `fuzz/rust-toolchain.toml`; the repository stays on 1.100.0                 |
| Schedule               | full mutation weekly; fuzzing nightly; changed-lines mutation and short fuzzing on PRs           |
| PR budget              | added wall clock at most 20 minutes                                                              |
| Weekly mutation budget | at most 3 hours wall clock and 12 runner-hours                                                   |

## 5. Evals (registered before any test is written)

| ID  | Measure                                   | Pass                                                                                                                                                                                 | Negative control (deterministic)                                                                              |
| --- | ----------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------- |
| E1  | The mutation pipeline reports a weak test | A fixture crate with one deliberately weak test yields a named missed mutant                                                                                                         | The same fixture with the strong test yields none                                                             |
| E2  | Ratchet                                   | No missed mutant beyond the baseline, no timeout, and outcomes add up to the listed mutant count                                                                                     | Unit fixtures: extra missed mutant exits 1; short count, timeout, absent file or an out-of-memory log exits 2 |
| E3  | Baseline quality                          | Every entry is `gap`, `equivalent` or `accepted`, with a reason and an approver; no `gap` remains in `limits` or `wal_accounting` at M3 exit, and the owner reviews the others at G4 | An `unclassified` or unapproved entry fails                                                                   |
| E4  | Properties                                | 256 cases per PR, 10000 weekly                                                                                                                                                       | A test drives the runner over a wrong `>=` oracle with inputs built on the boundary and asserts that it fails |
| E5  | Fuzzing                                   | 60 s per target on PRs and 1800 s nightly without a crash                                                                                                                            | A `canary` target that panics on its first input leaves a crash artifact containing its own message           |
| E6  | Cost                                      | Within the budgets in section 4                                                                                                                                                      | Measured from job durations before the matrix is fixed                                                        |

**Baselines.** A file's baseline is the first complete mutation run at a named commit of
`main`, committed before tests are added for that file. It holds missed mutants only and
only shrinks. Timeouts are never baselined: a timeout is retried once, then filed as a
defect. A file is baselined only once the split has finished placing code in it.

**Anti-gaming.** No property is weakened to pass without recording the input that broke
it. No file or function is excluded from mutation without a reason in the configuration.
A filter that matches zero tests is a failure. The approver column makes
self-classification visible in review; it does not prevent it.

## 6. Gates

| Gate | Condition                                                                        |
| ---- | -------------------------------------------------------------------------------- |
| G0   | Owner approves this spec, including every value in section 4                     |
| G1   | E1 and E2 controls pass; mutant counts and per-mutant time measured (E6)         |
| G2   | Baselines for the M2 files committed and classified                              |
| G3   | Properties and fuzz targets merged with their controls                           |
| G4   | `identity.rs` and `migration/` covered; owner decides on making any job required |

## 7. Facts the design depends on

- Store tests must run with `--test-threads=1`: parallel runs exhaust the mmap budget
  (`.github/workflows/ci.yml`, test shards). Under mutation such a crash would score as a
  caught mutant, hence R3.
- In `scan_wal_with_cap`, `verified_frames` is counted before the record type is checked,
  so on a corrupt tail it can exceed `frames_parsed` by one. `proved_commit` rejects a
  corrupt tail, so this is counter semantics, not a defect.
- `wal_checksum` reads words in native byte order, matching the engine. Properties and
  fuzzing run on little-endian x86-64 Linux only.
