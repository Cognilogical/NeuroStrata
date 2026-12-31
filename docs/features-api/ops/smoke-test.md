# Smoke test of the built program

`scripts/smoke-test.mjs` runs a built `neurostrata-mcp` the way a user's agent
does, on a clean Linux machine. It starts the daemon through the MCP program,
restarts it, runs real Claude Code, Codex and OpenCode sessions against a
scripted model, and opens a store that an older release wrote. Each check
prints one `PASS`, `FAIL` or `SKIP` line.

The Rust tests cover the daemon's functions in-process, and the plugin tests
cover the plugin code against stand-in hosts. Neither runs the built program
with a real agent, so neither sees what the model is actually sent. This script
checks only that part.

## What it checks

| Check                      | What has to happen                                                                                                                                                                                                                                                                                                                                       |
| -------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `start`                    | The first MCP program finds no daemon, starts one, and answers a tool call, without saying the daemon is not running.                                                                                                                                                                                                                                    |
| `<agent> rules`            | A pinned rule is in the session's first request that offers the model tools.                                                                                                                                                                                                                                                                             |
| `<agent> file-memory`      | A fact tied to a file reaches the model when the agent touches that file, and only once.                                                                                                                                                                                                                                                                 |
| `<agent> claim`            | A task claimed through the agent is held by the agent's real session, and another session cannot take it.                                                                                                                                                                                                                                                |
| `<agent> compact`          | Compacting the running session writes a new handoff note on the task (one that was not there just before), with the right reason, and the claim stays live.                                                                                                                                                                                              |
| `<agent> after-compact`    | The first request after the compaction that offers tools carries the whole handoff note back to the agent.                                                                                                                                                                                                                                               |
| `<agent> end`              | Ending the session writes a new latest note, after or in place of the compaction note, and ends the claim.                                                                                                                                                                                                                                               |
| `<agent> session`          | The agent program ran its whole first session and ended without an error.                                                                                                                                                                                                                                                                                |
| `restart`                  | `neurostrata-mcp shutdown` stops the daemon, and the next MCP program starts a new one.                                                                                                                                                                                                                                                                  |
| `kept`                     | The rule, fact and task rows read back the same after the restart: every stored value, at any depth, unchanged. A field the program adds may appear. The rule and fact must still come up, by id, in NeuroStrata's own search, which leaves out retired and archived rows. The task must still be listed by `neurostrata_task_list` and not be archived. |
| `<agent> next`             | The agent's next session in the same folder gets the last handoff note, whole, in its first request that offers tools, and the task has one end note.                                                                                                                                                                                                    |
| `<agent> corrected-rule`   | After a pinned rule is corrected, the next session's first request that offers tools has the new text, and no request has the old one.                                                                                                                                                                                                                   |
| `<agent> next-session`     | The agent program ran its next session and ended without an error.                                                                                                                                                                                                                                                                                       |
| `<agent> cold-start`       | With the daemon stopped, the agent's own session starts it: its first NeuroStrata call is answered, and exactly one daemon runs.                                                                                                                                                                                                                         |
| `<agent> mid-rule`         | When the pinned rule is corrected during a running session, a later request in that session has the new text.                                                                                                                                                                                                                                            |
| `<agent> across-restart`   | When the daemon is restarted cleanly during a running session (stopped, then a new one started), the agent's next NeuroStrata call reaches the new daemon.                                                                                                                                                                                               |
| `<agent> live-session`     | The agent program ran this third session and ended without an error.                                                                                                                                                                                                                                                                                     |
| `claude clear`             | After `/clear`, the new session holds the task the old one claimed.                                                                                                                                                                                                                                                                                      |
| `claude after-clear`       | The first request after `/clear` carries the task's latest handoff note, whole.                                                                                                                                                                                                                                                                          |
| `claude clear-session`     | Claude Code ran the `/clear` session and ended without an error.                                                                                                                                                                                                                                                                                         |
| `opencode beside`          | A second session on the same OpenCode server neither takes nor is shown the task the first session holds.                                                                                                                                                                                                                                                |
| `opencode resume`          | The first session goes on after the second one and still holds its claim.                                                                                                                                                                                                                                                                                |
| `opencode two-sessions`    | OpenCode ran both sessions and ended without an error.                                                                                                                                                                                                                                                                                                   |
| `opencode auto-compact`    | With a small context window, OpenCode compacts by itself, and that writes a new handoff note.                                                                                                                                                                                                                                                            |
| `opencode auto-session`    | OpenCode ran that session and ended without an error.                                                                                                                                                                                                                                                                                                    |
| `<agent> edit-refused`     | Codex and OpenCode, in a new project with no task in progress: an edit before any claim leaves the file byte for byte unchanged, and the same edit works once the task is claimed.                                                                                                                                                                       |
| `<agent> edit-allowed`     | The same edit after the claim changes the file.                                                                                                                                                                                                                                                                                                          |
| `<agent> gate-session`     | The agent program ran that session and ended without an error.                                                                                                                                                                                                                                                                                           |
| `<agent> subagent`         | A subagent the agent starts is told its parent's task in its first request, and no other task.                                                                                                                                                                                                                                                           |
| `<agent> parent-claim`     | The parent still holds its claim after the subagent ends, read again over 10 seconds.                                                                                                                                                                                                                                                                    |
| `<agent> subagent-session` | The agent program ran that session and ended without an error.                                                                                                                                                                                                                                                                                           |
| `<agent> worktree-compact` | Claude Code and OpenCode: a session in a second git worktree that claimed the task for the first one writes a handoff note when it compacts, and the claim stays live.                                                                                                                                                                                   |
| `<agent> worktree-end`     | Ending that session ends the claim and writes a new note.                                                                                                                                                                                                                                                                                                |
| `<agent> worktree-session` | The agent program ran that session and ended without an error.                                                                                                                                                                                                                                                                                           |
| `upgrade`                  | The program reads back the rule, fact and task that the older release wrote, by the same rule as `kept`.                                                                                                                                                                                                                                                 |
| `upgrade-hooks`            | In a project whose Claude Code hooks the older release installed, the new program's first call leaves the same hook and plugin files it installs in a new project.                                                                                                                                                                                       |
| `claude upgraded-session`  | A Claude Code session in that project claims the task under its own session id, which only working hooks can tell NeuroStrata.                                                                                                                                                                                                                           |
| `stop`                     | Every `neurostrata-mcp shutdown` in the run worked, and at least one ran.                                                                                                                                                                                                                                                                                |

`<agent>` is `claude`, `codex`, `opencode` or `opencode-code`. `opencode-code` is OpenCode in Code Mode, its default, where the model calls NeuroStrata through one `execute` tool; `opencode` runs the tools directly. Every check looks for random
words the script made up, or for the whole text of a note the script read
from the store, never for NeuroStrata's wording. Three exceptions: `start`
fails on a message saying the daemon is not running, `claim` reads the
refusal's error flag or leading `ERROR`, and its code, or its wording in
programs older than the codes; and
`compact`, `after-compact`, `end` and `next` find handoff notes in the store by
their `handoff (<reason>, <time>): ` header, the same way NeuroStrata reads
them back. A check that needs
another one which failed prints `FAIL ... not run`, so it never counts as
passed.

## Run it

It refuses to run anywhere but Linux in a container or on a GitHub-hosted
runner, and it refuses when port 34343 is in use. It uses its own home folder,
so it never touches your store. Give the container its own network, as
`podman run` does by default: with `--network host`, a daemon the test starts
on port 34343 is the one your own agents would reach while it runs.

The v1.19.1 `linux-amd64` binary needs glibc 2.43, so this upgrade-smoke
harness uses Ubuntu
26.04. Published builds after #1143 target the Ubuntu 24.04 floor (glibc 2.39;
Ubuntu 24.04, Debian 13, Rocky Linux 10); keep 26.04 here until a post-fix
release becomes the old-binary baseline above. Build a
small image once. The build needs no files from the checkout, so it reads
the Containerfile from standard input with no build folder:

```sh
podman build -t neurostrata-smoke - <<'EOF'
FROM docker.io/library/ubuntu:26.04
COPY --from=docker.io/library/node:22 /usr/local /usr/local
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends \
      git ca-certificates && rm -rf /var/lib/apt/lists/*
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
`--init` makes sure the daemons the test stops are reaped.

```sh
mkdir -p smoke/logs
podman run --rm --init --memory 2g --cpus 2 \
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

| Flag                 | Meaning                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| -------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--binary PATH`      | The program to test. Required.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `--old-binary PATH`  | An older release, which writes the store for `upgrade`. Required, and must not be the same file. Unless `upgrade` is skipped, when both programs answer `--version`, both versions must read as x.y.z and the older one must be no higher than `--binary`'s. A `--version` that fails is not refused: it fails `start` or `upgrade`.                                                                                                                                                                                                                       |
| `--model-cache DIR`  | A folder only this test uses, for the search model. Without it, the model is downloaded each run.                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `--skip NAME[,NAME]` | Leaves out `claude`, `codex`, `opencode`, `handoff` (claims, compaction, notes, `next`, and Codex's file memory, which needs a claim; the first session then only reads, plus touches the file in Claude Code and OpenCode, and the next session still runs for `corrected-rule`; also every case that claims, compacts or reads notes, such as `clear`, `worktree-compact`, `subagent`, `beside`, `auto-compact` and `edit-allowed`, with the sessions behind them and `edit-refused`) or `upgrade` (with `upgrade-hooks` and `claude upgraded-session`). |
| `--keep`             | Keeps the whole temporary folder, after a pass too.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `--logs DIR`         | After a failure, an interruption or with `--keep`, copies the logs to a new folder in `DIR`; without `--keep` the rest of the temporary folder is removed. Without it, the whole temporary folder is kept after a failure.                                                                                                                                                                                                                                                                                                                                 |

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

- `run.json`: the versions, each harness's package and mode, the planned
  sessions and whether each ran, the markers the run used, and whether the
  run ended or was interrupted, plus hashes and lengths of the machine's
  user and folder names for the pages' privacy check, and the names of the
  checks that failed.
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
(`claude-code.md`, `codex.md`, `opencode.md`, `opencode-code.md`). Each page
says, per session, what reached the model: where the harness puts its own
instructions, the tools it offers, each piece of NeuroStrata text with where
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
that was interrupted, used `--skip`, had a session fail to run, or lost
capture lines, or had requests refused at the capture limit; `--partial`
makes pages anyway, marked "Partial run". Each page names the checks that
failed for its harness in that run, so two runs give the same pages only
when the same checks fail for each harness; a check that belongs to no
harness, such as `stop`, shows on no page. It writes all pages in one step
and refuses any page holding a path of two or more parts (after a public
URL host, only one under `/Users`, `/home` or `/root`; after `file://`,
`localhost`, `127.x` or `[::1]`, any), a common key shape (`sk-`,
GitHub's `ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_` and `github_pat_`, `AKIA`,
long hex or base64) or a user or folder name from the machine the run used.

## What a run costs

With the model already in the volume, a full run took about six minutes on a
two-core container. The first run with a new volume adds about a minute for
the model download. The daemon peaked at about 1.1 GB. Every run so far finished without running out
of memory in a container limited to 2 GB, which it reaches only with the system's file cache included.
The three agent programs are installed from npm on each run.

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
- Linux only. Windows, macOS, Copilot CLI, Hermes and OpenClaw are not covered.
- `/clear` is tested in Claude Code only. Codex can clear only in an
  interactive terminal session, which needs a pseudo-terminal; `codex exec`,
  which the test drives, has no `/clear`.
- `across-restart` stops the daemon cleanly. A crash is not tested here:
  whether written memories survive a killed daemon is a test of the store's
  write-ahead log, not of an agent session.

## Raising the agent versions

Each agent program is pinned in the script (`pkg` in the `claude`, `codex` and
`opencode` objects). Raise one, run the script, and check its lines before
committing the change.
