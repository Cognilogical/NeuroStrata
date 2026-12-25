# M4.1: split the VectorStore impl into child files

Issue #1009, parent #858. Amends `2026-12-20-ladybug-module-split-design.md`.

## Problem

M4 moves `impl VectorStore for LadybugStore` whole into `src/store/ladybug/vector_store.rs`, about 5,100 lines under a temporary 5,200-line exception. A trait `impl` cannot be split across files, so the block stays large until its large method bodies move out.

## Goal and non-goals

Goal: move eleven method bodies, unchanged, into inherent helpers in child files, leave a one-call delegation in the trait, and remove the exception.

Not in scope: cuts inside any body; changes to SQL, schema, ranking, errors, lock order, cancellation or test names; `nearest_by_raw_distance`, `find_active_exact_content` and `export_database`, which stay.

## Layout

| New file under `vector_store/` | Methods                                                                                          |
| ------------------------------ | ------------------------------------------------------------------------------------------------ |
| `export.rs`                    | `export_graph`                                                                                   |
| `relink.rs`                    | `relink_edges`, `rebind_declared_edges`                                                          |
| `generation.rs`                | `begin_generation`, `publish_generation`, `publish_generation_cas_versioned`, `abort_generation` |
| `mutate.rs`                    | `delete`, `relocate`                                                                             |
| `init.rs`                      | `init`                                                                                           |
| `upsert.rs`                    | `upsert`                                                                                         |

`vector_store.rs` declares each with a plain `mod <name>;`. Child files import with `use crate::store::ladybug::…`, never through a sibling path. Production files use explicit imports.

## Requirements

Each requirement has an eval in the next section.

- **R1 Body.** A helper body equals the base method body token for token, with the same comments in the same order.
- **R2 Signature.** It differs from the base signature only in name and in `pub(super)` visibility. It is a plain `async fn` in `impl LadybugStore`.
- **R3 Delegation.** The trait method body is exactly one call, `self.<helper>(<params in declared order>).await`.
- **R4 Attributes.** The trait method keeps its doc comments and attributes. The helper carries the same `cfg` attributes and no others.
- **R5 Nothing else.** Apart from R1 to R4, only `mod` and `use` items change in the store module. No test changes.
- **R6 Names.** A helper name matches no trait method and no existing inherent method. An inherent method wins method resolution over a trait method.
- **R7 Completeness.** Every method that differs from the base is listed in the extraction map, and every listed method is extracted.
- **R8 Size.** Every new file is at most 2,000 lines. `vector_store.rs` shrinks at every stage and ends under 2,000 with the exception removed.
- **R9 Behaviour.** The test list is unchanged, and every test hook inside a moved body still makes its test fail when removed.
- **R10 Diagnostics.** `tracing` targets in moved bodies gain the child module name, and `#[track_caller]` callees report the new file and line. The PR lists these sites.

## Evals

The evals exist, and fail for the stated reason, before the code they judge.

| Eval               | Proves        | How                                                                                        | Red before the work                              |
| ------------------ | ------------- | ------------------------------------------------------------------------------------------ | ------------------------------------------------ |
| E1 extraction gate | R1 to R7      | `python3 -I scripts/verify-store-extraction.py ci --base-ref <ref>`                        | a listed method with no helper fails             |
| E2 gate negatives  | E1 can reject | `scripts/test_verify_store_extraction.py`                                                  | tests written before the tool fail to import it  |
| E3 size            | R8            | `verify-store-split.py layout --root . --only <files> --require-all` without the exception | fails on `vector_store.rs` until the last stage  |
| E4 behaviour suite | R9            | suite `vector-store-split` in `eval/registry.json`, run by `scripts/remediation-eval.sh`   | characterization: green on the base first        |
| E5 hook faults     | R9            | archived patches, each removes one hook; the named test must fail                          | each patch is shown to fail its test on the base |
| E6 regression      | R9            | the existing store suites, required CI, identical `nextest` test lists                     | none; non-regression                             |
| E7 layering        | layout        | `layout --enforce-cycles`, existing source guards unchanged                                | none; non-regression                             |

E2 must reject at least: two same-type arguments swapped in a delegation; one SQL literal changed; one `cfg(test)` barrier dropped; an extra statement in a delegation; a changed comment; an unlisted changed method; a listed method left in place; a helper that reuses a trait method name; a helper with a narrower or wider signature; a deleted extraction map.

## Extraction map

`docs/superpowers/plans/<stem>-extraction-map.json`, cumulative over the stages:

```json
{
  "source": "src/store/ladybug/vector_store.rs",
  "impl": "VectorStore for LadybugStore",
  "methods": {
    "export_graph": {
      "helper": "export_graph_body",
      "file": "src/store/ladybug/vector_store/export.rs"
    }
  }
}
```

Adding or changing a map arms the gate. Deleting one fails it.

## Gate rules added after review

These tighten R1 to R10 and take precedence where they differ.

- The base is the single commit M4.1 starts from, never the previous stage. Stages are checked against it with the cumulative map.
- R1: the shared tokenizer drops ordinary comments, so bodies are compared in a form that keeps them.
- R7: the gate pins the eleven method names and their files from the layout table. A stage check may be partial; the CI check requires all eleven.
- The map is `docs/superpowers/plans/2026-12-24-ladybug-m41-extraction-map.json`.
- A new child file holds one `impl LadybugStore`, `mod` and `use` items only. A `use` starts with `crate::store::ladybug::` or an external crate; `super::`, globs and renames are refused.
- R2 and R4: visibility is exactly `pub(super)`; the whole attribute and doc set is compared.
- R6: a helper name matches no method of any trait or inherent impl of `LadybugStore`.
- R5: no other store item changes, and nothing under `tests/` or `src/store/ladybug/tests*`. Gate scripts and the eval registry are outside R5.
- R10: every reported location in a moved body moves with it, including `panic!`, `expect`, `bail!` and `tracing` sites. The PR lists them.
- E3 runs with a layout config that sets `vector_store.rs` to 2,000; with the default exception it passes before any work.
- E4 uses full test names with `--exact`, includes both `store::ladybug::tests::process_crash_during_publication_recovers_old_or_committed_generation` and `store::ladybug::tests::process_crash_during_non_cas_publication_recovers_old_or_committed_generation`, and sets `ignored` to 0.
- E6 compares the uploaded test lists by hand in the receipt; CI does not compare them.

## Hooks in the moved bodies

Twelve sites, each with its own E5 patch. Lines are in `vector_store.rs` on the M4 head.

| Method                             | Line             | Hook                           |
| ---------------------------------- | ---------------- | ------------------------------ |
| `upsert`                           | 790 (re-measure) | alias race pause               |
| `upsert`                           | 1212             | `StagingMarkerAfterAliasMatch` |
| `publish_generation`               | 3912             | `staged` barrier               |
| `publish_generation`               | 4038             | `AtomicRollbackCommit`         |
| `publish_generation`               | 4068             | `MarkerClearAfterRollback`     |
| `publish_generation`               | 4093             | `postcommit` barrier           |
| `publish_generation_cas_versioned` | 4127             | `staged` barrier               |
| `publish_generation_cas_versioned` | 4175             | `precommit` barrier            |
| `publish_generation_cas_versioned` | 4209             | `after-flip` barrier           |
| `publish_generation_cas_versioned` | 4212             | `postcommit` barrier           |
| `abort_generation`                 | 4384             | `AbortPointerRestore`          |
| `abort_generation`                 | 4409             | `AbortCounterRecord`           |

A barrier that no existing test fails on when removed is reported as a test gap and gets a test before its method moves.

## Acceptance

M4.1 is accepted when E1 to E7 pass on the final head, an independent review has seen two gate faults of its own choosing rejected, the receipt is on #1009, and the owner has merged.

## Deviation from the issue text

The issue says each stage starts from the merged previous one. M4.1 ships as one pull request with one commit per stage, so CI runs less often. Each stage is still checked by the gate, against the M4.1 base.

## Entry condition

M4 has met its acceptance and eval requirements. If its pull request is not merged yet, M4.1 stacks on the M4 branch and is retargeted after the merge. #886 is not a prerequisite; removing the exception here leaves it less to do.

- R5 covers the build inputs too: nothing under `src/` outside the store, `Cargo.toml`, `Cargo.lock`, `build.rs`, `rust-toolchain*` or `.cargo/` changes.
- R6: the helper is named `<method>_body`, so it cannot take the name of a trait method from another crate.
- A `use` removed from `vector_store.rs` must not bind a name the file still writes.
- E1: a new child file from the layout table with no extraction map fails the CI check.
