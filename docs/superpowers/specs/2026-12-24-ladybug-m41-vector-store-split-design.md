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

## Acceptance

M4.1 is accepted when E1 to E7 pass on the final head, an independent review has seen two gate faults of its own choosing rejected, the receipt is on #1009, and the owner has merged.

## Deviation from the issue text

The issue says each stage starts from the merged previous one. M4.1 ships as one pull request with one commit per stage, so CI runs less often. Each stage is still gated against its parent commit.

## Entry condition

M4 has met its acceptance and eval requirements. If its pull request is not merged yet, M4.1 stacks on the M4 branch and is retargeted after the merge. #886 is not a prerequisite; removing the exception here leaves it less to do.
