# Snapshot send-once remediation: surviving PR #749 panel rows (#778)

## Scope

Issue #778 collects the P1 findings of the PR #749 panel that still reproduce
on `main`. This lane owns the snapshot-delivery rows and leaves the
trust-model rows (R6, R7, R10) to a separate audit lane. It builds on the
governing design in `2026-12-12-snapshot-send-once-design.md`, which is
amended here where it described behavior the code never had.

The fix keeps send-once semantics: a context receives a body row once, the
five slots are backfilled with unseen rows, and delivered ids are named so the
agent can read one whole with `neurostrata_get_memory`.

## Row dispositions

| Row | Disposition                                                                                                                              | Evidence                                                                                                          |
| --- | ---------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| R1  | Fixed: a scoped plan reads every row, so a delivered row ranked past the fill point is named and kept out of the domain strap.           | `plan_once` scans all items; `snapshot_excludes_a_delivered_row_past_the_fill_point_from_the_strap`.              |
| R2  | Fixed: `show`/`omitted` are indices, and the body renders them positionally, so two rows sharing an id cannot both render.               | `OnceOnlyPlan` + `SnapshotDeliveryItems`; `plan_once_keeps_a_later_duplicate_when_the_earlier_one_was_delivered`. |
| R3  | Fixed: a fully delivered body says so instead of `No active memories found`.                                                             | `snapshot_all_delivered_body_says_so_instead_of_no_memories`.                                                     |
| R4  | Fixed: `Already delivered` is capped at 50 ids and 2,000 bytes and names how many more.                                                  | `already_delivered_line`; `already_delivered_line_is_bounded_and_says_how_many_more`.                             |
| R5  | Verified fixed on main: the reply turn is held from plan to record with an epoch recheck.                                                | `snapshot_concurrent_same_scope_does_not_duplicate_delivery` (`src/server.rs:25592`); no change.                  |
| R8  | Docs corrected: bounded line, strap exclusion, all-delivered body, decorated-content resend.                                             | `docs/features-api/mcp-and-http-api.md`.                                                                          |
| R9  | Spec corrected: rule 4 now says a delivered row past the limit is omitted.                                                               | design §3.1.                                                                                                      |
| R11 | Fixed: community summaries removed from the body are still strap candidates.                                                             | `select_domain_strap_from`; `snapshot_strap_still_considers_community_summaries`.                                 |
| R13 | Test strengthened: the golden rule section and its rule each appear exactly once.                                                        | `snapshot_once_keeps_golden_rules_when_their_row_is_omitted`.                                                     |
| R14 | Test strengthened: planning never marks, and a changed second copy of a delivered id is a new delivery.                                  | planner unit tests.                                                                                               |
| R15 | Spec corrected: the compatibility wrapper passes a fresh ledger, not "no scope".                                                         | design §3.2.                                                                                                      |
| R17 | Docs corrected with the strap and resend wording above.                                                                                  | same paragraph as R8.                                                                                             |
| R18 | Fixed: the delivery key is checked before duplicate-id dedupe.                                                                           | `plan_once`.                                                                                                      |
| R19 | Fixed: the snapshot plans over a lazy `DeliveryItems` source instead of cloning every row's decorated content.                           | `SnapshotDeliveryItems`.                                                                                          |
| R20 | Fixed: a non-string `agent_id` is refused instead of silently widening scope (`stateless: true` is exempt: it returns before the check). | `open_reply`; `open_reply_refuses_a_non_string_agent_id`.                                                         |

R6, R7 and R10 are deliberately out of scope: they belong to the
principal-binding trust audit lane (PR #794).

## Acceptance

- The rows above are fixed or verified, and each fix has a discriminating
  test that fails when the fix is reverted.
- Targeted `delivered` and snapshot tests pass, `cargo check` is clean, and
  no test is ignored or weakened.
- Spec, public docs and the tool description agree with the shipped behavior.
