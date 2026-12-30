# Capture: save the user's lasting instructions, by wording alone

Status: design, revision 8 (after a Codex review of revision 7). On 30 Dec 2026 the user chose to change the
wording only: no hook and no line on every prompt. Revisions 1-6 (pending
rows, a daemon detector, a reminder on every prompt) are dropped; the
reasons are under Approaches considered. No code yet.

## Intent

When the user types an instruction meant to hold beyond the current task
("from now on…", "never…", "I prefer…", a correction of how the agent works),
the agent should save it as a rule in the same turn without being asked. Today
the text the agent always sees mentions this only in passing. The change
makes that text say it plainly, in the places every agent reads, and then
measures the effect on real sessions.

Why: if a lasting instruction is not saved, the user has to repeat it in
later sessions. Measured on 3,758 user messages from 113 interactive December
sessions (240 hand-labeled):

- **Live, with today's wording,** the agent saved some memory in the same
  turn for 11 of 16 real lasting instructions, so about 1 in 3 was lost. It
  also saved something for 29 of 184 noise messages. "Saved some memory" may
  not have been the rule itself.
- **Offline,** a model given only AGENTS.md, the neurostrata skill and the
  memory tool text saved 16 of 16 real, 25 of 40 borderline and 4 of 184
  noise. With a reminder line added, it saved 14 of 16, 11 of 40 and 1 of
  184. The line added nothing the agent couldn't already see. The offline test
  can't show the live gap either, because asking the model "would you save
  a rule here?" works as a reminder on its own.

So the gap is in how plainly the standing text says it, not in what the agent
can see. The cheapest fix is the text itself.

## Goals

- Every surface an agent reads at session start or when saving a memory says
  the same thing: save a lasting instruction from the user as a rule in the
  same turn, or supersede the rule it changes; don't save one-off requests.
- Measure same-turn saves on real sessions after the change, against the
  December baseline.

## Non-goals

- Any hook, daemon call, detector or new MCP tool.
- Saving anything automatically.
- A model inside the daemon (ruled out by the user).

## Anti-goals

The design has failed if any of these happen:

- The same instruction is said in a different way on each surface (one rule,
  one wording).
- The surfaces grow by more than a few lines.
- An existing obligation is lost: agents still store domain facts, entities,
  operational knowledge and decisions, and still log transcripts. The new
  text adds rule capture beside them; it replaces nothing.
- Agents start saving approvals, choices or one-off requests as rules.

## The wording

One paragraph for the long surfaces, and one short sentence for the compact
ones. Both cover saving, superseding and what not to save as a rule.

> **The user's lasting instructions.** When the user states a preference,
> rule, workflow or constraint meant to hold beyond the current task
> ("always…", "never…", "from now on…", or a correction of how you work),
> save it in the same turn as a `rule` with `neurostrata_add_memory`, keeping
> their words and their reason, or supersede the rule it changes with
> `neurostrata_supersede_memory`. Don't save one-off requests, choices,
> approvals or questions as rules.

Short form, used word for word on every compact surface:

> Save the user's lasting instructions (always, never, from now on, a
> correction of how you work) as a rule in the same turn, or supersede the
> rule they change; don't save one-off requests, choices, approvals or
> questions as rules.

The exclusion is about rules only. Facts and decisions about the project keep
going to memory as today.

## Where it goes

| Surface | Who reads it | Change |
| --- | --- | --- |
| `AGENTS.md`, section 3 | agents in this repository | The paragraph, as a new bullet after the "When a user tells the agent…" sentence, which stays. |
| Installed AGENTS.md template, section 4 (`src/task/mod.rs`) | new installs only | The paragraph, as a bullet under "Memory, Knowledge Base". |
| Snapshot digest (`src/task/mod.rs`, the "General-Purpose Project Memory" line) | sessions that call `neurostrata_get_snapshot` | The short form, as its own line. |
| `neurostrata_add_memory` description (`src/server.rs`) | every agent that sees the tool | The short form, after "Store a domain fact…". |
| `.agents/skills/neurostrata/SKILL.md` | agents that load the skill | The paragraph, where the skill says what to store. |

What reaches whom: bootstrap writes AGENTS.md with `overwrite: false`, so
existing installs keep their old AGENTS.md. A session that starts with a
memory search instead of the snapshot never sees the digest. Only the tool
description reaches every agent on the new build. That is why the short form
goes there.

## What the agent does with each outcome

The existing tools already behave as below; this change adds no code path.

| Case | What the agent sees | What it does |
| --- | --- | --- |
| A rule already says the same | `add_memory` lists the nearest rules in its reply | Keeps one: supersedes the stored rule with the new words, then archives the duplicate, as the reply asks |
| The instruction changes a stored rule | The nearest rules in the reply, or a search | Supersedes that rule by id with the full new text |
| The write fails (daemon down, store busy) | An error from the tool | Tells the user the rule was not saved; doesn't claim it was |
| Unsure which project the rule belongs to | | Saves to the session's project namespace; a rule for every project goes to `global` only if the user says so |
| Two corrections in one message | | One rule per topic |

## Measurement

- **Baseline:** December, live: 11 of 16 real, 15 of 40 borderline and 29 of
  184 noise with a save in the same turn.
- **After:** once the change is in the installed build, replay two to three
  weeks of interactive sessions with the December method (user messages and
  whether the agent saved a memory in the same turn; label a random sample
  of 120 detector-fired and 120 non-fired messages with the same labeling
  prompt).
- **Two metrics, both reported:** (1) any save in the same turn, December's
  metric, kept for a like-for-like comparison; (2) verified capture, where a
  rule saved or superseded in the same turn states the instruction. December
  is rescored on metric 2 before the comparison.
- **Only sessions on the new build:** a session counts only if its
  `neurostrata_add_memory` description carries the short form, read from the
  session log.
- **Reproducible:** the replay script, the detector revision used to split
  the samples, and the labeling prompt are committed with the recall harness
  before the first after-run.
- **Next step if it falls short:** if real instructions are still missed at
  about the December rate, bring the every-prompt reminder (revision 6) back
  to the user with these numbers. December has only 16 real instructions, so
  a small change won't show clearly. Two to three weeks of sessions are
  needed.

## Tests

- The tool-description test in `src/server.rs` (the one that reads
  `tool("neurostrata_add_memory")["description"]`) asserts the short form.
- A snapshot digest test asserts the short form appears once.
- The existing template test asserts the paragraph appears once and the
  "Memory, Knowledge Base" guidance is still there.
- One test reads the repository's `AGENTS.md` and the embedded
  `SKILL.md` and asserts each holds the paragraph once, so authored files
  cannot drift.

## Constraints

- Repository text calls the person "the user", never "the owner".
- Upstream PR shape: issue first, Closes #N, Problem / Changes / Verification.
- Docs and tool text only; no behavior change, so no new hook tests.

## Approaches considered

1. **Wording only (chosen).** Cheapest, repeats nothing, and offline the
   agent already captured every real instruction from the standing text.
   Risk: the live gap may not be about wording. The measurement checks this.
2. **A fixed line on every prompt** (revision 6). It repeated text the agent
   already has, at about 1,300 tokens per session, and needed hook and
   installer changes in two harnesses. Offline it did no better than no line.
3. **A line only when a daemon detector fires** (revision 4). The detector
   caught about a quarter of the real instructions, and two thirds of its
   firings were noise.
4. **Pending rows** (revisions 1-3). Saved the raw words as a pending rule.
   Dropped for detector noise and lifecycle complexity.

## Review findings settled (revision 7 review)

- Replacing the passing mention would drop obligations: the text is now added
  beside it, and the exclusion covers rules only.
- Coverage was overstated: "What reaches whom" says what each surface
  reaches; measurement counts only sessions on the new build.
- No edge-case table: added, from the existing tool replies.
- The metric changed between before and after: both metrics are reported,
  and December is rescored.
- Short forms differed: one short form, word for word.
- Authored files untested: a test covers AGENTS.md and SKILL.md.

## Left to the builder

- The exact place of the bullet in each file, and line wrapping.
- Whether SKILL.md has a natural spot; if not, a short "What to store" line.
