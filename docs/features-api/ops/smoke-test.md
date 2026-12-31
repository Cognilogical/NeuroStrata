# Smoke test of the built program

`scripts/smoke-test.mjs` runs a built `neurostrata-mcp` the way a user's agent
does, on a clean Linux machine. It starts the daemon through the MCP program,
restarts it, runs real sessions of Claude Code, Codex, OpenCode, Copilot CLI, Pi,
Hermes, Antigravity CLI and Muse Code against a scripted model, and opens a store
that an older release wrote. Each check prints one `PASS`, `FAIL` or `SKIP` line.

The script holds the order of the checks; the sessions and what is asked of them
are in `scripts/smoke/`, one file per topic.

The Rust tests cover the daemon's functions in-process, and the plugin tests
cover the plugin code against stand-in hosts. Neither runs the built program
with a real agent, so neither sees what the model is actually sent. This script
checks only that part.

## What it checks

| Check                          | What has to happen                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| ------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `start`                        | The first MCP program finds no daemon, starts one, and answers a tool call, without saying the daemon is not running.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `<agent> rules`                | A pinned rule is in the session's first request that offers the model tools.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `<agent> file-memory`          | A fact tied to a file reaches the model when the agent touches that file, and only once.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `<agent> claim`                | A task claimed through the agent is held by the agent's real session, and another session cannot take it.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `<agent> compact`              | Compacting the running session writes a new handoff note on the task (one that was not there just before), with the right reason, and the claim stays live.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `<agent> after-compact`        | The first request after the compaction that offers tools carries the whole handoff note back to the agent, and the whole pinned rule.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `<agent> end`                  | Ending the session writes a new latest note, after or in place of the compaction note, and ends the claim.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `<agent> session`              | The agent program ran its whole first session and ended without an error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `restart`                      | `neurostrata-mcp shutdown` stops the daemon, and the next MCP program starts a new one.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `kept`                         | The rule, fact and task rows read back the same after the restart: every stored value, at any depth, unchanged. A field the program adds may appear. The rule and fact must still come up, by id, in NeuroStrata's own search, which leaves out retired and archived rows. The task must still be listed by `neurostrata_task_list` and not be archived.                                                                                                                                                                                                                                                                                                    |
| `<agent> next`                 | The agent's next session in the same folder gets the last handoff note, whole, in its first request that offers tools, and the task has one end note.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `<agent> corrected-rule`       | After a pinned rule is corrected, the next session's first request that offers tools has the new text, and no request has the old one.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `<agent> next-session`         | The agent program ran its next session and ended without an error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `<agent> cold-start`           | With the daemon stopped, the agent's own session starts it: its first NeuroStrata call is answered, and exactly one daemon runs. The first request that offers the model tools has every rule whole. No request has a rule that was replaced before the session. In OpenCode no request after the first says that NeuroStrata is not answering. Hermes runs its sessions in one background program that keeps its MCP program, so the test stops that program first, as after a reboot.                                                                                                                                                                     |
| `<agent> cold-start-note`      | Claude Code, Codex, OpenCode, Pi, Hermes, Antigravity and Muse Code: the handoff note that was waiting comes once and whole. When the first request shows the saved rules, under the line `NeuroStrata is not answering; these rules may be out of date.`, the note comes with the first hook or model call after the daemon is up: by the second request, in Claude Code by the third. Otherwise the first request has it. For the last four the test leaves the note itself: Claude Code's hook runner is told of a session that claims the task and ends.                                                                                                |
| `<agent> mid-rule`             | When the pinned rule is corrected during a running session, the very next request has the new text. In OpenCode and Pi no plugin text holds the old one any more. In Pi and Hermes the next request is the first one of the next prompt (see [Limits](#limits)).                                                                                                                                                                                                                                                                                                                                                                                            |
| `<agent> restart-once`         | After a clean daemon restart during the session, the first hook sends each rule once more, and no later one does. In Claude Code that is the first file read (its hooks leave out `neurostrata_task_list`), in Copilot CLI, Codex, Antigravity and Muse Code any tool, and in Hermes the next prompt. A hook agent that started with the saved rules holds one more copy of the rule that was not corrected. OpenCode and Pi hold each rule exactly once in every request.                                                                                                                                                                                  |
| `<agent> across-restart`       | When the daemon is restarted cleanly during a running session (stopped, then a new one started), the agent's next NeuroStrata call reaches the new daemon.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `<agent> live-session`         | The agent program ran this third session and ended without an error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `<agent> daemon-down`          | The daemon stops during a session and stays away for two model calls. The agent's rules are in every request, and, except in Hermes, none says that they could not be loaded. OpenCode and Pi show them under the line `NeuroStrata is not answering; these rules may be out of date.`, which is gone from the first request after the daemon is back. In the hook agents the conversation holds one copy until the daemon is back and exactly one more after that. Hermes's only hook that reaches the model runs at a prompt, where it cannot tell whether the rules were shown, so each prompt without a daemon says once that they can't be loaded yet. |
| `<agent> down-session`         | The agent program ran that session and ended without an error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `<agent> daemon-frozen`        | The one daemon is frozen (SIGSTOP) during a session, so it takes calls and never answers, and is still frozen two file reads later. Each file read still ends within 30 seconds, the time limit Copilot CLI sets for one hook; the rules stay in every request, once; OpenCode and Pi say that they may be out of date. Each Hermes prompt says once that they can't be loaded yet, as in `daemon-down`.                                                                                                                                                                                                                                                    |
| `<agent> start-report-hangs`   | Claude Code, Codex and Copilot CLI: the daemon does not answer the session's report of its own start and answers every other call at once. The start hook still shows the whole pinned rule, without the line that the rules could not be loaded, and takes at most 6 s; the first request has the rule too. The report is held back in the hook process, not in the daemon.                                                                                                                                                                                                                                                                                |
| `<agent> frozen-session`       | The agent program ran that session and ended without an error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `<agent> resume-rules`         | Claude Code, Codex, Copilot CLI, Pi, Hermes, Antigravity and Muse Code: a session gets its rules and a correction of one, and ends. The agent's own resume option goes on with it in a new process, and the first request there holds each current rule whole.                                                                                                                                                                                                                                                                                                                                                                                              |
| `<agent> resume-old-rules`     | The agents of `resume-rules`: in the first session one rule is corrected and another retired. The resumed session holds neither old text more often than the agent itself keeps it: once where the conversation still has the start of the first session, never in Pi, Copilot CLI and Muse Code, which write that text anew.                                                                                                                                                                                                                                                                                                                               |
| `<agent> resume-note-copies`   | Pi, Hermes, Antigravity and Muse Code: the first session starts with the waiting handoff note, whole. Every resumed request in Pi and Hermes holds it twice, both whole: the daemon answers every start with the note, a resume too, and these two keep the first copy in the conversation. In Antigravity and Muse Code no request holds it twice, or only a part of it.                                                                                                                                                                                                                                                                                   |
| `<agent> resumed-session`      | The agent program ran that resumed session and ended without an error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `<agent> long-rule-ahead`      | Claude Code, Codex, Copilot CLI (there also with Claude Code's hooks, `-both`), Hermes and Muse Code: two rules come during a session, one longer than a tool hook carries and behind it one that fits. The one that fits is whole in every request after them, once; the long one is only named.                                                                                                                                                                                                                                                                                                                                                           |
| `<agent> many-rules`           | Pi, Hermes, Antigravity and Muse Code: four pinned rules of about 6,400 characters are there when a session starts, more than one hook carries in Hermes and Muse Code. After four tool calls each stands whole in the conversation, once, and no request holds only a part of one.                                                                                                                                                                                                                                                                                                                                                                         |
| `<agent> many-session`         | The agent program ran that session and ended without an error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `<agent> many-rules-claimed`   | The same session, but it claims its task first. The claim's reply may bring all four rules, so this check does not show that a hook brings any (`many-rules` does): at the end the model has each rule whole, and no hook brings one twice or only a part of one.                                                                                                                                                                                                                                                                                                                                                                                           |
| `<agent> many-claim`           | In that session the claim is held by the session's own id up to the last prompt, with no handoff note of an end before it. In Pi the end then writes a note and ends the claim.                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `<agent> wide-rule`            | Pi, Hermes, Antigravity and Muse Code: a rule of 9,000 two-byte letters and a short one. The short one is there whole; the wide one is whole or named by its id, and no request holds only a part of it. Muse Code drops a hook's output over 16,384 bytes without a message.                                                                                                                                                                                                                                                                                                                                                                               |
| `<agent> full-rules`           | Pi, Hermes, Antigravity and Muse Code: an answer reports more tokens than the model holds, and the agent compacts by itself. Before that each request holds the pinned rule once. After it the whole rule is there again: in Pi and Hermes from the first prompt on, in Antigravity and Muse Code from the request after the next tool call on.                                                                                                                                                                                                                                                                                                             |
| `<agent> full-old-rules`       | In that session one rule is corrected and another retired before the compaction. After it neither old text comes back. Hermes and Muse Code keep the start of the conversation, with one copy of each in it; no second one may appear.                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `<agent> full-note-once`       | That session starts with the waiting handoff note, whole. No request after the compaction holds it twice, or only a part of it.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `<agent> full-session`         | The agent program ran that session and ended without an error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `hermes session-end`           | A session of Hermes's own command line (`hermes chat -q`) claims the task and closes: that writes a handoff note and ends the claim, before the test stops anything of Hermes.                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `hermes many-resumed`          | A session claims its task and closes, and Hermes's background program ends. Then four rules of about 6,400 characters are saved, and another background program, with another process id, goes on with the session for six prompts. At the end each rule is there whole, once.                                                                                                                                                                                                                                                                                                                                                                              |
| `hermes subagent-start`        | The first request of a subagent holds the whole pinned rule, once. A Hermes subagent has one prompt, so a rule corrected while it runs cannot reach it.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `copilot compacted-rule`       | Copilot CLI compacts on its own in a session without a claim. After the next tool call the model has the whole pinned rule again.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `copilot beside-claude`        | In a project set up for both Copilot CLI and Claude Code, whose hooks Copilot CLI runs too, each request holds the rule exactly once. The linked file's fact, which only Claude Code's hook brings, shows that those hooks ran.                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `copilot both-session`         | Copilot CLI ran that session and ended without an error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `copilot long-rule`            | A rule of about 12,000 bytes that is there when the session starts stands whole in every request, once.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `copilot long-rule-later`      | Copilot CLI passes on only 10,240 characters from the hooks of one tool call. A rule of that length added during a session is named after the next tool call and never cut; when the session is resumed, it stands whole in every request and is not named as not shown again.                                                                                                                                                                                                                                                                                                                                                                              |
| `copilot long-session`         | Copilot CLI ran those three sessions and ended each without an error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `copilot long-rules-many`      | One rule of about 40,000 characters and four of about 9,000 are there when a session starts: each stands whole in every request, once.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `copilot long-rules-two`       | The same with one rule of 30,000 characters and one of 15,000.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `copilot resume-note`          | A Claude Code session left a handoff note. The first request of a Copilot CLI session, and again of that session resumed, holds the rule, NeuroStrata's context block and the note, each once. Needs Claude Code.                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `copilot ...-both`             | Each of these six with Claude Code's hooks in the project too. Both sets may then bring a rule at a start, so it must be there at least once.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `copilot subagent-rule-both`   | `subagent-rule` with Claude Code's hooks in the project too: the subagent starts with the rule whole, in its launch briefs or else in one rules block, nothing of the briefs comes again, and the corrected rule comes once.                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `<agent> subagent-compacted`   | Codex and Copilot CLI: a subagent compacts on its own. After its next tool call its model has the whole pinned rule again.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `<agent> subagent-slow-lookup` | Claude Code, Codex and Copilot CLI: the daemon answers the plugin's task lookup too late and every other call at once, from the moment a subagent is launched. The subagent's first request still has the whole pinned rule. The lookup is held back in the hook process, not in the daemon.                                                                                                                                                                                                                                                                                                                                                                |
| `claude clear`                 | After `/clear`, the new session holds the task the old one claimed.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `claude after-clear`           | The first request after `/clear` carries the task's latest handoff note and the pinned rule, both whole.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `claude clear-session`         | Claude Code ran the `/clear` session and ended without an error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `opencode beside`              | A second session on the same OpenCode server neither takes nor is shown the task the first session holds.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `opencode resume`              | The first session goes on after the second one and still holds its claim.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `opencode two-sessions`        | OpenCode ran both sessions and ended without an error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `opencode auto-compact`        | With a small context window, OpenCode compacts by itself, and that writes a new handoff note.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `opencode auto-session`        | OpenCode ran that session and ended without an error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `<agent> edit-refused`         | Codex and OpenCode, in a new project with no task in progress: an edit before any claim leaves the file byte for byte unchanged, and the same edit works once the task is claimed.                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `<agent> edit-allowed`         | The same edit after the claim changes the file.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `<agent> gate-session`         | The agent program ran that session and ended without an error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `<agent> subagent`             | A subagent the agent starts is told its parent's task in its first request, and no other task.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `<agent> subagent-rule`        | Claude Code, Codex, OpenCode, Copilot CLI, Antigravity and Muse Code: a subagent starts with the pinned rule. When the rule is corrected while it runs, its next request has the new text, and the parent gets it too. OpenCode's parent goes on while its subagent runs, so it is judged from its first request after the subagent's last one.                                                                                                                                                                                                                                                                                                             |
| `<agent> parent-claim`         | The parent still holds its claim after the subagent ends, read again over 10 seconds.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `<agent> subagent-session`     | The agent program ran that session and ended without an error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `<agent> worktree-compact`     | Claude Code and OpenCode: a session in a second git worktree that claimed the task for the first one writes a handoff note when it compacts, and the claim stays live.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `<agent> worktree-end`         | Ending that session ends the claim and writes a new note.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `<agent> worktree-session`     | The agent program ran that session and ended without an error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `upgrade`                      | The program reads back the rule, fact and task that the older release wrote, by the same rule as `kept`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `upgrade-hooks`                | In a project whose Claude Code hooks the older release installed, the new program's first call leaves the same hook and plugin files it installs in a new project.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `claude upgraded-session`      | A Claude Code session in that project claims the task under its own session id, which only working hooks can tell NeuroStrata.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `<agent> upgrade-open`         | Claude Code, Codex and OpenCode: the program is replaced by the new one, and its daemon restarted, while a session is open. The older release's plugin files are replaced by the time the session has claimed its task, and in Claude Code and Codex a rule corrected after that comes with the next request.                                                                                                                                                                                                                                                                                                                                               |
| `<agent> upgrade-open-rules`   | In that session no request is without the rules. A rule corrected right after the program was replaced, before the claim, comes with the next request, and so does one corrected after the claim. `SKIP` when the older release is from before 1.20.0, which showed these agents no rules; a later one that shows none fails.                                                                                                                                                                                                                                                                                                                               |
| `<agent> upgrade-new`          | The same as `upgrade-open` for a session started after the upgrade, beside the older release's plugin files.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `<agent> upgrade-new-rules`    | The same as `upgrade-open-rules` for that session.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `<agent> upgrade-lines`        | Claude Code, Codex and OpenCode: the session file `.NeuroStrata/active_session.json` after the claim and after the next write. Its rule lines, for a start without the daemon and for an older plugin that still runs, hold the current rule once. The file has no replaced or retired rule, and not an older daemon's list of which rule each line was.                                                                                                                                                                                                                                                                                                    |
| `upgrade-files`                | The same for the plugin files of OpenClaw, which no session here runs, and of Hermes, after the first write of the new program, which archives a rule, and again after a correction: the lines hold the current rule once, and no replaced or retired one. Those writes refresh OpenClaw's plugin. v1.20.0's plugin for Hermes is no longer shipped and stays as it was until the first snapshot, which installs the new one in `.hermes/plugins/neurostrata` and removes the old program file and `.hermes/plugins/neurostrata.json`.                                                                                                                      |
| `opencode upgrade-restart`     | OpenCode, started again after the upgrade, shows the corrected rule once in every request and the old text in none.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `stop`                         | Every `neurostrata-mcp shutdown` in the run worked, and at least one ran.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `plan`                         | Every session that ran is in the run's plan; the pages script refuses a run with one that is not.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |

`<agent>` is `claude`, `codex`, `opencode`, `opencode-code`, `copilot`, `pi`, `hermes`, `antigravity` or `muse`. The last four run `rules`, `corrected-rule`, `cold-start`, `cold-start-note`, `mid-rule`, `restart-once`, `across-restart`, `daemon-down`, `daemon-frozen`, `resume-rules`, the checks that name them and the checks that their sessions ended well. They run after all checks of the others, except the `upgrade` checks. Copilot CLI runs `rules`, `corrected-rule`, `cold-start`, `mid-rule`, `restart-once`, `across-restart`, `daemon-down`, `daemon-frozen`, `start-report-hangs`, `resume-rules`, `resume-old-rules`, `long-rule-ahead`, `subagent-rule`, `subagent-compacted`, `subagent-slow-lookup`, `beside-claude`, `long-rule`, `long-rule-later`, `long-rules-many`, `long-rules-two`, `resume-note` and the checks that its sessions ended well; the checks on claims and handoff notes leave it out. `opencode-code` is OpenCode in Code Mode, its default, where the model calls NeuroStrata through one `execute` tool; `opencode` runs the tools directly. Every check looks for random
words the script made up, or for the whole text of a note the script read
from the store, never for NeuroStrata's wording. The exceptions:

- `start` fails on a message saying the daemon is not running.
- `claim` reads the refusal's error flag or leading `ERROR`, and its code, or
  its wording in programs older than the codes.
- `daemon-down` and `daemon-frozen` look for the line quoted above and for the
  ones that say the rules could not be loaded, or can't be loaded yet.
- `cold-start`, `cold-start-note` and `restart-once` look for that same quoted
  line, which marks the saved rules a session started with.
- `compact`, `after-compact`, `end`, `next`, `cold-start-note`, `resume-note`,
  `resume-note-copies` and `full-note-once` find handoff notes by their
  `handoff (<reason>, <time>): ` header, the same way NeuroStrata reads them
  back.
- `resume-note` counts the header of NeuroStrata's context block.
- `upgrade-lines` knows the names of the session file's rule fields.
- `compacted-rule` tells Copilot CLI's request for a summary by its first words.
- `full-rules`, `full-old-rules` and `full-note-once` tell the compacted
  conversation by the words Pi, Hermes, Antigravity and Muse Code put above
  their summary.
- Antigravity's request for a summary, and the helpers that Hermes and Muse Code
  run beside a conversation, are told by their words.

A check that needs
another one which failed prints `FAIL ... not run`, so it never counts as
passed.

## Run it

It refuses to run anywhere but Linux in a container or on a GitHub-hosted
runner, and it refuses when port 34343 is in use. It uses its own home folder,
so it never touches your store. Give the container its own network, as
`podman run` does by default: with `--network host`, a daemon the test starts
on port 34343 is the one your own agents would reach while it runs.

The published Linux builds need glibc 2.43, so use Ubuntu 26.04. Build a
small image once. The build needs no files from the checkout, so it reads
the Containerfile from standard input with no build folder:

```sh
podman build -t neurostrata-smoke - <<'EOF'
FROM docker.io/library/ubuntu:26.04
COPY --from=docker.io/library/node:22 /usr/local /usr/local
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends \
      git ca-certificates curl && rm -rf /var/lib/apt/lists/*
EOF
```

Get the program to test and an older release, each with its checksum. For
main, test the nightly build against v1.19.1:

```sh
mkdir -p smoke/new smoke/old
gh release download nightly -R Cognilogical/NeuroStrata -D smoke/new \
  -p 'neurostrata-mcp-nightly-linux-amd64.tar.gz' -p SHA256SUMS
gh release download v1.19.1 -R Cognilogical/NeuroStrata -D smoke/old \
  -p 'neurostrata-mcp-linux-amd64.tar.gz' -p SHA256SUMS
for d in smoke/new smoke/old; do
  (cd "$d" && sha256sum --check --ignore-missing SHA256SUMS && tar -xzf ./*.tar.gz)
done
```

A program you built yourself on Linux works too: add
`-v "$PWD/target/release:/build:ro"` to the command below and pass
`--binary /build/neurostrata-mcp`.

Then run the script in a container. The named volume keeps the 547 MB search
model between runs. Do not let two runs share one volume at the same time.
`--init` makes sure the daemons the test stops are reaped. Hermes needs about 3 GB
of memory with the daemon.

```sh
mkdir -p smoke/logs
podman run --rm --init --memory 4g --cpus 2 \
  -v "$PWD/scripts:/scripts:ro" -v "$PWD/smoke:/smoke:ro" \
  -v "$PWD/smoke/logs:/logs" \
  -v neurostrata-smoke-models:/models \
  neurostrata-smoke node /scripts/smoke-test.mjs \
  --binary /smoke/new/dist/linux/neurostrata-mcp \
  --old-binary /smoke/old/dist/linux/neurostrata-mcp \
  --model-cache /models --logs /logs
```

The first run with a new volume downloads the model, so it is also the only
run that covers a slow first start.

To save time, run groups of agents in containers of their own at the same time.
`--skip` names the agents a group leaves out. Give each group its own model
volume and leave out `upgrade` in all but one:

```sh
smoke() { # NAME SKIP [MORE...]
  name=$1 skip=$2
  shift 2
  podman run --rm --init --memory 4g --cpus 2 \
    -v "$PWD/scripts:/scripts:ro" -v "$PWD/smoke:/smoke:ro" \
    -v "$PWD/smoke/logs:/logs" -v "neurostrata-smoke-models-$name:/models" \
    neurostrata-smoke node /scripts/smoke-test.mjs \
    --binary /smoke/new/dist/linux/neurostrata-mcp \
    --old-binary /smoke/old/dist/linux/neurostrata-mcp \
    --model-cache /models --logs /logs --keep --skip "$skip" "$@" \
    > "smoke/logs/$name.txt" 2>&1
}
smoke older pi,hermes,antigravity,muse &
smoke hermes claude,codex,opencode,copilot,pi,antigravity,muse,upgrade &
smoke three claude,codex,opencode,copilot,hermes,upgrade &
wait
```

The harness pages still need one run with all agents.

| Flag                   | Meaning                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `--binary PATH`        | The program to test. Required.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `--old-binary PATH`    | An older release, which writes the store for `upgrade`. Required, and must not be the same file. Unless `upgrade` is skipped, when both programs answer `--version`, both versions must read as x.y.z and the older one must be no higher than `--binary`'s. A `--version` that fails is not refused: it fails `start` or `upgrade`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `--model-cache DIR`    | A folder only this test uses, for the search model. Without it, the model is downloaded each run.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `--skip NAME[,NAME]`   | Leaves out `claude`, `codex`, `opencode`, `copilot`, `pi`, `hermes`, `antigravity`, `muse`, `handoff` (claims, compaction, notes, `next`, and Codex's file memory, which needs a claim; the first session then only reads, plus touches the file in Claude Code and OpenCode, and the next session still runs for `corrected-rule`; also every case that claims, compacts or reads notes, such as `cold-start-note`, `resume-note-copies`, `many-rules-claimed`, `many-claim`, `session-end`, `many-resumed`, the `full-*` checks, `compacted-rule`, `subagent-compacted`, Claude Code's and Codex's `subagent-slow-lookup`, `resume-note`, `clear`, `worktree-compact`, `subagent`, `beside`, `auto-compact` and `edit-allowed`, with the sessions behind them and `edit-refused`) or `upgrade` (with `upgrade-hooks`, `claude upgraded-session` and the `upgrade-*` checks). |
| `--ask-codex-trust`    | Codex only. Runs Codex without its option to skip hook trust. Codex opens once per test project on your terminal, so that you trust the hooks in its own prompt. The time you take counts against no limit. Needs `podman run -it`. See below.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `--skip-trust-prompts` | Off by default, and refused outside a container. Lets Pi, Antigravity and Muse Code run with their own options that skip a trust or permission prompt. See below.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `--keep`               | Keeps the whole temporary folder, after a pass too.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `--logs DIR`           | After a failure, an interruption or with `--keep`, copies the logs to a new folder in `DIR`; without `--keep` the rest of the temporary folder is removed. Without it, the whole temporary folder is kept after a failure.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |

In a container the test starts Codex with `--dangerously-bypass-hook-trust`,
because the container is thrown away and nobody is there to answer. Outside
one, as on a GitHub-hosted runner, it never does: the Codex checks print
`SKIP` with the reason, unless a person is asked. To test
with Codex's own trust step instead, run the container with `-it` and add
`--ask-codex-trust --skip claude,opencode,copilot,pi,hermes,antigravity,muse,upgrade`.
Codex opens four times, once per project. Each time:

1. "Hooks need review" appears: choose "Trust all and continue".
2. If Codex offers a newer model, choose "Use existing model".
3. Type `/quit`. The test goes on by itself.

Without that trust Codex runs no hook, and `codex rules` fails.

Copilot CLI needs no account here: it runs offline against the scripted
model, with `--trust-folder`, its own option to trust the test's folder.

Pi, Hermes, Antigravity and Muse Code run without a login, with a dummy key for
the scripted model. Pi and Muse Code load a project's hooks only from a folder a
person trusted, and Antigravity refuses NeuroStrata's tools without an allow rule.
Nobody is there to answer, so without `--skip-trust-prompts`:

- Pi loads NeuroStrata's installed plugin from the user's own extensions folder,
  and Muse Code gets the installed hooks in its user settings. Neither needs
  trust there. That these agents load what NeuroStrata installs in the project
  is then not tested.
- `cold-start`, `cold-start-note`, `mid-rule`, `restart-once`, `across-restart`,
  `live-session`, `many-rules-claimed` and `many-claim` print `SKIP` with the
  reason for Antigravity and Muse Code, and so do `subagent-rule` and
  `subagent-session` for Muse Code.

`run.json` and the harness pages say what was not tested. With
`--skip-trust-prompts` Pi gets `--approve`, Muse Code `--trust-workspace` and
`--approval-mode never`, and Antigravity a rule that allows NeuroStrata's tools;
the hooks then run from the project folder, and all checks run. The pages of
these three say in one line what was skipped. Hermes needs none of this. If Pi
or Hermes asks a person something in the middle of a session, the session fails
and the message holds the question.

In Pi and Hermes, NeuroStrata's plugin adds rules only at a prompt. The test sends
one prompt per scripted turn, all in one running program (`pi --mode rpc`,
`hermes acp`), and judges the first request of each prompt.

Hermes, Antigravity and Muse Code come with installers of their own. The log
folder has an `npm-<agent>.log` for each agent, with the command and what it said.
Hermes's installer may add the system package `libatomic1`, so on a GitHub-hosted
runner leave Hermes out if other steps follow.

Exit codes: 0 when nothing failed, 1 when a check failed, 2 when the script
refused to run. After a failure the last line names the folder with the logs,
which `--logs /logs` keeps in `smoke/logs` after the container is gone:
each program's output (up to 20 MB each), the daemon's status, and every
model request the scripted model answered, except token counts and routes it
does not serve. Each agent session's model takes at most 200 requests of up to
4 MB each, 200 MB in all; past that a request is refused and logged without
its body. A check that reads that session fails with "capture limit
reached", and the checks that need it are not run.

The logs folder also holds two files for the harness pages (below):

- `run.json`: the versions, each harness's package and mode, what the run did
  not test for it, whether `--skip-trust-prompts` was given, the planned
  sessions and whether each ran, the markers the run used, and whether the run
  ended or was interrupted, plus hashes and lengths of the machine's user and
  folder names for the pages' privacy check, and the names of the checks that
  failed.
- `capture.jsonl`: one line per model request on every route (token counts
  and unserved routes too), per call the model made, per call result, and
  per driver event (a prompt, `/clear`, a compaction, a subagent spawn, an
  end, a daemon restart). It has its own budget, 20,000 lines and 20 MB; past
  that `run.json` says the capture is incomplete. It never changes a check.

The cache-key fields (`prompt_cache_key`, `metadata.user_id` and
`cache_control` ids) are hashed in the copies written to the logs, and only
an allowlist of headers is kept. Other ids in a request body are not
hashed, so keep the logs local.

A run that passes deletes its logs unless `--keep` is given.

## Harness pages

`docs/features-api/harness-specs/` holds one page per harness and mode
(`claude-code.md`, `codex.md`, `opencode.md`, `opencode-code.md`); the script
also makes `copilot.md`, `pi.md`, `hermes.md`, `antigravity.md` and `muse.md`.
Each page says, per session, what reached the model: where the harness puts its
own instructions, the tools it offers, each piece of NeuroStrata text with where
it landed and its size, and what changed between requests. To make them:

```sh
# 1. A full run with no --skip, keeping the logs; it prints the run folder.
podman run ... node /scripts/smoke-test.mjs ... --logs /logs --keep
# 2. The pages, from that folder as the host sees it (under smoke/logs).
node scripts/harness-pages.mjs --run smoke/logs/neurostrata-smoke-XXXXXX \
  --out docs/features-api/harness-specs
# 3. Format them as the rest of the docs are.
npx prettier --write docs/features-api/harness-specs
```

The page script needs no container, network or program. It refuses a run
that was interrupted, used `--skip`, had a session fail to run, or lost capture
lines, or had requests refused at the capture limit; `--partial` makes pages
anyway, marked "Partial run". Each page names the checks that failed for its
harness in that run and what the run did not test for it, so two runs give the
same pages only when the same checks fail for each harness; a check that belongs
to no harness, such as `stop`, shows on no page. It writes all pages in one step
and refuses any page holding a path of two or more parts (after a public URL
host, only one under `/Users`, `/home` or `/root`; after `file://`, `localhost`,
`127.x` or `[::1]`, any), a common key shape (`sk-`, GitHub's `ghp_`, `gho_`,
`ghu_`, `ghs_`, `ghr_` and `github_pat_`, `AKIA`, long hex or base64) or a user
or folder name from the machine the run used.

## What a run costs

The programs are installed on each run: Claude Code, Codex, OpenCode, Copilot CLI
and Pi from npm, the others with their own installers. In containers of their own
with two cores, on a busy machine and with the model already in the volume, the
four older agents and the upgrade checks took 13 minutes, Hermes 12, of which
almost 5 for its install, Pi and Muse Code together 5, and Antigravity 1. One run
with all agents has not been timed. The first run with a new volume adds about a
minute for the model download. The daemon peaked at about 1.1 GB; the older
agents fit in a container limited to 2 GB, Hermes needs about 3 GB.

The checks before `upgrade` may take 30 minutes, plus 10 each for Pi, Antigravity
and Muse Code and 25 for Hermes, whose install alone may take 13.

## Known results

A full isolated run with `--skip claude --keep` on 2026-12-27 passed all 68
enabled checks (20 Claude Code checks skipped). Codex, OpenCode and OpenCode
Code passed their enabled rules, memory, handoff, next, cold-start, subagent
and session checks; OpenCode also passed `worktree-*`, and `upgrade` and
`upgrade-hooks` passed. The file-memory epoch and mid-rule push checks
ran and passed for codex, opencode, and opencode-code. Claude Code was
not run in that pass, so its checks remain unverified here.

v1.19.1 writes `storage_hygiene.buffer_pool_mb` into every new config, and
newer programs refuse that megabyte key by design. Before `upgrade` starts the
program under test, the script moves the value to `store.buffer_pool_bytes`,
as a user upgrading from v1.19.1 must.

When v1.19.1 is the program under test, `claim` fails because v1.19.1 records
the session id the model passes, not the agent's real one. It writes no
handoff notes either, so `compact`, `after-compact`, `end` and `next` fail.
`--skip handoff` leaves all of them out.

## Limits

- The `claim` check reads the refusal's `[code: ...]`. Programs older than
  those codes are judged by the refusal's wording plus an unchanged live
  holder.
- Codex starts subagents only with its `multi_agent_v2` feature, which the
  test turns on. `codex exec` refuses `wait_agent`, so the parent waits with a
  short `sleep` while its subagent runs.
- Codex reads files through its shell, which brings no memory tied to a file.
  The test checks an edit there instead.
- Codex runs with `gpt-5.5`, the newest model this Codex version knows that
  still calls tools one by one. Newer models use code mode, which the test does
  not cover.
- The model is scripted. Nothing here checks that a real model follows a rule,
  or how well search ranks.
- Copilot CLI takes `--trust-folder` for a new session only. Without trust it
  loads no hooks from the project at a resume, neither NeuroStrata's own nor
  Claude Code's. For its resume the test copies those that are installed to
  `~/.copilot/hooks` in the test's own home, which needs no trust.
- While the daemon is frozen, NeuroStrata's guard refuses Codex's shell
  commands, so `daemon-frozen` times a refused command there.
- Linux only. Windows and macOS are not covered.
- OpenClaw is not run; `upgrade-files` only checks the session file and the
  plugin files of a project set up for it. OpenClaw 2026.7.1 does not load the
  plugin files NeuroStrata installs, so no rule reaches it. Hermes is run, but
  not in a session that goes on from an older release: v1.20.0's plugin files
  for it were never loaded by Hermes.
- NeuroStrata's Pi plugin gives Pi the whole list of rules at each prompt and
  adds nothing after a tool call. A rule corrected during a run comes with the
  next prompt, however many tool calls the run still makes. Pi would take text
  after a tool call; this plugin does not use that. `mid-rule` judges the next
  prompt. In Hermes only the hook at a prompt reaches the model.
- `full-note-once` asks that the model never has the note twice after a
  compaction. Pi and Antigravity drop the note there, and one new copy after that
  passes.
- After a compaction Antigravity's first model call goes without the Golden
  Rules: its transcript shows the compaction only after that call has started.
  The following call has them again, and `full-rules` asks for that.
- In headless mode Antigravity refuses NeuroStrata's tools unless its settings
  have an allow rule for them, such as `mcp(neurostrata/*)`.
- Muse Code's installer takes the newest release, so two runs can test different
  versions. `run.json` and the page name the one that was installed. The test
  turns its background updates off, and a session fails if the version changed.
- Antigravity updates itself too, and no switch for that is known. The page names
  the version that was downloaded.
- The test downloads Antigravity for x64 only and skips it on other machines.
- `upgrade-open-rules` and `upgrade-new-rules` need an `--old-binary` that
  shows its rules to the agent. v1.19.1 does not, so they are skipped; give a
  later build to run them.
- In `upgrade-open-rules` OpenCode 2.6.6 loads the replaced plugin file by
  itself. A version that does not would show the correction only after its
  restart, which NeuroStrata accepts, and would fail this check.
- `/clear` is tested in Claude Code only. Codex can clear only in an
  interactive terminal session, which needs a pseudo-terminal; `codex exec`,
  which the test drives, has no `/clear`.
- `across-restart` stops the daemon cleanly. A crash is not tested here:
  whether written memories survive a killed daemon is a test of the store's
  write-ahead log, not of an agent session.

## Raising the agent versions

Each agent program is pinned in the script, in `scripts/smoke/agents.mjs` and
`scripts/smoke/more-agents.mjs`, except Muse Code. For the npm packages raise
`pkg`. For Hermes also set the commit of the release in `installer`, and for
Antigravity the address and the SHA-512 sum there. Muse Code always comes in its
newest release. Run the script and check the agent's lines before committing the
change.
