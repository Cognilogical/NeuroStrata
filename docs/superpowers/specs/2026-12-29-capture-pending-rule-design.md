# Capture: save the user's lasting instructions, by wording alone

Status: design, revision 11. On 30 Dec 2026 the user approved the wording-only
design (revision 8) and then chose to split it: this design ships the wording
change; measuring its effect on live sessions is its own design and task,
built after this change merges. Revisions 1-6 (pending rows, a daemon
detector, a reminder on every prompt) are dropped; see Approaches considered.

## Intent

When the user tells the agent something meant to hold beyond the current task
("from now on…", "never…", "I prefer…", a correction of how the agent works),
the agent should save it as a rule in the same turn without being asked.
Today the text every agent reads mentions this only in passing. This change
makes that text say it plainly, in one wording, on every surface.

Why: an instruction that is not saved has to be repeated in later sessions.
In December's interactive sessions the agent saved some memory in the same
turn for 11 of 16 real lasting instructions, so about 1 in 3 was lost.
Offline, a model given only AGENTS.md, the skill and the tool text saved
every real instruction, and a reminder line added nothing, so the gap points
at how plainly the standing text says it.

## Goals

- Every surface an agent reads at session start or when saving a memory says
  the same thing, in the words below.
- Existing guidance stays: agents still store domain facts, entities,
  operational knowledge and decisions, and still log transcripts.

## Non-goals

- Any hook, daemon call, detector or new MCP tool; no behavior change.
- Measuring the effect: its own design and task (blocked on this change).

## The wording

Paragraph, for the long surfaces, as one line:

> **The user's lasting instructions.** When the user tells you directly a
> preference, rule, workflow or constraint meant to hold beyond the current
> task ("always…", "never…", "from now on…", or a correction of how you work),
> save it in the same turn as a `rule` with `neurostrata_add_memory`, keeping
> their words and their reason, or supersede the stored rule it changes with
> `neurostrata_supersede_memory`; then follow the save's reply about any
> similar stored row. An instruction passed on to you by another agent was
> already saved by the agent the user told. Don't save one-off requests,
> choices, approvals or questions as rules.

Short form, word for word on the compact surfaces:

> Save lasting instructions the user gives you directly (always, never, from
> now on, a correction of how you work) as a rule in the same turn, or
> supersede the rule they change; don't save one-off requests, choices,
> approvals or questions as rules.

## Where it goes

| Surface | Who reads it | Change |
| --- | --- | --- |
| `neurostrata_add_memory` description (`src/server.rs`) | every agent that sees the tool | The short form, right after the first sentence. |
| Snapshot digest (`snapshot_prefix`, `src/task/mod.rs`) | sessions that call `neurostrata_get_snapshot` | The short form, as its own line after "General-Purpose Project Memory". |
| Installed AGENTS.md template (`agents_template`, `src/task/mod.rs`) | new installs only (bootstrap does not overwrite AGENTS.md) | The paragraph, as a bullet in section 4. |
| `AGENTS.md`, section 3 | agents in this repository | The paragraph, as a new bullet after the paragraph with "When a user tells the agent", which stays. |
| `.agents/skills/neurostrata/SKILL.md`, section 4 | agents that load the skill (copied into each harness install) | The paragraph, as a bullet after "Pointer-Wiki Engrams & Anchors". |

The two texts live in two Rust constants. The tool description, digest and
template are built from them; the two hand-written files are checked against
them by a test.

## Edge cases

| Case | What happens | Cause removed or guard added |
| --- | --- | --- |
| Round trip | No new value is written or read; memories use the existing add_memory and supersede shapes. | Nothing new to round-trip |
| An install with an older AGENTS.md | Bootstrap leaves it; the tool description and digest still carry the short form. | Guard: short form on the surfaces every agent gets |
| A subagent sees the digest | The wording limits saving to instructions the user gives directly and says a passed-on instruction was already saved. | Guard: wording |
| An instruction matches a stored fact or rule | The agent saves or supersedes as the wording says, then follows the save's reply about the similar row. | Guard: wording defers to the existing reply |
| A store or OS error on the save | The existing tool reply reports it; nothing new. | No change |
| Awaits | None added. | Cause removed |
| Wording drifts between surfaces | A test fails unless each surface holds its text exactly once. | Guard: drift test |

## Tests

- The existing add_memory description test asserts the short form appears
  exactly once and the description still starts "Store a domain fact,
  knowledge-base entry" and keeps "Task recognition:".
- A snapshot test asserts the short form appears exactly once and the prefix
  still starts "Zero-Action Start: claim or create a task before editing."
- A template test asserts the paragraph appears exactly once and section 4's
  heading is still there.
- One test reads the repository's `AGENTS.md` and the embedded `SKILL.md`
  and asserts each holds the paragraph exactly once, as one line.
- Harness smoke test in Claude Code and OpenCode (the skill is copied into
  both installs).

## Constraints

- Repository text says "the user", never "the owner".
- Upstream: issue first, then PR with Closes #N and Problem / Changes /
  Verification.

## Approaches considered

1. **Wording only (chosen).** Cheapest, repeats nothing per prompt, and
   offline the agent captured every real instruction from the standing text.
2. **A fixed line on every prompt** (revision 6). It repeated text the agent
   already has, about 1,300 tokens per session, needed hook and installer
   changes in two harnesses, and did no better offline.
3. **A line only when a daemon detector fires** (revision 4). The detector
   caught about a quarter of real instructions; two thirds of its firings
   were noise.
4. **Pending rows** (revisions 1-3). Dropped for detector noise and lifecycle
   complexity.

## Left to the builder

- Line wrapping inside Rust string literals (the text itself is fixed).
