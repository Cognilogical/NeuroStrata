# Capture: save the user's lasting instructions, by wording alone

Status: design, revision 7. On 30 Dec 2026 the user chose to change the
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
- The surfaces grow by more than a few lines. AGENTS.md and the tool text are
  already long, so the new text replaces the passing mention rather than
  adding to it.
- Agents start saving approvals, choices or one-off requests as rules.

## The wording

One paragraph, the same everywhere (trimmed to one sentence where a surface
is a single line):

> **The user's lasting instructions.** When the user states a preference,
> rule, workflow or constraint meant to hold beyond the current task
> ("always…", "never…", "from now on…", or a correction of how you work),
> save it in the same turn as a `rule` with `neurostrata_add_memory`, keeping
> their words and their reason, or supersede the rule it changes with
> `neurostrata_supersede_memory`. Don't save one-off requests, choices,
> approvals or questions.

## Where it goes

| Surface | Who reads it | Change |
| --- | --- | --- |
| `AGENTS.md`, section 3 | agents in this repository | Replace "When a user tells the agent … preferences, or rules in conversation, store and link them …" with the paragraph, as its own bullet. |
| Installed AGENTS.md template, section 4 (`src/task/mod.rs`) | every install | The paragraph, as a bullet under "Memory, Knowledge Base". |
| Snapshot digest (`src/task/mod.rs`, the "General-Purpose Project Memory" line) | every session start | One sentence: "Save the user's lasting instructions (always/never/from now on, corrections of how you work) as a rule in the same turn, or supersede the rule they change; not one-off requests." |
| `neurostrata_add_memory` description (`src/server.rs`) | every agent that sees the tool | One sentence after "Store a domain fact…": "Use it in the same turn when the user gives a lasting instruction (always/never/from now on, a correction of how you work), as a rule; not for one-off requests, choices or approvals." |
| `.agents/skills/neurostrata/SKILL.md` | agents that load the skill | The paragraph, where the skill says what to store. |

The builder lists every other copy of the old passing mention first (grep for
"user-provided facts", "user-told knowledge", "preferences, or rules") and
changes each one, so no surface keeps the old wording.

## Measurement

- **Baseline:** December, live: 11 of 16 real, 15 of 40 borderline and 29 of
  184 noise with a save in the same turn.
- **After:** once the change is in the installed build, replay two to three
  weeks of interactive sessions with the December method (user messages and
  whether the agent saved a memory in the same turn; label a random sample
  of 120 detector-fired and 120 non-fired messages with the same labeling
  prompt).
- **Read:** check that the saved memory is the instruction itself, not just
  any memory. Look at the saved rule's text in the same turn. December's
  number didn't check this.
- **Next step if it falls short:** if real instructions are still missed at
  about the December rate, bring the every-prompt reminder (revision 6) back
  to the user with these numbers. December has only 16 real instructions, so
  a small change won't show clearly. Two to three weeks of sessions are
  needed.

## Tests

- The tool-description test in `src/server.rs` (the one that reads
  `tool("neurostrata_add_memory")["description"]`) asserts the new sentence.
- A snapshot digest test asserts the new sentence is present once.
- The template test (if one exists for the installed AGENTS.md) asserts the
  paragraph is present once; otherwise add one.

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

## Left to the builder

- The exact place of the bullet in each file, and line wrapping.
- Whether SKILL.md has a natural spot; if not, a short "What to store" line.
