# Golden Rules Access Check Design

## Outcome

Sent as a Golden Rule, a rule with a `visible_to` list reaches only its owner,
the principals on the list, and `admin`. Copies saved where later readers see
them hold only rules that were public when they were saved. Other ways to read
such a row are listed under Not covered.

## Problem

1. The shared Golden Rule step took no principal. Replies to `task_create`,
   `task_claim` and `get_snapshot` carried every rule to every caller.
2. Copies built for one caller were saved for all. The task's
   `subagent_prompt_injection` and `.NeuroStrata/active_session.json` carried
   the rules, and `task_list` reused the saved block for any caller.
3. Metadata that did not parse was read as `null`, and `null` has no
   `visible_to`, so everyone could read the row. The next read then rewrote it
   to `{"access_count":1}`, which dropped the list for good.

## Design

- `rebac.rs` gains `may_read_rule(principal, user_id, metadata)`, which is
  `can_read_memory`, and `is_public_rule(metadata)`, which is
  `!is_restricted(metadata)`: no list, an empty list, or a list naming `*`
  (as a string or as `{"principal": "*"}`). Both take plain values, not
  `SearchResult`, because a test compiles `rebac.rs` on its own.
- `GoldenRuleCandidates` reads the global rows and the project's pinned rows
  once per operation. `rules(RuleAccess)` then projects them: `Caller(principal)`
  for a live reply, `Public` for a saved copy. Access is checked before
  ranking and before both dedups, so a hidden rule never displaces a readable
  one with the same text or id.
- Live replies use the authenticated principal: the `golden_rules` field of
  task create and claim, and the rules block of `get_snapshot`.
- `get_snapshot` keeps only rows the caller may read, by the same check
  (`can_read_memory`), right after each read and before anything is taken
  from them; in `global`, rows with unreadable metadata go too (the store
  reports them only there). A hidden row is in no section: rules block,
  memory list, communities and their hubs, domain strap, registered domains.
  When the caller names no folder, the one whose hooks are checked comes only
  from a registry or directory row the caller may read, and the narrow-read decision uses readable rows.
  The migration notice and the doctor still count every row.
- Saved copies use `Public`: `active_session.json` (claim, update, session
  events, snapshot), the rules in the task's `subagent_prompt_injection`, and
  the handoff refresh. `task_list` rebuilds prompt blocks with `Public` too.
  A subagent is not told about a restricted rule its session may read.
- A claim reads the rule rows once, not twice. `task_list` reads them once for
  all its tasks.
- A Golden Rule row is never a search hit in `items`. The hit loop skips every
  row that qualifies as a Golden Rule candidate, so a rule with the same text
  as another no longer shows up there, and a failed rule read no longer lets a
  restricted rule through as a hit.
- Unreadable metadata fails closed. It is non-blank text that is not a JSON
  object or `null`. `list_with_unreadable` returns the global rows plus the ids
  of such rows; the Golden Rule step drops them for every caller, `admin`
  included. Empty, blank and `null` metadata stay public. The global snapshot
  uses the same read and passes the ids on.
- The hygiene repair that `get_snapshot` runs after an upgrade skips rows with
  unreadable metadata, except tasks. It used to replace the text with an object
  without a `visible_to` list.
- When the global rules cannot be read, a search hit from `global` without
  object metadata is left out, because nothing tells whether it is damaged.
- `increment_access_count` no longer rewrites unreadable metadata. Empty or
  `null` metadata still starts a fresh object at 1.

## Tests

- A restricted global rule and a restricted pinned project rule are absent for
  a stranger in claim, create (short and full) and snapshot replies, and
  present for the owner, a listed principal and `admin`.
- Each saved copy is written public-only: claim, repeat claim, note, rename,
  unblock, claim by update, snapshot, and the `task_list` rebuild. A public
  control rule shows the write happened.
- An `anonymous`-owned restricted rule is not saved; one naming `*` is.
- A hidden rule does not shadow a readable rule with the same text or id.
- Access revoked between two claims applies on the second claim.
- Rows with invalid JSON or JSON array metadata give no Golden Rule, and their
  stored metadata is unchanged after an access-count increment.
- Empty, blank and `null` metadata still count as public and are still counted.
- A counting store sees one rule read per claim and per `task_list` call.

## Not covered

- Other search hits, graph edges and bridges.
- `task_decisions` and ruling previews.
- Copies saved before this change; they keep what they had until rewritten.
- A rule restricted after a claim, when the snapshot cannot read the rows of the
  saved prompt block: the block is kept whole, as before.
- Other store readers that decode metadata. A project row whose metadata
  cannot be read decodes as unrestricted: a project rule does not count as
  pinned, but it can still come back as an ordinary search hit or in a
  project snapshot's memory list, as on main. The store's project reads do
  not report such rows.
- A rule restricted while a task write or a snapshot runs: access is checked
  when the rules are read, not again at the save. A create, claim or rename
  can save it in the task's `subagent_prompt_injection`, which keeps it until
  the block is rebuilt. A write that refreshes the session file can save it
  there, and the next snapshot removes it.
- The doctor's enrichment status and the readiness check's project folder can
  still come from a registry or directory row the caller may not read. These
  and the save race above are #932 (neurostrata-3k42).
- Claim emptying a file's rules when the rule read fails.
