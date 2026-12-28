# Ruling nudge: find the rules a ruling changes from the saved rule

Issue: #1065 (follows #1001).

## Intent

When an agent writes a ruling in a `task_update` note, two things should
happen: the ruling is saved where search finds it, and any stored rule it
changes is corrected. Today `task_update` guesses the ruling from the note
and searches the guess for rules it may change. The guess loses context
("Owner said split it." loses "the board file"), and every rule added to the
guess let status text back in (#1001, and six review rounds on #1060).

`add_memory` already does the second half on better text. When it saves a
rule or fact, its reply lists up to 3 of the nearest live rules and facts it
may list (best effort, from a bounded search) and says how
to keep one row when one says the same (`similar_memories`). That text is
written by the agent, with its subject, and it is stored.

So the nudge keeps one job: tell the agent to save the ruling. The rules it
changes come from that save. One path, not two.

## Decisions (collaborator, 28 Dec)

- Save first: the agent writes the ruling and saves it with `add_memory`; the
  rules it may change come from `similar_memories` on that text (rule
  a4024703). No search before the save, no `ruling` field, no other second
  path.
- Delete all of the nudge's search code, not work around it.
- Discovery is best effort: a changed rule that is not among the up to 3
  rows listed is missed, even an eligible near one.
  The nudge is advisory, as it is today.
- Correcting a listed rule uses the tools as they are: supersede every
  rule or fact the ruling changes, including rows that repeat the same old
  rule, with its whole corrected text and the ruling's reason. The saved
  ruling is kept: the nudge asks the agent to keep it and never asks for an archive (owner, 28 Dec, after
  panel round 2). The nudge spells out these steps (Change 2). No new
  argument on any memory tool. Known costs, accepted: the ruling may stay
  live beside the corrected rule that contains it, so search may return
  both; correcting several repeats of one old rule may leave several live
  corrected copies; a reworded copy of an existing rule that the ruling
  does not change may stay live beside it; and a missed, refused or failed
  supersede may leave the old rule live. In exchange the nudge never asks
  for the ruling to be archived, so it keeps its `waits_on`, and it asks the
  agent to report a failed supersede.
- Private rows the caller may read can be listed even when the caller may not
  correct them; supersede then refuses, and the agent reports it.
- `related_rulings` on claim/get stays unchanged: it helps agents avoid
  duplicating existing tasks and memories. It uses `detect_ruling_signals`,
  `truncate_ruling_preview` and its own `RELATED_RULINGS_*` constants, all
  kept. No related_rulings code changes; its existing tests, unchanged, pin its output across the change.
- PR text says this simplifies our own feature (the nudge began in #659/#499)
  and credits the maintainer's hardening in #712/#727.

## Evidence for removing the named rows (rule daae1465)

From Claude Code transcripts:
290 nudges named rows. In the next 40 tool calls of the same transcript,
agents superseded a named row after 6 of them (8 rows). For each, a vector
search over rules and facts with the old row's text puts the agent's own
ruling (the row that replaced it) in the top 3 in 7 of 8 cases, 6 of them at
rank 1; the 8th successor is no longer live. That is the reverse direction:
top-3 membership is not symmetric, and the store has changed since, so this is
strong but indirect evidence that the save would have listed the old row, not
a replay. Codex logs were scanned, but the parser matched none of their
nudges, so they are not counted.

## Change

1. `src/task/mod.rs`: delete the search after the save: `ruling_deadline`,
   `ruling_search_deadline`, `ruling_search_round`,
   `rules_a_ruling_may_change`, `ruling_candidates`,
   `ruling_candidates_still_nameable`, `capped_note` and its excerpt helpers,
   `ruling_may_name`, `ruling_quotes_whole`, `RulingRelated`, the
   `RULING_*` constants and the `ruling_preview` import. Keep
   `reader_may_see` (task setup uses it) and `truncate_ruling_preview`
   (related_rulings uses it). `ruling_nudge` is still null when
   `detect_ruling_signals` finds nothing.
2. `src/task/ruling_text.rs`: `ruling_nudge(task_id, note)` returns the save
   prompt only; `ruling_preview`, `ruling_inert`, `is_format_char` and
   `RULING_ID_MAX_CHARS` go. In `src/task/intent.rs` the owner-attribution
   code loses its last caller and goes together: `names_an_owner_for_ruling`,
   `names_an_owner`, `RULING_OWNER_MARKERS`, `plain_apostrophes` (trigger
   detection keeps `plain_apostrophes_with_map`), `contains_marker_phrase` if
   nothing else uses it, and the tests that cover only them. The trigger
   markers and their tests stay.
   The nudge text, final wording, is in the plan's Global Constraints and is
   asserted verbatim by a test; this design does not repeat it, so the two
   cannot drift.
   Why the nudge carries these steps: add_memory's own instruction covers a
   row that says the same thing, not one the ruling changes (Codex round 6).
   The conditions match the cases the reviews raised: no list (exact reuse:
   nothing newly saved, stop), an empty list after a failed lookup (nothing
   to correct), several changed rows and repeats of one old rule (supersede
   each), a refused or failed supersede (reported), and facts as well as
   rules, as today's nudge covers both. The nudge asks the agent to keep
   the save in every case.
3. `task_update` tool description (`src/server.rs`): replace the sentence about
   the nudge naming three rules with the same save-then-correct flow.
4. Docs: `docs/features-api/mcp-and-http-api.md` line 84 loses the search
   paragraph and line 50 the sentence on the nudge keeping the two closest
   rows; `docs/features-api/feature-catalog.md:82` loses the named-rows
   promise; the comment at `src/store/ladybug/tests/search/meaning_ranks.rs:224`
   stops naming the nudge as a caller.
5. Tests:
   - Delete the nudge's own tests: `ruling_nudge_tests.rs` (except below), the
     nudge cases in `ruling_reader_check_tests.rs`, in
     `hybrid_meaning_tests.rs` (lines ~7-124) and in `golden_rules_tests.rs`
     (~192-235), and unused imports.
   - Keep, moved to a task-setup test file with their helpers:
     `task_setup_hides_a_restricted_rule_from_a_non_reader`,
     `task_setup_widens_past_twelve_unreadable_hits`,
     `task_setup_deduplicates_readable_hits_across_widening_rounds`,
     `task_setup_backfills_similar_and_conflicts_past_unreadable_hits`; and
     `task_delivery_hooks_are_scoped_to_their_runtime`. In the spawn
     allowlist in `turn_holder_tests.rs`, its thread entry moves with it, and
     the entries for the deleted embed worker (`src/task/mod.rs`) and the
     deleted delayed test double go; the spawn audit must pass.
   - Keep the trigger tests in `src/task/intent.rs`, the ranking tests in
     `hybrid_meaning_tests.rs` and the Golden Rule tests that are not about
     the nudge.
   - New: `ruling_nudge` takes only the task id and the note, no store or
     embedder, so it cannot search. Tests pin the exact nudge text (from
     the plan's Global Constraints, naming no row) and record the embedded
     texts: a note-only ruling update embeds nothing, and a rename with a
     ruling note embeds once, the title and not the note.
   - New, handler level: a stored rule; add_memory of the
     ruling (an exception to a broader rule) lists the rule in
     `similar_memories`; supersede it with the whole corrected rule. The
     corrected rule is live (not archived, no `valid_to` or
     `superseded_by`), with `supersedes` naming the old id and text
     that keeps the broader rule's other parts, and the saved ruling is
     still live (not archived, no `valid_to`). The tools are unchanged, so
     this pins the flow the nudge describes, not new behavior.
   - `related_rulings` on claim/get: its existing tests, unchanged, pin its
     output across the change.
   - Keep and adjust
     `a_ruling_saved_as_the_nudge_asks_is_listed_when_its_task_completes`.

## Edge cases (rule 3c482d97)

| Case                                                 | Before                                                       | After                                                 | Cause removed or guard added                                                           |
| ---------------------------------------------------- | ------------------------------------------------------------ | ----------------------------------------------------- | -------------------------------------------------------------------------------------- |
| Round trip: `ruling_nudge` field                     | string or null                                               | string or null, same key                              | unchanged shape; clients that read it as text keep working                             |
| Round trip: stored rows quoted in the reply          | store text quoted, sanitized for bidi and control characters | no stored memory text in the nudge (only the task id) | cause removed: nothing from the store reaches the nudge, so the sanitizer goes with it |
| Error class: embed or store failure in the nudge     | logged, the nudge went out naming no row                     | cannot happen: the nudge makes no embed or store call | cause removed                                                                          |
| Error class: task save refused or failed             | no nudge (error reply)                                       | same                                                  | unchanged                                                                              |
| Await: after the task is saved and its lock released | up to 3 s of embed, search rounds and re-read                | none: the nudge is built from the note in memory      | cause removed                                                                          |
| Await: a title change with the note                  | the title embed, then the nudge's embed                      | the title embed only                                  | cause removed (test pins one embed call)                                               |
| Agent misses or fails a correction step              | (option B) an archive could drop the ruling                  | the nudge never asks to archive the ruling            | cause removed: the nudge asks for no archive                                           |

Every review finding in this design that touched the nudge's own steps was
settled in its text; findings in add_memory or supersede were filed as their
own issues, outside this design.

## What else the deletion leaves unused (rule b04f5af4)

Checked every function, constant and store call the nudge search uses:

- Removed with it: `capped_ruling_note` and the other excerpt helpers,
  `ruling_preview`, `ruling_inert`, `is_format_char`, `RULING_ID_MAX_CHARS`,
  the owner-attribution code in `intent.rs`, the nudge tests and the two
  spawn-allowlist entries listed above, and the doc lines in Change 4.
- `crate::traits::put_best_ranked_first` loses its only outside caller, and
  `put_meaning_kept_first` loses the only caller that filtered (task
  context passes every row). The filter argument goes, and
  `put_meaning_kept_first` absorbs `put_best_ranked_first`.
- Kept, other callers remain: `reader_may_see` (task setup),
  `truncate_ruling_preview` and `detect_ruling_signals` (related_rulings),
  `put_meaning_kept_first`, `meaning_rank`, `MEANING_KEPT`,
  `search_hybrid_with_domain`, `HybridDomainSearchRequest`,
  `as_current_caller`, `has_foreign_mesh_origin`, `can_read_memory`,
  `is_registry_row`, `is_conflicting`. No store method is used only by the
  nudge.

## Review findings settled (Codex, 3 rounds, 28 Dec)

- Reverse-rank evidence is not a replay, and the Codex parser matched
  nothing: wording above says so.
- `similar_memories` is conditional (exact reuse leaves it out, a failed
  lookup gives `[]` with a warning): the prompt covers a missing list and a
  failed lookup.
- Supersede writes the successor before retiring the old row; a failure or a
  race can leave two live rows. That is supersede's behavior today, with its
  own error messages; the nudge stays advisory and promises nothing more.
- Exact reuse in add_memory merges `extracted_from` but not `waits_on`: an
  add_memory issue for every save, filed as its own task, not changed here.
- Several rules changed by one ruling: the prompt says to supersede every
  rule or fact the ruling changes.
- Search-first and a `waits_on` argument on supersede: dropped (decision B).
- Test files hold unrelated coverage: kept and moved; the removal list names
  the mixed files.
- The search is gone: `ruling_nudge` takes no store or embedder, so it
  cannot search, and a test pins that the update embeds nothing for the
  nudge. One test covers the correction end to end.
- Eligibility differs (old search skipped private rows; add_memory lists rows
  the caller may read): add_memory's existing behavior, accepted.
- Stale catalog and test comment: updated.
- Rounds 4-6 found archive and scope cases in the correction steps: archive
  with nothing corrected, an early archive across several corrections, exact
  reuse, a changed (not duplicate) rule, facts. Settled in the nudge text
  (Change 2): conditional on the list, every changed rule or fact, whole
  corrected text, archive only after all succeed, else keep. An inherited
  expiry on a superseded rule is supersede's behavior today, left as is.
- Round 7: an empty list or unrelated rows no longer allow an archive (at
  least one correction must succeed); archive advice in the add_memory and
  supersede replies waits until all corrections are done; a refused save is
  reported. Supersede of a row another session archived meanwhile carries the
  tombstone forward: an existing supersede gap (it checks retirement, not
  `archived`), narrow, filed as its own task (rule 88b09bfc), not fixed here.
- Round 8: each
  supersede passes the reason as `reason`, so retirement history keeps it.
  Not changed here, as narrow cases of tools this PR does not touch (rule
  88b09bfc): a folded ruling inherits the old rule's access list; a write or
  archive that commits but reports an error. The nudge is advisory and
  cannot cover every tool outcome; the end-to-end test covers the main
  flow, and the reply-shape tests of add_memory and supersede stay.
- Round 9 (wording): archive advice from either reply waits until all
  corrections are done, duplicates included; a failed lookup is reported and
  the save kept, since saving again can hit exact reuse; the minimum of one
  successful correction is stated; "say why" covers both a failed correction
  and corrections that hold only part of the ruling.
- Round 10 (wording): a duplicate is consolidated the same way (supersede it
  with the ruling's wording, then archive the save), so duplicate-only and
  changed rows share one condition; exact reuse or a refused save stops the
  flow with nothing archived; a failed archive is reported; the reply-size
  claim is dropped. The owner-attribution and spawn-allowlist removals are listed in
  full; the reply-size claim is qualified.
- Panel round 2 found that the archive conditions added in round 1 could
  not be followed (no reply shows a rule's expiry) and that "supersede one,
  name the others" left stale repeats live. The owner dropped the archive
  step: the save is kept, and every row the ruling changes is superseded,
  repeats included. That removes the archive conditions instead of adding
  another guard. Earlier rounds' settlements above that mention an archive
  or quote older prompt wording are history; the plan's Global Constraints
  hold the current text.

## Not changed

- The trigger (`detect_ruling_signals`) and which notes get the nudge.
- `add_memory`, `supersede_memory`, `archive_memory` and `similar_memories`.
- `related_rulings` on claim/get.

## Effect on agents

Quoted rules leave the reply; the fixed prompt grows by the correction steps.
Whether a given reply gets shorter depends on how long the quoted rows were;
not measured. The agent is still told to save
the ruling, and now told where the rules it changes come from and how to
correct them. This changes what agents receive; the collaborator approved it, and the
PR says so (rule f6ce94bb).

## #1060 review points this removes

#1060's sentence code never reaches main if this lands, so the six P3s from
its second review go with it: an unindented wrap after an open-marker item is
dropped; an overlong sentence can cut a later ruling; "vs." before a real
sentence; a negated open marker joins the first item; a code fence under
"Owner ruled:"; the tool description's "ruling clause" wording.

## Left to the builder

Exact test names and the new task-setup test file's name.
