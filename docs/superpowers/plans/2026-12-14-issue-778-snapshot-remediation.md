# Plan: snapshot send-once remediation (#778)

Spec: `docs/superpowers/specs/2026-12-14-issue-778-snapshot-remediation.md`.
Base: `origin/main` `311a0957`. Branch: `fix/issue-778-snapshot-tmyv`.

## Steps

1. Reproduce each surviving row against current `main`; record R5 as already
   fixed and R6/R7/R10 as out of scope.
2. Write the discriminating tests first and watch them fail:
   - planner: delivered row past the fill point is named; a later copy of a
     delivered id with new content is a new delivery; a changed-content
     duplicate is shown once; non-string `agent_id` is refused;
   - snapshot: past-fill delivered row stays out of the strap; all-delivered
     body message; community summaries stay strap candidates; bounded
     `Already delivered` line; golden rules isolation.
3. Implement minimally:
   - `DeliveryItems` trait and index-based `OnceOnlyPlan`;
   - full scoped scan in `plan_once`, key checked before dedupe, omitted ids
     deduped and never named when shown;
   - lazy `SnapshotDeliveryItems`, positional body and strap exclusions,
     bounded `already_delivered_line`, all-delivered body;
   - feed community rows back to `select_domain_strap_from`.
4. Verify the tests are discriminating: temporarily break each fix, observe
   the matching test fail, restore the file from a backup.
5. Amend the governing spec, the public API docs and the tool description for
   R8, R9, R15 and R17.
6. Run `cargo fmt`, targeted `delivered` and snapshot tests, and
   `cargo check --bin neurostrata-mcp` under `flock /var/tmp/ns-test.lock`.
7. Commit, push, pass the strict task gate, obtain a checker-free review PASS,
   and open a draft PR that references #778 without closing it.
