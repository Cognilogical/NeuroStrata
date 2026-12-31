# Capture: save the user's lasting instructions, by wording alone

Status: design, revision 14 (last wording and test fixes; further review findings that do not show the approach is wrong go to the build's own review). On 30 Dec 2026 the user approved the wording-only
design (revision 8) and then chose to split it: this design ships the wording
change; measuring its effect on live sessions is its own design and task,
built after this change merges. Revisions 1-6 (pending rows, a daemon
detector, a reminder on every prompt) are dropped; see Approaches considered.

## Intent

When the user tells the agent something meant to hold beyond the current task
("from now on…", "never…", "I prefer…", a correction of how the agent works),
the agent should save it as a rule in the same turn without being asked.
Today the text every agent reads mentions this only in passing. This change
makes that text say it plainly, in one wording, on the five surfaces below.

Why: an instruction that is not saved has to be repeated in later sessions.
In December's interactive sessions the agent saved some memory (not
necessarily the rule) in the same turn for 11 of 16 real lasting
instructions (NeuroStrata facts 8ab3958b and a243c777; the replay and labels
are local, not in this repository). Offline, a model given only AGENTS.md,
the skill and the tool text saved every real instruction, and a reminder
line added nothing. That the standing text's plainness causes the live gap
is a hypothesis; the measurement task tests it.

## Goals

- The five surfaces below say the same thing, in the words below. Other
  entry points are not changed: the `neurostrata_supersede_memory`
  description, the session-start hook output, and a session that starts
  with a memory search instead of the snapshot sees the tool description but
  not the digest.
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
> its meaning and the user's reason, or supersede the stored rule it changes with
> `neurostrata_supersede_memory`. Don't save one-off requests, choices,
> approvals or questions as rules.

Short form, word for word on the compact surfaces:

> Save lasting instructions the user gives you directly (always, never, from
> now on, a correction of how you work) as a rule in the same turn, with
> their meaning and reason, or supersede the rule they change; don't save
> one-off requests, choices, approvals or questions as rules.

## Where it goes

| Surface | Who reads it | Change |
| --- | --- | --- |
| `neurostrata_add_memory` description (`src/server.rs`) | every agent that sees the tool | The short form, right after the first sentence. |
| Snapshot digest (`snapshot_prefix`, `src/task/mod.rs`) | sessions that call `neurostrata_get_snapshot` | The short form, as its own line after "General-Purpose Project Memory". |
| Installed AGENTS.md template (`agents_template`, `src/task/mod.rs`) | new installs through `neurostrata_bootstrap` only (it does not overwrite AGENTS.md; `neurostrata_task_setup` does not write the template) | The paragraph, as a bullet in section 4. |
| `AGENTS.md`, section 3 | agents in this repository | The paragraph, as a new bullet after the paragraph with "When a user tells the agent", which stays. |
| `.agents/skills/neurostrata/SKILL.md`, section 4 | agents that load the skill (copied into the project's `.agents/skills` on install, and into Claude Code's and OpenCode's skill folders when those harnesses are found, and fx's when it is found and `~/.fx` exists) | The paragraph, as a bullet after "Pointer-Wiki Engrams & Anchors". |

The two texts live in two Rust constants. The tool description, digest and
template are built from them; the two hand-written files are checked against
them by a test.

## Edge cases

| Case | What happens | Cause removed or guard added |
| --- | --- | --- |
| Round trip | No new value is written or read; memories use the existing add_memory and supersede shapes. | Nothing new to round-trip |
| An install with an older AGENTS.md | Bootstrap leaves it; the tool description carries the short form, and the digest does for sessions that call `neurostrata_get_snapshot`. | Guard: the tool description, plus the digest for snapshot callers |
| A subagent sees the digest | The wording limits saving to instructions the user gives directly; a subagent gets them from another agent. | Guard: wording |
| An instruction matches a stored rule or fact | Unchanged: the add_memory description's search-first sentence (upstream #1106) and the existing reply (saved, refused, nearest similar rows and its advice) govern; this change adds nothing about it. | No change |
| A store or OS error on the save | The existing tool reply reports it; nothing new. | No change |
| An instruction for every project | Left to the agent's existing namespace rules (the skill: `global` only when the user asks). | No change |
| Awaits | None added. | Cause removed |
| The skill copy in an install | Copied by the existing installer, unchanged by this design (content compare, warnings on a failed write); an older binary can restore the older text, as for any skill change. | No change |
| Wording drifts between surfaces | A test fails unless each surface holds its text exactly once. | Guard: drift test |

## Tests

- The existing add_memory description test asserts the description starts
  with its first sentence followed directly by the short form, that the
  short form appears exactly once, and that "Task recognition:" stays.
- A snapshot test asserts the prefix still starts "Zero-Action Start: claim
  or create a task before editing.", the short form appears exactly once,
  and its line comes right after the "General-Purpose Project Memory" line.
- A template test asserts the paragraph appears exactly once, between the
  section 4 heading and the section 5 heading.
- One test reads the repository's `AGENTS.md` and the embedded `SKILL.md`
  and asserts each holds `- ` plus the paragraph exactly once, as one line,
  on the first non-blank line after its named anchor ("When a user tells the agent"
  paragraph; the "Pointer-Wiki Engrams & Anchors" bullet).
- Harness smoke test in Claude Code and OpenCode: sessions start and run on
  the new build. It does not check the wording itself; the tests above do,
  and each installed skill copy is written from the embedded `SKILL.md` the
  drift test checks.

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
