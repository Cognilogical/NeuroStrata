# 2026-12-23 — Upstream Dependency & Security Census Dispositions (#966)

> **Baseline**: `Cognilogical/NeuroStrata` `main` @ `d14f01e2` (census recorded upstream `14f565fd` on 2026-12-23)
> **Issue**: #966 — consolidated dependency and security upgrade tracker (2026-12-23 census)
> **Prior record**: `docs/superpowers/specs/2026-11-25-tracked-upgrade-dispositions.md` (#339)
> **Gate**: `tests/dependency_tracked_upgrades.rs` (`tracked-upgrades` eval suite)
> **Status**: upstream catch-up items are already landed; this change refreshes two
> yanked lockfile entries and records the remaining upstream dispositions (neurostrata-p4x6).

---

## 1. Scope

Issue #966 is a census tracker filed upstream for awareness of the fork's
Dependabot PRs, flagged advisories, and dependency-tree evaluation. It does not
authorize merges or code changes on upstream. The upstream-relevant work is to
verify which census items still drift, refresh stale lockfile pins, and record
the items that remain deliberate deferrals.

Fork-only records (Dependabot PRs, `src-tauri`/`web-ui`, alert handling) do not
exist in this repository: upstream has no `src-tauri` or `web-ui` tree, and no
Dependabot configuration. Fork-side work stays tracked on the fork.

---

## 2. Upstream census status

| Chunk | Census scope                                                             | Upstream disposition                                                                                                      |
| ----- | ------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------- |
| 0     | oxigraph 0.5.14 train; evicts quick-xml 0.37.5 (RUSTSEC-2026-0194/-0195) | **Landed** — lockfile resolves quick-xml 0.42.0 via oxigraph 0.5.14 train                                                 |
| 1     | serde_json → 1.0.157                                                     | **Landed** — lockfile resolves serde_json 1.0.157                                                                         |
| 2     | `src-tauri` tauri/glib train                                             | **Not applicable** — no `src-tauri` tree in upstream                                                                      |
| 3     | root workspace patch/minor refresh                                       | **Refresh applied** — yanked `serde`/`serde_core`/`serde_derive` 1.0.229 → 1.0.230 and `pin-project-lite` 0.2.17 → 0.2.19 |
| 4     | `web-ui` npm bumps                                                       | **Not applicable** — no `web-ui` tree in upstream                                                                         |
| 5     | plugins npm tidy; unify TypeScript split                                 | **Landed** — all seven plugin manifests pin `typescript ~6.0.3`; no split remains                                         |
| 6     | GitHub Actions tidy; checkout v7 pins                                    | **Landed** — artifact/checkout references are SHA-pinned: upload `v7.0.2`, download `v8.0.2`, checkout `v7.0.1`           |

Other census items already at their target state upstream:

- `Dockerfile.base` uses `ubuntu:24.04` with `libicu74` (LTS pin).
- `Dockerfile.build` intentionally floats on `rust:1-trixie`.
- `serde_json` is 1.0.157 and `quick-xml` is 0.42.0 in `Cargo.lock`.

The #966 census recorded four yanked lockfile packages in two groups:
`pin-project-lite` 0.2.17 and the `serde` family (`serde`, `serde_core`,
`serde_derive`) at 1.0.229. This change updates `Cargo.lock` only; no manifest
requirement changes are needed.

---

## 3. Advisories no upgrade clears

`cargo audit` reports **0 vulnerabilities** and **15 warnings**. The warnings
are not ignored: `.cargo/audit.toml` carries no advisory ignore entries, so they
remain visible in the audit report. `cargo audit` exits successfully because
none is a vulnerability.

| Crate               | Version | RUSTSEC                               | Why no upgrade now                                                                            |
| ------------------- | ------- | ------------------------------------- | --------------------------------------------------------------------------------------------- |
| `heapless`          | 0.7.17  | RUSTSEC-2026-0574 … -0582 (9 unsound) | patched only at ≥ 0.9.4; `postcard` requires ^0.7 via `shex_ast` (ontobug) — blocked upstream |
| `paste`             | 1.0.15  | RUSTSEC-2024-0436 (unmaintained)      | no patched release; reaches the graph via `tokenizers`                                        |
| `proc-macro-error2` | 2.0.1   | RUSTSEC-2026-0173 (unmaintained)      | no fix published                                                                              |
| `chrono`            | 0.4.45  | RUSTSEC-2026-0543 (unmaintained)      | no fix; successor (`jiff`/`time`) is a code migration                                         |
| `unsafe-libyaml`    | 0.2.11  | RUSTSEC-2024-0449 (unmaintained)      | via `serde_yaml` 0.9; successor is a code migration                                           |
| `atomic-polyfill`   | 1.0.3   | RUSTSEC-2023-0089 (unmaintained)      | via the `shex_ast` chain                                                                      |
| `term_size`         | 0.3.2   | RUSTSEC-2020-0163 (unmaintained)      | via the `shex_ast` chain                                                                      |

The quick-xml pair (RUSTSEC-2026-0194/-0195) is closed: the vulnerable 0.37.5
is gone from the graph. Re-review the quick-xml and chrono/paste sets by
**2027-02-15** (fork issues #109/#110).

---

## 4. Chunk 7 deferred decisions upstream

Each item needs a deliberate follow-up decision; none is a mechanical bump (neurostrata-p4x6).

1. **tokio cap** — `Cargo.toml` uses `tokio = "1.53"`; `Cargo.lock` resolves
   1.54.1. Moving to 1.55+ requires fixing federation test fixtures affected by
   1.54's accepted-socket readiness change before relaxing the bound.
2. **ox-stack next minor** — beyond oxigraph 0.5.14; 0.x minors are semver-breaking
   in this family.
3. **ML stack** — `ort 2.0.0-rc.15` / `fastembed 7` / `tokenizers 0.23.2`:
   pre-release and fast-moving; any bump needs the semantic-eval harness as gate.
4. **Exact pins** — `cxx = "=1.0.205"` (lbug C++ bridge) and
   `protobuf = "=3.7.2"` (scip codegen): bump only after those builds are verified.
5. **chrono and serde_yaml successors** — code migrations, not version bumps;
   see the warnings in §3.
6. **web-ui ESLint swap** — not applicable upstream; no `web-ui` tree.
7. **Docker base image** — `Dockerfile.base` is already `ubuntu:24.04` +
   `libicu74`; the move to Ubuntu 26.04 LTS is deferred under the existing #339
   record and gate.

Low-priority note: `reqwest` duality (direct 0.13 plus transitive 0.12) and
`rand` duality (direct 0.10 plus transitive 0.8/0.9) remain investigatory
convergence items, not blockers.

---

## 5. Carried #339 tracked upgrades

The #339 gate remains authoritative and unchanged:

- `oxiri` root pin `0.2` is **blocked** by `spareval 0.2.10` (which requires
  `oxiri 0.2.11`; `oxiri 0.3.1` is only reachable through the separate `rudof_*`
  graph). Unblock when `spareval` publishes a matching `0.3` edge.
- `Dockerfile.base` is **deferred** to Ubuntu 26.04 LTS and has no CI consumer.
- `TypeScript ~6.0.3` in all seven plugin manifests is **deferred** to
  TypeScript 7.1 once the pinned build toolchain supports it.
- Artifact/checkout actions are **landed** in #340 and stay SHA-pinned with
  version annotations.

---

## 6. Change and verification

This change:

- refreshes `Cargo.lock` yanked entries (`serde` family 1.0.229 → 1.0.230;
  `pin-project-lite` 0.2.17 → 0.2.19), clearing the four yanked warnings;
- records the upstream dispositions in this dated spec.

Verification:

```bash
cargo audit
cargo test --locked --test dependency_tracked_upgrades -- --test-threads=1
```

Expected results: `cargo audit` exits 0 with 0 vulnerabilities and 15 visible
warnings; the offline tracked-upgrades gate passes all 29 tests. Revisit this
record whenever a §4 trigger fires or a new dependency census changes the graph.
