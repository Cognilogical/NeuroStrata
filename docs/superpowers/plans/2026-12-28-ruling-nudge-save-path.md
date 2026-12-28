# Ruling Nudge Save Path Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `task_update`'s ruling nudge stops searching the note and instead tells the agent to save the ruling with `add_memory` and correct the rules it changes from that reply.

**Architecture:** Delete the nudge's whole search path in `src/task/mod.rs` and its quoting in `src/task/ruling_text.rs`; `ruling_nudge` becomes a fixed text gated by `detect_ruling_signals`. Tests that cover other code move to their own files first. Owner-attribution code and other code the deletion leaves unused go too (rule b04f5af4).

**Tech Stack:** Rust (tokio), NeuroStrata MCP handlers, LadybugDB store.

**Spec:** `docs/superpowers/specs/2026-12-28-ruling-nudge-save-path-design.md` (approved 28 Dec).

## Global Constraints

- No change to `add_memory`, `supersede_memory`, `archive_memory`, `similar_memories` or any tool argument.
- `related_rulings` on claim/get unchanged: `detect_ruling_signals`, `truncate_ruling_preview`, `RELATED_RULINGS_*` stay; every existing `related_rulings_*` test passes untouched.
- `reader_may_see` stays (task setup uses it).
- `ruling_nudge` is JSON null when `detect_ruling_signals(note)` is empty or there is no note.
- Tests only via `bash /c/dev/projects/NeuroStrata-builds/run-locked-test.sh <worktree> 'C:\dev\projects\NeuroStrata-target-0231-b' <log> --bin neurostrata-mcp <filter>`; never `test` as the filter; stop if a log shows `Compiling lbug`.
- Never run `scripts/check-staged-quality.sh`; never `--no-verify`.
- Commit messages: `type(scope): summary`, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

The exact nudge text (`{task_id}` is substituted), used by Task 2 and asserted verbatim:

```text
If this note records a decision, save it with neurostrata_add_memory (memory_type rule or fact, in this namespace) so recall can find it; task notes are not searched. Write it so it reads on its own, with its subject and reason. If it waits on work, set metadata.waits_on to that task's id (this task: {task_id}). If the save is refused, or the reply says an existing memory was reused, say so and stop. If the reply has no similar_memories list, or says the lookup of nearest memories failed, say so and keep the saved memory; saving again will not bring the list back. Otherwise read each row of that list once: supersede each rule or fact the ruling changes, or that already says the same, with its whole corrected text, keeping what the ruling does not change, and pass the ruling's reason as reason; if several rows say the same, supersede one and archive the rest. Rows that supersede replies list are not part of this ruling. Archive nothing until all of those are done, whatever the replies suggest. Then archive the memory you saved only if at least one supersede succeeded, none failed, and the superseded rows hold the whole ruling; otherwise keep it and say why. If the archive fails, say so.
```

## Review Focus

1. A note with a ruling plus a title change: the title still re-embeds; only the nudge's embed goes (Task 2 test uses a note-only update and a separate rename+note update).
2. A task_update with no note or a status-only change: `ruling_nudge` stays null (existing `task_update_plain_note_has_null_ruling_nudge` keeps passing).
3. A ruling note on a store with no rules: the nudge text is the same; no store search runs (Task 2 counting test).
4. `related_rulings` on claim/get for a sibling task's ruling note: unchanged (existing `related_rulings_*` and `*_sends_a_related_ruling_once_per_context` tests, untouched).
5. A namespace where the caller cannot read a rule: task setup still hides it (moved `task_setup_hides_a_restricted_rule_from_a_non_reader`).

---

### Task 1: Move the tests that cover other code out of the nudge test files

Pure move; no behavior change.

**Files:**

- Create: `src/task/tests/task_setup_reader_tests.rs`
- Create: `src/task/tests/delivery_hook_tests.rs`
- Modify: `src/task/tests/ruling_reader_check_tests.rs`, `src/task/tests/ruling_nudge_tests.rs`
- Modify: `src/task/mod.rs:17456-17463` (test `mod` lines)
- Modify: `src/store/ladybug/turn_holder_tests.rs:1024-1027` (spawn allowlist path)

**Interfaces:**

- Produces: test modules `task_setup_reader_tests` and `delivery_hook_tests` under `mod tests` in `src/task/mod.rs`.

- [ ] **Step 1:** Move `setup_reply_for_reader`, `suggested_rule_root`, `setup_rule_payload`, `suggested_rule_page` and the tests `task_setup_hides_a_restricted_rule_from_a_non_reader`, `task_setup_widens_past_twelve_unreadable_hits`, `task_setup_deduplicates_readable_hits_across_widening_rounds`, `task_setup_backfills_similar_and_conflicts_past_unreadable_hits` verbatim into `task_setup_reader_tests.rs` (starting `use super::*;`).
- [ ] **Step 2:** Move `task_delivery_hooks_are_scoped_to_their_runtime` verbatim into `delivery_hook_tests.rs` (starting `use super::*;`).
- [ ] **Step 3:** Add `mod task_setup_reader_tests;` and `mod delivery_hook_tests;` beside `mod ruling_reader_check_tests;`. In the spawn allowlist, change the `std::thread::spawn(move || {` entry's path from `src/task/tests/ruling_nudge_tests.rs` to `src/task/tests/delivery_hook_tests.rs`.
- [ ] **Step 4:** Run filters `task_setup_ task_delivery_hooks turn_holder` (one call, `-- task_setup_ task_delivery_hooks turn_holder`). Expected: all pass.
- [ ] **Step 5:** Commit `test(task): move task-setup and delivery-hook tests out of the ruling nudge files`.

### Task 2: Replace the nudge search with the save-and-correct text

**Files:**

- Modify: `src/task/ruling_text.rs` (whole file shrinks)
- Modify: `src/task/mod.rs:26-28,236-645` (delete), `:11643-11713` (call site)
- Modify: `src/traits.rs:300` (`put_best_ranked_first` loses `pub`)
- Delete: `src/task/tests/ruling_nudge_tests.rs`; delete the nudge tests left in `ruling_reader_check_tests.rs` (`ruling_nudge_hides_a_restricted_rule_from_a_non_reader`, `ruling_nudge_drops_a_row_restricted_between_the_search_and_the_reread`, `update_reply_for_reader`) and the file if empty; nudge cases in `src/task/tests/hybrid_meaning_tests.rs` (~7-124) and `src/task/tests/golden_rules_tests.rs` (~192-235); their `mod` lines and unused imports
- Modify: `src/store/ladybug/turn_holder_tests.rs` spawn allowlist (drop the `tokio::spawn(async move {` entry for `ruling_nudge_tests.rs` and the `src/task/mod.rs` embed-worker entry)
- Test: new `src/task/tests/ruling_nudge_text_tests.rs`

**Interfaces:**

- Produces: `pub(super) fn ruling_nudge(task_id: &str, note: Option<&str>) -> serde_json::Value` in `src/task/ruling_text.rs` (null when no ruling signal, else the exact text above).

- [ ] **Step 1: Write the failing tests** in `ruling_nudge_text_tests.rs`:

```rust
#[tokio::test]
async fn a_ruling_note_gets_the_save_text_and_runs_no_search() {
    // CountingEmbedder (embed calls) and a store wrapper counting search /
    // search_hybrid_with_domain / get_many; a claimed task in "MyProj".
    // note-only update with "Owner said: reply only on #465".
    assert_eq!(reply["ruling_nudge"], json!(EXPECTED_TEXT.replace("{task_id}", &id)));
    assert_eq!(embed_calls(), 0);
    assert_eq!(search_calls(), 0);
}

#[tokio::test]
async fn a_rename_with_a_ruling_note_embeds_only_the_title() {
    // same task; update with title + the ruling note
    assert_eq!(embed_calls(), 1);
    assert_eq!(search_calls(), 0);
}

#[test]
fn a_plain_note_has_no_nudge() {
    assert!(ruling_nudge("t-1", Some("rebuilt and ran tests")).is_null());
    assert!(ruling_nudge("t-1", None).is_null());
}
```

`EXPECTED_TEXT` is a `const` copy of the text in Global Constraints with the literal `{task_id}`.

- [ ] **Step 2:** Run filter `ruling_nudge_text`. Expected: FAIL (text differs; searches run).
- [ ] **Step 3:** Rewrite `ruling_nudge` to the signature above; delete `RulingRelated` users from `ruling_text.rs` (`ruling_preview`, `ruling_inert`, `is_format_char`, `RULING_ID_MAX_CHARS`). In `mod.rs` delete `RULING_RELATED_LIMIT`, `RULING_SEARCH_*`, `RULING_REREAD_*`, `RULING_NOTE_MAX_CHARS`, `RULING_RULE_PREVIEW_CHARS`, `RulingRelated`, `ruling_quotes_whole`, `capped_note`, `capped_ruling_note`, `ruling_may_name`, `ruling_deadline`, `ruling_search_deadline`, `ruling_search_round`, `rules_a_ruling_may_change`, `ruling_candidates`, `ruling_candidates_still_nameable`, and the `ruling_preview` import; keep `reader_may_see` and `truncate_ruling_preview`. At the call site drop the deadline, principal-for-nudge and `ruling_rows` block and pass `ruling_nudge(&id, note.as_deref())`. Make `put_best_ranked_first` private. Delete the test files and cases listed above.
- [ ] **Step 4:** Run filters `-- ruling_nudge_text related_rulings task_update hybrid_meaning golden_rules turn_holder task_setup_`. Expected: all pass; `related_rulings_*` tests unchanged (`git diff --stat` shows no change to them).
- [ ] **Step 5:** Commit `fix(task): the ruling nudge asks for a saved ruling and stops searching the note`.

### Task 3: Remove the owner-attribution code the nudge leaves unused

**Files:**

- Modify: `src/task/intent.rs:162-245,329-342,419-495`

**Interfaces:**

- Consumes: Task 2 removed the only production caller of `names_an_owner_for_ruling`.

- [ ] **Step 1:** Delete `RULING_OWNER_MARKERS`, `names_an_owner`, `names_an_owner_for_ruling`, `plain_apostrophes` (keep `plain_apostrophe` and `plain_apostrophes_with_map`), and `contains_marker_phrase` if no other caller remains; delete tests `owner_markers_are_attributed_but_skip_markers_are_not`, `owner_markers_match_whole_phrases_only`, `decision_markers_without_an_owner_do_not_attribute_one`, `owner_markers_attribute_the_ruling_to_the_owner`, `names_an_owner_for_ruling_is_scoped_to_the_ruling_clause`. Keep every trigger test (`owner_phrasings_are_rulings` included).
- [ ] **Step 2:** Run filter `intent`. Expected: pass; no dead-code warnings for `intent.rs`.
- [ ] **Step 3:** Commit `refactor(task): drop owner attribution the ruling nudge no longer uses`.

### Task 4: Tool description, docs, and the end-to-end correction test

**Files:**

- Modify: `src/server.rs:778` (task_update description), `src/server.rs:26799-26874` (existing e2e test), new test beside it
- Modify: `docs/features-api/mcp-and-http-api.md:50,84`, `docs/features-api/feature-catalog.md:82`
- Modify: `src/store/ladybug/tests/search/meaning_ranks.rs:224-225` (comment)

**Interfaces:**

- Consumes: Task 2's `ruling_nudge` text.

- [ ] **Step 1: Write the failing test** in `src/server.rs` tests:

```rust
#[tokio::test]
async fn a_ruling_that_changes_a_stored_rule_ends_as_one_corrected_rule() {
    // store with rule A: "Run the panel before every upstream push."
    // add_memory ruling: "Run the panel before every upstream push, except a
    //   main-only merge with an identical PR diff." -> similar_memories lists A
    // supersede A with the whole corrected text, reason "owner exception"
    // archive the ruling's id
    assert_eq!(live_rules_matching("Run the panel"), vec![successor_id]);
    assert_eq!(successor["metadata"]["supersedes"], json!(a_id));
    assert!(successor_text.contains("before every upstream push"));
    assert_eq!(old_a["metadata"]["superseded_reason"], json!("owner exception"));
}
```

Also in `a_ruling_saved_as_the_nudge_asks_is_listed_when_its_task_completes`, replace the `contains("memory_type rule or fact")` check with `contains("If the reply has no similar_memories list")`.

- [ ] **Step 2:** Run filter `-- a_ruling_that_changes a_ruling_saved_as`. Expected: both pass (the new one pins the flow on unchanged tools; the edited one matches Task 2's text).
- [ ] **Step 3:** Replace the last sentence of the `neurostrata_task_update` description ("When a note reads as a ruling, the reply's ruling_nudge also names up to three ...") with: "When a note reads as a ruling, the reply's ruling_nudge says how to save it and correct the rules it changes from the add_memory reply." In `mcp-and-http-api.md` line 84 replace everything from "The nudge also runs the hybrid search" through "the nudge goes without that sentence." with one sentence giving the nudge's steps (save; stop on refusal or reuse; on no list or failed lookup keep the save; supersede each changed or same-saying rule or fact with whole text and reason; archive the save only after all succeed); on line 50 delete the sentence starting "The ruling nudge in `neurostrata_task_update` names first". In `feature-catalog.md:82` replace ", naming the stored rules or facts the ruling may change (vector-only fallback on backends without hybrid search)" with ", and to correct the rules it changes from the add_memory reply". In `meaning_ranks.rs:224` drop "(the ruling nudge)".
- [ ] **Step 4:** Run filters `-- a_ruling_ tool_description tools_list`. Expected: pass.
- [ ] **Step 5:** Commit `docs(task): describe the save-and-correct ruling nudge`.

### Task 5: Whole-branch checks

- [ ] **Step 1:** `bash /c/dev/projects/NeuroStrata-builds/scripts-checks.sh /c/dev/projects/NeuroStrata-ruling-save`. Expected: fmt, source-size, impl-spans pass.
- [ ] **Step 2:** Clippy via the panel prepare on the fork PR (rule 147d3163), then the box full run; record `box-ci/<sha>.json`.
- [ ] **Step 3:** `git diff --stat origin/main...HEAD` shows net removal and no change under the `related_rulings` tests.
