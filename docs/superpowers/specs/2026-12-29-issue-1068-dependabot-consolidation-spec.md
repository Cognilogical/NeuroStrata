# 2026-12-29 - Issue #1068 Dependabot Consolidation Dispositions

> **Baseline**: `Cognilogical/NeuroStrata` `main` @ `59da7ae5aa9693311d25f3b19df312537b44a1c8`
> **Issue**: #1068 - consolidate the 2026-12-28 `cargo-patch` Dependabot arrival (17 of 26 pending here) and its 2026-12-29 npm addendum (1 pending item, 1 accepted divergence)
> **Prior records**: #1031 (still owns `tokio` 1.54.2), #966 (2026-12-23 census), #339 (tracked upgrade dispositions)
> **Gate**: `tests/dependency_tracked_upgrades.rs` (`dependency-issue-1068` eval suite)
> **Status**: owner ruling R-1 confirmed - take Group A except `zstd`, take Group B, take Group D, defer `zstd` and Group C, accept the TypeScript 7.x divergence, leave `tokio` to #1031.

---

## Disposition summary

| Group | Disposition | Recorded effect |
| --- | --- | --- |
| Group A | **Landed** (10 crates) / **Deferred** (`zstd 0.14.6`) | Root and `ontobug` compatible patch updates land in `Cargo.lock` only; `zstd 0.14.6` stays deferred behind the `lbug 0.24.1` zstd 1.5.7 guard |
| Group B | **Landed** | All five direct `rudof` family crates resolve at exactly `0.3.53` |
| Group C | **Deferred** | `openssl 0.10.83` stays off; `openssl 0.10.82`, `openssl-sys 0.9.118`, `openssl-src 300.6.1+3.6.3` remain locked |
| Group D | **Landed** | `@types/node` `26.6.12` in `plugins/claude` and `plugins/openclaw` lockfiles; upstream `plugins/hermes` was renamed to `plugins/kiro` and already locks `26.6.12` |
| TypeScript 7.x divergence | **Accepted** | This tree keeps `~6.0.3` in manifests and `6.0.3` in lockfiles; no major-version manifest change is taken here |
| #1031 tokio | **Excluded** | `tokio` 1.54.2 stays tracked in #1031 alone; this lock stays at `tokio 1.54.1` |

---

## Group A - compatible Cargo updates (10 taken, 1 deferred)

All 11 items have manifest requirements that already admit the proposed version, so the taken updates are `Cargo.lock`-only. One commit carries Group A; no other group is mixed into it.

| Crate | Manifest | Requirement | Locked at baseline | Target | Disposition |
| --- | --- | --- | --- | --- | --- |
| `fastembed` | `Cargo.toml` | `7` | `7.8.0` | `7.8.2` | **Landed** (Group A) |
| `tracing` | `Cargo.toml`, `crates/neurostrata-wasm/Cargo.toml` | `0.1` | `0.1.44` | `0.1.45` | **Landed** (Group A) |
| `tracing-subscriber` | `Cargo.toml` | `0.3` | `0.3.23` | `0.3.24` | **Landed** (Group A) |
| `chrono` | `Cargo.toml` | `0.4.45` | `0.4.45` | `0.4.46` | **Landed** (Group A) |
| `tree-sitter` | `Cargo.toml` | `0.27.1` | `0.27.2` | `0.27.3` | **Landed** (Group A) |
| `libc` | `Cargo.toml` | `0.2` | `0.2.191` | `0.2.192` | **Landed** (Group A) |
| `tar` | `Cargo.toml` | `0.4` | `0.4.46` | `0.4.47` | **Landed** (Group A) |
| `zstd` | `Cargo.toml` | `0.14` | `0.14.4` | `0.14.6` | **Deferred** |
| `notify` | `Cargo.toml` | `9.0` | `9.0.0` | `9.0.1` | **Landed** (Group A) |
| `rand` | `Cargo.toml` | `0.10` | `0.10.4` | `0.10.5` | **Landed** (Group A) |
| `thiserror` | `crates/ontobug/Cargo.toml` | `2` | `2.0.21` | `2.0.24` | **Landed** (Group A) |

Resolver-required duplicate rules:

- `rand` moves only `0.10.4 -> 0.10.5`; the allowed locked set is exactly `0.8.8`, `0.9.5`, `0.10.5`.
- `thiserror` moves only the 2.x line; the allowed locked set is exactly `1.0.69` and `2.0.24`.
- `thiserror-impl` accompanies it at `2.0.24`; the allowed locked set is exactly `1.0.69` and `2.0.24`.
- `tracing-attributes` may move only if the resolver requires it; unrelated spanning-range churn (`windows-sys`, `thiserror` 1.x, `sha2`, `getrandom`, and the like) is restored from `HEAD` rather than kept.
- `tree-sitter 0.27.3` no longer requests `preserve_order` for its build script, so `serde_json 1.0.157` keeps its version but drops the `foldhash` and `indexmap` dependency edges; this is dependency-edge fallout, not a `serde_json` version or source change.

`zstd 0.14.6` is **Deferred** (see Guard invariants and Follow-up tracks; tracked as neurostrata-xvm5).

---

## Group B - rudof family (5 taken, at 0.3.53)

The five direct dependencies of `crates/ontobug` move together in one lockfile-only commit. The family's current line is `0.3.53` for all five direct crates; a mixed family is not accepted.

| Crate | Manifest | Requirement | Locked at baseline | Target | Disposition |
| --- | --- | --- | --- | --- | --- |
| `rudof_rdf` | `crates/ontobug/Cargo.toml` | `0.3.21` | `0.3.42` | `0.3.53` | **Landed** (Group B) |
| `rudof_iri` | `crates/ontobug/Cargo.toml` | `0.3.21` | `0.3.44` | `0.3.53` | **Landed** (Group B) |
| `shacl` | `crates/ontobug/Cargo.toml` | `0.3.42` | `0.3.42` | `0.3.53` | **Landed** (Group B) |
| `shex_ast` | `crates/ontobug/Cargo.toml` | `0.3.21` | `0.3.42` | `0.3.53` | **Landed** (Group B) |
| `shex_validation` | `crates/ontobug/Cargo.toml` | `0.3.21` | `0.3.42` | `0.3.53` | **Landed** (Group B) |

Upstream `main` raised the `shacl` manifest floor from `0.3.21` to `0.3.42` mid-PR; `^0.3.42` admits `0.3.53` and the locked version is unchanged.

Allowed transitive family names confined to this commit: `mie`, `prefixmap`, `rbe`, `rudof_config`, `rudof_typing`, `rudof_viz`, `shape_path`, `rudof_rdf_sink`, and `sparql_service`. If `0.3.53` cannot resolve for any direct crate, stop and report the resolver error; do not manufacture a mixed family.

---

## Group C - OpenSSL (1 deferred)

| Crate | Manifest | Requirement | Locked at baseline | Target | Disposition |
| --- | --- | --- | --- | --- | --- |
| `openssl` | `Cargo.toml` | `0.10.82` (`vendored`) | `0.10.82` | `0.10.83` | **Deferred** |

`openssl 0.10.83` moves `openssl-sys` to `^0.9.119`, which moves the vendored optional build dependency `openssl-src` from `^300.2.0` to `^400.0.1`; the fork lock resolves it as `openssl-src 4.1.0` (`400.1.0+4.1.0`). This tree locks `openssl 0.10.82`, `openssl-sys 0.9.118`, and `openssl-src 300.6.1+3.6.3`. Taking 0.10.83 therefore moves vendored `openssl-src 3.6.3 -> 4.1.0` (OpenSSL 3.6 -> OpenSSL 4.1), not just a crate patch. Two additional consumers matter: `native-tls` 0.2.18 (via `ureq` 3.5.2 on non-Windows/non-Apple targets) and `lbug` 0.24.1, whose build script emits link directives for `libssl`/`libcrypto` on every target. Group C stays **Deferred** until the OpenSSL 4.1 cross-platform evaluation track closes.

---

## Group D - plugin @types/node (1 pending npm item)

| Directory | Package | Manifest requirement | Locked at baseline | Target | Disposition |
| --- | --- | --- | --- | --- | --- |
| `plugins/claude` | `@types/node` | `^26.6.6` | `26.6.6` | `26.6.12` | **Landed** (Group D) |
| `plugins/kiro` | `@types/node` | `^26.6.6` | `26.6.12` | `26.6.12` | **Already at target** (main) |
| `plugins/openclaw` | `@types/node` | `^26.6.6` | `26.6.6` | `26.6.12` | **Landed** (Group D) |

Upstream `main` renamed `plugins/hermes` to `plugins/kiro` (and split out `plugins/nous-hermes`) while this branch was open; `plugins/kiro/package-lock.json` already locks `@types/node` `26.6.12`. On current main, Group D therefore changes only `plugins/claude/package-lock.json` and `plugins/openclaw/package-lock.json`: `@types/node` moves `26.6.6 -> 26.6.12`. Each `package.json` keeps `devDependencies["@types/node"] == "^26.6.6"`, each lockfile keeps `node_modules/typescript` at `6.0.3`, and plugin `dist/` stays byte-identical. The eval test asserts all three target directories (`plugins/claude`, `plugins/kiro`, `plugins/openclaw`) at `@types/node 26.6.12`.

---

## TypeScript 7.x divergence

The fork's manifests require `^7.0.2` and its npm dev group proposes `7.0.2 -> 7.1.2`. This repository's plugin manifests require `~6.0.3` and lock `6.0.3`. The fork target is not expressible in lockfiles alone: taking it requires a major-version manifest decision in three `package.json` files. The divergence is **Accepted**: this tree stays on `~6.0.3` and lock `6.0.3`; it is recorded here rather than counted as pending, and no manifest change is made by #1068. Fork-only `/web-ui` npm updates are not applicable because this repository has no `web-ui` tree.

---

## Already-current crates (9, no action)

These nine of the 26 cargo-patch items already sit at the proposed version on this baseline; #1068 makes no change to them.

| Crate | Proposed by fork PR | Locked on main | Disposition |
| --- | --- | --- | --- |
| `clap` | `4.6.10` | `4.6.10` | **No action** |
| `serde` | `1.0.230` | `1.0.230` | **No action** |
| `serde_json` | `1.0.157` | `1.0.157` | **No action** |
| `anyhow` | `1.0.105` | `1.0.105` | **No action** |
| `toml` | `1.2.3+spec-1.1.0` | `1.2.3+spec-1.1.0` | **No action** |
| `uuid` | `1.29.3` | `1.29.3` | **No action** |
| `ignore` | `0.4.35` | `0.4.35` | **No action** |
| `regex` | `1.13.2` | `1.13.2` | **No action** |
| `reasonable` | `0.5.0-a2` | `0.5.0-a2` | **No action** |

`toml` is the 1.x line; its locked version is 1.2.3+spec-1.1.0.

---

## Excluded: #1031 tokio

`tokio` 1.54.2 does not appear in the 2026-12-28 arrival and remains tracked in #1031 alone. This issue and its commits do not change `tokio`; the lock stays at `tokio 1.54.1` until #1031 addresses the federation test fixtures. No commit or eval under #1068 may move `tokio`.

---

## Guard invariants

Exact locked versions that must not move under #1068:

- `zstd 0.14.4`
- `zstd-safe 8.3.0`
- `zstd-sys 2.1.3+zstd.1.5.7`
- `openssl 0.10.82`
- `openssl-sys 0.9.118`
- `openssl-src 300.6.1+3.6.3`
- `lbug 0.24.1`
- `tokio 1.54.1`

Why `zstd 0.14.6` is deferred: `zstd 0.14.6` requires `zstd-safe ^8.5.0`, which requires `zstd-sys ^2.2.1` (building `zstd 1.6.0`). `lbug 0.24.1` bundles its own static `zstd 1.5.7`, and `scripts/check-zstd-match.py` fails on a mismatch between the `zstd-sys` build and the zstd `lbug` bundles. Taking `zstd 0.14.6` while `lbug 0.24.1` is pinned would therefore ship two different zstd releases in one binary (mixing duplicated `ZSTD_*` symbols). The lock must stay on `zstd 0.14.4` / `zstd-safe 8.3.0` / `zstd-sys 2.1.3+zstd.1.5.7` until the next `lbug` upgrade moves its bundled zstd to 1.6.0. Tracked as neurostrata-xvm5.

Why `openssl 0.10.83` is deferred: `openssl 0.10.83` requires `openssl-sys ^0.9.119`, which requires `openssl-src ^400.0.1`; the vendored build moves vendored `openssl-src 3.6.3 -> 4.1.0`, that is from `openssl-src 300.6.1+3.6.3` (OpenSSL 3.6.3) to `openssl-src 4.1.0` (OpenSSL 4.1.0). That is an OpenSSL major-version build change across every CI platform, not a lockfile-only patch. Tracked as neurostrata-avze.

---

## Acceptance criteria

- The decision record covers Groups A, B, C, and D, all 17 pending Cargo items (11 in Group A with 10 taken and `zstd` deferred, 5 taken in Group B, 1 deferred in Group C), the 1 pending npm item in Group D, the accepted TypeScript 7.x divergence, the 9 already-current crates, the #1031 `tokio` exclusion, exact target versions, guard invariants, disposition failure witnesses, follow-up tracks, and the eval/test evidence requirements. Main task neurostrata-frg7; follow-ups neurostrata-xvm5 and neurostrata-avze.
- Group A lands in one `Cargo.lock`-only commit using only `cargo update -p <package> --precise <version>` for `fastembed 7.8.2`, `tracing 0.1.45`, `tracing-subscriber 0.3.24`, `chrono 0.4.46`, `tree-sitter 0.27.3`, `libc 0.2.192`, `tar 0.4.47`, `notify 9.0.1`, `rand@0.10.4 -> 0.10.5`, and `thiserror@2.0.21 -> 2.0.24` (plus resolver-required `thiserror-impl@2.0.21 -> 2.0.24`), with no unrelated spanning-range churn and no guard movement.
- Group B lands in one `Cargo.lock`-only commit with all five direct crates at exactly `0.3.53`, changed package names confined to the family allowlist, and no unrelated lock churn.
- Group D lands lockfile-only changes for `plugins/claude` and `plugins/openclaw` on current main (`plugins/hermes` became `plugins/kiro` upstream, already at `26.6.12`); manifests keep `^26.6.6`, TypeScript stays `6.0.3`, plugin `dist/` stays byte-identical, and the eval test asserts `plugins/claude`, `plugins/kiro`, and `plugins/openclaw`.
- No commit changes a manifest requirement, source file, or lockfile entry outside its group; versions and checksums are never hand-edited; `tokio` and every guard invariant above stay exact.
- Offline tests read committed `HEAD` via existing helpers and make no network or package-manager subprocess calls. Commit each lockfile change before running the eval test that judges it.
- `eval/registry.json` contains suite `dependency-issue-1068` with the command below, the five exact test names, and `thresholds: {"ignored": 0}`; `bash scripts/remediation-eval.sh --check-names` exits 0.
- Task 1 RED evidence on its committed head: `cargo test --offline --locked --test dependency_tracked_upgrades issue_1068_ -- --test-threads=1` reports 2 passed, 3 failed (Group A, B, D red; guard and disposition green); `bash scripts/remediation-eval.sh dependency-issue-1068` exits nonzero because those three assertions are red. Tests are not weakened to obtain RED.
- Final GREEN evidence after Tasks 2-4: the same test command passes 5 of 5; `bash scripts/remediation-eval.sh dependency-issue-1068` exits 0 with PASS, zero failed, and zero ignored; `bash scripts/remediation-eval.sh --check-names` exits 0.

---

## Failure witnesses

Each disposition has an offline witness that fails if the state drifts, plus the guard script witnesses for the deferred items.

| Surface | Failure witness |
| --- | --- |
| Group A | `issue_1068_group_a_compatible_cargo_updates_are_locked` fails if any of the ten target versions is absent, if `rand` loses `0.8.8` or `0.9.5` or keeps `0.10.4`, if `thiserror` or `thiserror-impl` loses `1.0.69` or misses `2.0.24`, or if any unexpected duplicate version appears. |
| Group B | `issue_1068_group_b_rudof_family_is_at_0_3_53` fails if any of the fourteen direct and transitive family crates (`rudof_rdf`, `rudof_iri`, `shacl`, `shex_ast`, `shex_validation`, `mie`, `prefixmap`, `rbe`, `rudof_config`, `rudof_typing`, `rudof_viz`, `shape_path`, `rudof_rdf_sink`, `sparql_service`) is not exactly `0.3.53` (including a mixed 0.3.50/0.3.53 family). |
| Group C | `issue_1068_guarded_upgrades_stay_deferred` fails if `openssl` moves from `0.10.82`, `openssl-sys` from `0.9.118`, or `openssl-src` from `300.6.1+3.6.3` (for example a move to `0.10.83` / `4.1.0`). |
| Group D | `issue_1068_group_d_plugin_node_types_are_at_26_6_12` fails if any of the three plugin lockfiles (`plugins/claude`, `plugins/kiro`, `plugins/openclaw`) lacks `node_modules/@types/node` version `26.6.12`, if its lock's `node_modules/typescript` is not `6.0.3`, or if its `package.json` devDependency `@types/node` is not `^26.6.6`. |
| Disposition record | `issue_1068_disposition_record_names_all_groups` fails if the committed spec is missing a group heading, a disposition row, a required crate/version pairing, an already-current row, an exact guard string, or a required explanation string. |
| `zstd` guard | `issue_1068_guarded_upgrades_stay_deferred` fails if `zstd`, `zstd-safe`, `zstd-sys`, or `lbug` moves; `python3 scripts/check-zstd-match.py --root .` fails if `zstd-sys` builds a zstd other than the `zstd 1.5.7` bundled by `lbug 0.24.1`, and `python3 -I scripts/test_check_zstd_match.py` covers that script. |
| `#1031` `tokio` | `issue_1068_guarded_upgrades_stay_deferred` fails if `tokio` is anything other than `1.54.1`. |

A red test on the Task 1 head is the expected pre-landing witness for Group A, Group B, and Group D; it turns green only on the commit that lands the matching group. The guard and disposition tests are green from Task 1 onward and fail on any guard or record drift. These assertions pin the current issue #1068 state; future dependency upgrades update the assertions and this record together.

---

## Follow-up tracks (neurostrata-xvm5 and neurostrata-avze)

| Track | Trigger and acceptance | Owner surface |
| --- | --- | --- |
| `zstd` re-evaluate with next `lbug` upgrade | Re-evaluate `zstd 0.14.6` when a next `lbug` release bundles zstd 1.6.0 (matching `zstd-sys ^2.2.1`), or when `lbug 0.24.1` is replaced by a release compatible with `zstd-safe ^8.5.0`; accept only after `scripts/check-zstd-match.py` passes with the same zstd on both sides and the `issue_1068_guarded_upgrades_stay_deferred` guard is updated in the same lockfile commit. | `lbug` upgrade / dependency owner |
| OpenSSL 4.1 cross-platform evaluation | Evaluate `openssl 0.10.83` / `openssl-sys 0.9.119` / vendored `openssl-src 4.1.0` for build and behavior on every CI platform, covering the root vendored `openssl` dependency, `native-tls` via `ureq` on non-Windows/non-Apple targets, and `lbug`'s `libssl`/`libcrypto` link directives; accept only with green CI on each platform and the guard updated in the same lockfile commit. | Security / cross-platform CI owner |
| `#1031` `tokio` | Keep `tokio` 1.54.2 tracked in #1031 until its federation test fixture issue is resolved; do not fold it into #1068. | #1031 owner |

---

## Branch, commit, and PR conventions

- Worktree: `/Users/neo/Build/ns-1068-dependabot-plan`; baseline `cognilogical/main` @ `59da7ae5aa9693311d25f3b19df312537b44a1c8`.
- Branch: `chore/deps-1068-dependabot-consolidation` (`<type>/<scope>-<issue>-<slug>`).
- Commits: Conventional Commits `<type>(<scope>): <lowercase imperative summary>`, including `(#1068)` in the subject or body where relevant. Planned commits: `docs(plan): define issue #1068 milestone execution plan`, `docs(spec): define issue #1068 dependency consolidation and eval contract`, `test(deps): add issue #1068 offline eval gate`, `chore(deps): bump compatible cargo patch group (#1068)`, `chore(deps): bump rudof family lockfile (#1068)`, `chore(deps): bump plugin @types/node lockfiles (#1068)`, and `docs(deps): finalize issue #1068 dispositions and eval record (#1068)`; later fixes use `fix(deps):`, `fix(test):`, or `docs(deps):` as appropriate.
- One group per commit; no group is mixed into another group's diff.
- Draft PR only at Task 6: `chore(deps): consolidate issue #1068 Dependabot updates` from `pratik-saptarshi:chore/deps-1068-dependabot-consolidation` into `Cognilogical/NeuroStrata:main`, opened as draft. No merge, no approval, no closing of #1068, and no push before Task 6.

---

## Eval and test evidence requirements

- Registered suite: `dependency-issue-1068` in `eval/registry.json`, command `cargo test --locked --test dependency_tracked_upgrades issue_1068_ -- --test-threads=1`, exact tests `issue_1068_group_a_compatible_cargo_updates_are_locked`, `issue_1068_group_b_rudof_family_is_at_0_3_53`, `issue_1068_group_d_plugin_node_types_are_at_26_6_12`, `issue_1068_guarded_upgrades_stay_deferred`, `issue_1068_disposition_record_names_all_groups`, thresholds `{"ignored": 0}`.
- Tests are offline: they read committed `HEAD` through existing helpers, use no network or package-manager calls, and assert exact locked versions and allowed duplicate sets. They are discoverable by filter `issue_1068_`.
- RED evidence on the committed Task 1 head:
  - `cargo test --offline --locked --test dependency_tracked_upgrades issue_1068_ -- --test-threads=1` -> 2 passed, 3 failed (Group A, Group B, Group D fail; guard and disposition pass).
  - `bash scripts/remediation-eval.sh --check-names` -> exits 0.
  - `bash scripts/remediation-eval.sh dependency-issue-1068` -> exits nonzero because those three assertions are red; capture the key failing output.
- GREEN evidence after Tasks 2-4 and finalization: the same offline test command passes all five; `bash scripts/remediation-eval.sh dependency-issue-1068 --json <path>` exits 0 with PASS and zero ignored; full local gates include `cargo test --offline --locked --test dependency_tracked_upgrades -- --test-threads=1`, `cargo check --offline --locked --workspace --all-targets`, `python3 -I scripts/test_check_zstd_match.py`, `python3 scripts/check-zstd-match.py --root .` (prints `zstd-match: OK`, zstd 1.5.7 on both sides), plugin drift/core/typecheck/tests, and `git diff --check`.
- Finalized disposition record (Task 5) states the landed versions for Group A (10), Group B (5), and Group D (1); deferred `zstd 0.14.6` with the `lbug` zstd 1.5.7 guard; deferred OpenSSL `0.10.83` / vendored `4.1.0`; accepted TypeScript 7.x divergence; untouched #1031 `tokio` and the 9 already-current crates; and follow-up tracking for `zstd` re-evaluation with the next `lbug` upgrade and OpenSSL 4.1 cross-platform evaluation (main task neurostrata-frg7; follow-ups neurostrata-xvm5 and neurostrata-avze).

---

## Final execution record

Recorded at Milestone M4 (Task 5) on branch `chore/deps-1068-dependabot-consolidation`, based on `59da7ae5aa9693311d25f3b19df312537b44a1c8`.

| Step | Commit | Effect |
| --- | --- | --- |
| Plan | `e55ca13f7` | issue #1068 execution plan |
| Spec | `0fe2f56b2` | dependency consolidation and eval contract |
| Eval gate | `16002b9b4` | offline issue #1068 eval tests and registry entry |
| Group A | `769d8e521` | `Cargo.lock` only: ten compatible Cargo crates at exact targets |
| Group B | `def992540` | `Cargo.lock` only: rudof family at `0.3.53` |
| Group D | `5ff6deeb5` | plugin lockfile updates for `@types/node` `26.6.12`; after syncing main's `plugins/hermes -> plugins/kiro` rename, final delta is `plugins/claude` and `plugins/openclaw` (`plugins/kiro` already at target) |

Current HEAD at finalization before this docs commit: `5ff6deeb551c08a6a91b938531eb57181449198d`; this docs commit becomes HEAD when committed.

Landed versions:

- Group A (10 direct targets, all at exact target): `fastembed 7.8.2`, `tracing 0.1.45`, `tracing-subscriber 0.3.24`, `chrono 0.4.46`, `tree-sitter 0.27.3`, `libc 0.2.192`, `tar 0.4.47`, `notify 9.0.1`, `rand 0.10.5` (`0.8.8` and `0.9.5` kept), `thiserror 2.0.24` (`1.0.69` kept) with `thiserror-impl 2.0.24` (`1.0.69` kept). Resolver-required fallout in the same commit: `tracing-attributes 0.1.31 -> 0.1.32` and new `windows-sys 0.101.0` / `windows-link 0.101.0` entries required by `notify 9.0.1`; no other locked version moved.
- Group B (5 direct plus 9 transitive family crates, all at `0.3.53`): `rudof_rdf`, `rudof_iri`, `shacl`, `shex_ast`, `shex_validation`; transitive family `mie`, `prefixmap`, `rbe`, `rudof_config`, `rudof_typing`, `rudof_viz`, `shape_path`, `rudof_rdf_sink`, `sparql_service`. Controller ruling: `term_size 0.3.2` removed as resolver-required fallout of `shex_ast 0.3.53`.
- Group D: `@types/node 26.6.12` in `plugins/claude`, `plugins/kiro` (upstream rename of `plugins/hermes`), and `plugins/openclaw`; after main sync, the branch changes `plugins/claude` and `plugins/openclaw` lockfiles while `plugins/kiro` already locks `26.6.12` on main; manifests keep `^26.6.6` and TypeScript stays `6.0.3` in all three locks and `~6.0.3` in manifests.

Deferred, accepted, and excluded items as landed:

- `zstd 0.14.6` deferred: `lbug 0.24.1` bundles zstd `1.5.7`, `python3 scripts/check-zstd-match.py --root .` reports `zstd-match: OK` with zstd `1.5.7` on both sides, and the lock keeps `zstd 0.14.4`, `zstd-safe 8.3.0`, and `zstd-sys 2.1.3+zstd.1.5.7` (tracked as neurostrata-xvm5).
- OpenSSL `0.10.83` deferred: lock keeps `openssl 0.10.82`, `openssl-sys 0.9.118`, and `openssl-src 300.6.1+3.6.3` (OpenSSL 3.6.3); vendored `4.1.0` (OpenSSL 4.1) is not taken (tracked as neurostrata-avze).
- TypeScript 7.x divergence accepted: manifests keep `~6.0.3` and lockfiles keep `6.0.3`.
- #1031 `tokio` untouched at `1.54.1`.

Local verification evidence recorded for the branch (Tasks 1-5):

- `dependency-issue-1068` eval suite: 5 of 5 expected tests pass (PASS, 0 failed, 0 ignored).
- `ontobug` tests: 68 passed; SHACL 114; ShEx 15; RDFS5 1.
- zstd-match script tests: 23 passed.
- governed `cargo check --offline --locked --workspace --all-targets`: exit 0.
- pre-sync plugin checks (M4, before main rename): 33 / 44 / 44 tests passed for `plugins/claude`, `plugins/hermes`, and `plugins/openclaw`; core plugin `node --test plugins/core/test.mjs` passed 716 with 3 skipped and 0 failed; plugin dist drift check passed.

PR and CI status at this M4 commit: **not yet run**. Task 6 (tracked as neurostrata-frg7) pushes the branch, opens the draft PR, and records the actual GitHub Actions results on that PR. Follow-ups remain tracked as neurostrata-xvm5 (`zstd` re-evaluation with the next `lbug` upgrade) and neurostrata-avze (OpenSSL 4.1 cross-platform evaluation).

---

## Post-main-sync reconciliation (2026-12-31)

After draft PR #1101 opened, upstream `main` advanced from `59da7ae5` to `b202422e`. The branch merged main in `3fc778644bcaa4293d9ab695f4ca255f275a50b0`.

- Upstream renamed `plugins/hermes` to `plugins/kiro` and split out `plugins/nous-hermes`; `plugins/kiro/package-lock.json` already locks `@types/node 26.6.12`. On synced main, Group D's branch delta is `plugins/claude/package-lock.json` and `plugins/openclaw/package-lock.json`, while the eval test asserts `plugins/claude`, `plugins/kiro`, and `plugins/openclaw`.
- Test hardening commit `e3346c7219645c8e92d0686133e3982c9fc31eb5` makes Group A assert exact single-version vectors for all eight single-version targets, Group B assert all five direct plus nine transitive family crates at `0.3.53`, and the disposition test check the `Eval and test evidence requirements` and `Final execution record` headings.
- Post-sync local evidence on `e3346c721`: `dependency-issue-1068` eval suite PASS 5/5 (receipt run_id `20261231T213554Z-8575-26586`, 0 failed, 0 ignored); `dependency_tracked_upgrades` 34/34 passed; `cargo check --offline --locked --workspace --all-targets` exit 0; zstd-match self-test 23 passed; `zstd-match: OK` with zstd `1.5.7`; plugin dist drift check passed; core plugin tests 726 passed, 3 skipped, 0 failed; `plugins/claude` 33, `plugins/kiro` 11, `plugins/openclaw` 44 typecheck and tests passed; `Cargo.lock` parses with 587 packages and zero unresolved references; working tree clean.
- The earlier PR head `4437449` had its macOS build job cancelled rather than fail a test; the synced branch is the head for subsequent CI.
