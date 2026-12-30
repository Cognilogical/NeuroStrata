# Capture: a reminder on every prompt to save lasting instructions

Status: design, revision 6 (after a Codex review of revision 5). The user
chose a reminder on every prompt with no detector on 29 Dec 2026. No code yet.

## Intent

When the user types an instruction meant to hold beyond the current turn
("from now on…", "never…", "I prefer…"), the agent should save it as a rule
without being reminded by the user. On every prompt the user types, the
prompt hook adds one fixed line to the agent's context. The agent's own model
decides whether the message holds a lasting instruction and, if it does,
saves it as a rule or supersedes the rule it changes. Nothing is saved
automatically, and the daemon takes no part.

Why: today a lasting instruction survives only if the agent thinks of saving
it, and the user has to repeat instructions in later sessions. Measured
offline on 3,758 user messages from 113 interactive December sessions:

- A word-pattern detector caught only about a quarter of the real lasting
  instructions, and two thirds of its firings were noise.
- An agent model given the line judged well. Among messages the detector
  fired on, it saved 11 of 13 real instructions, 9 of 30 borderline and 1 of
  77 noise. Among messages it skipped, it saved all 3 real, 2 of 10
  borderline and none of 107 noise.
- Scaled up, the line on every prompt brings about 100 real instructions
  against about 25 with the detector. It costs about 40 tokens per prompt,
  about 1,300 per session.

## Goals

- On every prompt the user types in a root session, the agent sees the line
  in the same turn, before it answers.
- Claude Code and OpenCode behave the same, checked by real runs on freshly
  installed plugin bundles.

## Non-goals

- Any detector, daemon call or new MCP tool.
- Saving anything automatically.
- A model inside the daemon (ruled out by the user); the agent's own model
  is the judge.
- Codex and the other harnesses in this piece of work. Each gets a tracked
  task at its priority.

## Anti-goals

The design has failed if any of these happen:

- The prompt waits on anything: the line is a constant, with no I/O.
- The line appears for a subagent's prompt, or more than once per prompt.
- The prompt text is written anywhere by this feature.

## How it works today

- **Claude Code.** The runner (`plugins/claude/cli-hook.mjs`) handles
  `UserPromptSubmit` and can return `hookSpecificOutput.additionalContext`.
  The branch runs only when a working-set scope exists. The Rust installer
  (`src/task/harness_plugins.rs`, the `ensure_claude_hook` calls) never
  registers `UserPromptSubmit` for Claude; it does for Codex
  (`CODEX_HOOK_EVENTS`).
- **OpenCode.** `initialize` in `plugins/core/index.ts` registers
  `ctx.session.hook('prompt')`, which injects nothing, and
  `ctx.session.hook('context')`, which can add text to each model request.
  Parentage is resolved in the context handler.

## Approaches considered

1. **Fixed line on every prompt (chosen).** No detector; the agent decides.
2. **Line only when a daemon detector fires** (revision 4): catches about a
   quarter as many real instructions and needs a detector, a hidden tool and
   a daemon call.
3. **Pending rows** (revisions 1-3): save the raw words as a pending rule.
   Dropped for detector noise and lifecycle complexity.

## Design

### The line

> NeuroStrata: if the user's message holds a lasting instruction (a
> preference, rule or way of working meant to hold beyond this turn), save it
> as a rule with `neurostrata_add_memory`, or supersede the rule it changes.
> Otherwise ignore this line.

One shared constant in plugin core, used by both harnesses.

### When it is added

- On a prompt the user submits, in a root session, when capture is on.
- **Root session needs positive evidence.** Claude: the hook payload marks
  no subagent (`isSubagent(event)` false). OpenCode: the host session lookup
  succeeds and returns the session with no `parentID`. A missing host
  lookup, a failed or malformed lookup, or a session the plugin has not seen
  created means skip. The existing `sessionOwnsRootSlot`, which treats
  unknown sessions as roots, is not used for this.
- **Switch.** A new boolean `capture` field in `PluginConfig`, read by the
  existing `resolveConfig`. When absent it takes the default; an explicit
  `false` wins over the default, and so does `NEUROSTRATA_CAPTURE=0`. A
  malformed value counts as absent. The default (on or off for existing
  installs) is a question for the user before release; the measurement
  supports on.

### Per harness

- **Claude Code.** The installer adds a `UserPromptSubmit` hook (no
  matcher), once, keeping foreign hooks. The runner's `UserPromptSubmit`
  branch becomes constant-only: it adds the line to `additionalContext` and
  does nothing else. It does not run the working-set prompt cycle, which
  Claude never had because the hook was never registered, and it makes no
  daemon call or state write. Process start and the config read are the
  only costs. If the runner fails, it answers `{}` as it does today, and
  that prompt gets no line.
- **OpenCode.** The `prompt` hook confirms a root session (above) and sets
  a per-session in-memory flag, "reminder owed". The `context` hook, when
  the flag is set, appends the line at the end of `event.system`, after any
  existing working-set text, and clears the flag. No prompt ids are used:
  two prompts queued before a model request share one line, and a cancelled
  request that took the line leaves the next prompt to set it again. A
  session end, clear or compaction clears the flag. Step 0 of the plan
  records the real callback order from an installed OpenCode. If the
  context hook can run before the prompt hook for the same turn, the line
  lands on that turn's next model request, or the next turn's.
- The plugin core is shared by all harnesses. The line is added only when
  the harness name passed to `createHarnessPlugin` is Claude Code or
  OpenCode. The bundled `dist` files are rebuilt, and tests run against
  freshly installed bundles.

### Edge cases

| Case | Outcome |
| --- | --- |
| Capture off, absent config with default off, malformed value | No line |
| Subagent or child session; unknown, failed or malformed parent lookup | No line |
| Claude runner throws or times out | `{}`, no line, prompt goes on |
| No working-set scope (Claude) | Line still added |
| Daemon down or slow | No effect: the line needs no daemon |
| OpenCode: two prompts before one model request | One line |
| OpenCode: request cancelled after taking the line | Next prompt sets it again |
| OpenCode: session end, clear or compaction with the flag set | Flag cleared, no line |
| OpenCode: context hook runs again in the same turn | No second line |
| Other harnesses | No line |

## Tests

- Claude installer: adds `UserPromptSubmit` once and keeps foreign hooks.
- Claude runner: a root prompt gets the line in `additionalContext`, with or
  without a working-set scope; a subagent prompt doesn't; capture off adds
  nothing.
- OpenCode: the line is added to the first model request after a prompt,
  once, and not for a child session; capture off adds nothing.
- Other harnesses get no line.
- Claude runner: the prompt branch makes no daemon call and writes no
  working-set state, tested with the daemon unavailable.
- Config: absent, explicit false, `NEUROSTRATA_CAPTURE=0` and malformed
  values, in both bundles.
- Every row of the edge-case table.
- Real runs in Claude Code and OpenCode with freshly installed bundles: a
  typed "from now on, …" prompt shows the line and the agent saves a rule; a
  prompt that changes a stored rule leads the agent to supersede it; a "go
  ahead" prompt shows the line and the agent saves nothing.

## Constraints

- New reply content: the line in the prompt hook's output. It is approved
  with this design.
- The line counts toward each harness's hook output size alongside the
  existing working-set text; it is about 300 bytes.

## Open questions for the user

1. **Claude's prompt hook and the working set.** Registering
   `UserPromptSubmit` for Claude reaches the runner's existing prompt
   branch, which, when a hook was registered by hand, runs working-set
   activation (neighbor expansion, daemon calls, state writes; tested in
   `plugins/claude/test.mjs`). Either the installed hook runs both (that
   activation turns on for every Claude install), or the branch becomes
   reminder-only and Claude's working-set prompt activation is retired with
   its test and doc line.
2. **Default for existing installs.** Should capture be on by default
   (the measurement supports on), or off until each user turns it on?

## Review findings settled for the plan (revision 6 review)

- OpenCode delivery order is not known from the code. Step 0 of the plan
  traces the real `prompt` and `context` callback order and ids in an
  installed OpenCode. If the line can't reliably reach the same turn, the
  plan narrows OpenCode's goal to "this or the next model request" and says
  so.
- Root checks must not add prompt-time waiting: OpenCode reuses the
  parentage the plugin already records from session events and the context
  handler, accepts a session confirmed by the host lookup even when its
  creation event was missed (resume, reload), and treats null, empty,
  mismatched, malformed and self-parent lookups as "not a root".
- The flag belongs to a session epoch: a lookup or older context callback
  that finishes after an end, clear or compaction can't set or take the
  flag of the new epoch.
- Claude: a runner timeout or failure answers `{}` (no line); the plan
  tests both separately.
- The line names the tool by its plain name; each harness's MCP prefix
  (`mcp__neurostrata__…`) is applied where the harness needs it.
- The installer collapses existing duplicate NeuroStrata `UserPromptSubmit`
  entries to one.
- "No daemon call" is tested by counting calls on a stub client, not by
  stopping the daemon.

## Left to the builder

- The line's exact wording, within the meaning above.
- Where the evidence lives: the measurement scripts and labels are in the
  user's private job folder (`.claude/jobs/b420ae7f/tmp/kzui/`) and facts
  a243c777, 66288822 and 039d5bb2; raw messages are never committed.
- Where the constant lives in plugin core.

## Follow-ups to file when the plan is written

- Codex and the other harnesses.
- Once it is on, measure on real sessions how often the agent saves a rule
  after the line, and whether it saves one-off requests.
