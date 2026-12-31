// The coding agents: how each is installed, started and scripted.
import { spawn } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import { createInterface } from 'node:readline'
import { scenarioKey } from '../smoke-manifest.mjs'
import { Model } from '../smoke-model.mjs'
import {
  MINUTE,
  NEW,
  capture,
  child,
  dir,
  killGroup,
  lastLines,
  logs,
  manifest,
  need,
  options,
  person,
  poll,
  root,
  run,
  state,
  stopAll,
  within
} from './context.mjs'
import { readTask } from './daemon.mjs'

// ------------------------------------------------------------ agent programs
//
// `setup` writes only what a user adds by hand: the model's address, the MCP
// server, trust and permissions, in the user-level config files, which
// NeuroStrata's installer does not write (it writes the project's own). Hooks and plugins come from NeuroStrata's own
// installer, so a broken installer fails the checks. `drive` runs one session;
// with `whole` it is compacted halfway, inside the running program.

/** The program the agents' MCP server entry names. */
state.agentBin = NEW

const bins = (name) => path.join(root, 'agents', name, 'node_modules/.bin')

export const claude = {
  name: 'claude',
  title: 'Claude Code',
  pkg: '@anthropic-ai/claude-code@2.1.353',
  compactReason: 'manual',
  endReason: 'other',
  look: (p, file) => ({
    tool: 'Read',
    args: { file_path: path.join(p.dir, file) }
  }),
  touch(p) {
    return this.look(p, p.linked)
  },
  memory: (tool, args) => ({
    tool: `mcp__neurostrata__neurostrata_${tool}`,
    args
  }),
  spawn: (p) => ({
    spawns: true,
    tool: 'Agent',
    args: {
      description: 'Look',
      prompt: `Please look at ${p.plain}.`,
      subagent_type: 'general-purpose'
    }
  }),
  // Claude Code may run the subagent in the background; the parent then
  // ends its turn and gets a new one when the subagent's notice arrives.
  waitChild: { say: 'Waiting for the subagent.' },
  setup(p) {
    const server = { type: 'stdio', command: state.agentBin, args: [] }
    fs.writeFileSync(
      path.join(state.HOME, '.claude.json'),
      JSON.stringify({
        hasCompletedOnboarding: true,
        // A git worktree's settings are kept under its main checkout's
        // folder, so both get the server.
        projects: Object.fromEntries(
          [p.dir, p.mainDir].filter(Boolean).map((d) => [
            d,
            {
              hasTrustDialogAccepted: true,
              mcpServers: { neurostrata: server }
            }
          ])
        )
      })
    )
  },
  async drive(p, model, session, whole) {
    const c = child(
      path.join(bins('claude'), 'claude'),
      [
        '-p',
        ...['--input-format', 'stream-json', '--output-format', 'stream-json'],
        ...['--verbose', '--model', 'claude-sonnet-4-5'],
        ...['--allowedTools', 'Read,Agent,mcp__neurostrata'],
        ...(session.resume ? ['--resume', session.resume.id] : [])
      ],
      {
        home: state.HOME,
        cwd: p.dir,
        log: 'claude.log',
        env: {
          ANTHROPIC_BASE_URL: model.url,
          ANTHROPIC_API_KEY: 'smoke',
          CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1'
        }
      }
    )
    session.process = c
    let answered = 0
    createInterface({ input: c.stdout }).on('line', (line) => {
      try {
        const e = JSON.parse(line)
        if (e.type === 'system' && e.subtype === 'init') {
          session.id ??= e.session_id
          // A /clear starts a new session in the same program.
          if (session.ids.at(-1) !== e.session_id)
            session.ids.push(e.session_id)
        }
        if (e.type === 'result') {
          answered++
          if (e.is_error)
            session.errorResult ??= e.result || e.subtype || 'no text'
        }
      } catch {
        // Not an event.
      }
    })
    let ended = false
    c.done.then(() => (ended = true))
    const say = async (content) => {
      const before = answered
      const message = { role: 'user', content }
      model.note(content === '/compact' ? 'compaction' : 'prompt', 'requested')
      c.stdin.write(JSON.stringify({ type: 'user', message }) + '\n')
      const ok = await poll(() => answered > before || ended, MINUTE)
      need(ok && !ended, `no answer to "${content}": ${lastLines(c.tail, 1)}`)
    }
    if ((session.then ?? []).includes('/clear')) model.session = 'before-clear'
    await say('Please start.')
    for (const said of session.then ?? []) {
      if (said === '/clear') {
        // A /clear asks the model nothing, and its answer is no result.
        const message = { role: 'user', content: said }
        model.note('/clear', 'requested')
        c.stdin.write(JSON.stringify({ type: 'user', message }) + '\n')
        const ids = session.ids.length
        need(
          await poll(() => session.ids.length > ids || ended, MINUTE),
          `no new session after /clear: ${lastLines(c.tail, 1)}`
        )
        model.session = 'after-clear'
      } else await say(said)
    }
    if (whole) {
      model.compacting = true
      await say('/compact')
      model.compacting = false
      await say('Please go on.')
    }
    c.stdin.end()
    const code = await within(
      c.done,
      30_000,
      'it did not end after its input closed'
    )
    need(
      !session.errorResult,
      `it answered with an error: ${session.errorResult}`
    )
    need(code === 0, `it exited ${code}: ${lastLines(c.tail)}`)
  }
}

export const codex = {
  name: 'codex',
  // Its PostToolUse hook runs after every tool, neurostrata_task_list too.
  hookOnList: true,
  title: 'Codex',
  pkg: '@openai/codex@0.179.0',
  compactReason: 'auto',
  endReason: 'other',
  // Codex reads files through its shell, which brings no memory for a file;
  // an edit does. An edit needs a claimed task, and the claim's reply would
  // already carry the fact, so the fact is saved after the claim.
  edits: true,
  look: (p, file) => ({ tool: 'exec_command', args: { cmd: `cat ${file}` } }),
  touch(p, nth) {
    const before = nth === 1 ? 'fn linked() {}' : 'fn linked() { /* 1 */ }'
    return {
      tool: 'apply_patch',
      patch: `*** Begin Patch\n*** Update File: ${p.linked}\n@@\n-${before}\n+fn linked() { /* ${nth} */ }\n*** End Patch`
    }
  },
  memory: (tool, args) => ({
    tool: `neurostrata_${tool}`,
    server: 'mcp__neurostrata',
    args
  }),
  // spawn_agent is one of the tools Codex defers behind tool_search; a call
  // by name reaches it, as the NeuroStrata calls do.
  // multi_agent_v2 offers spawn_agent in the collaboration namespace. The
  // subagent runs beside its parent, which `codex exec` refuses to wait for
  // with wait_agent, so the parent sleeps meanwhile.
  spawn: (p) => ({
    spawns: true,
    tool: 'spawn_agent',
    server: 'collaboration',
    args: {
      task_name: 'look',
      message: `Please look at ${p.plain}.`,
      fork_turns: 'none'
    }
  }),
  waitChild: {
    tool: 'exec_command',
    args: { cmd: 'sleep 15' },
    driverWait: true
  },
  encryptsTasks: true,
  edit: (p, file, from, to) => ({
    tool: 'apply_patch',
    patch: `*** Begin Patch\n*** Update File: ${file}\n@@\n-${from}\n+${to}\n*** End Patch`
  }),
  setup(p, url) {
    const s = JSON.stringify // A JSON string is a valid TOML string here.
    fs.mkdirSync(path.join(state.HOME, '.codex'), { recursive: true })
    const file = path.join(state.HOME, '.codex/config.toml')
    // Codex keeps what a person trusted here, as [hooks.state...] tables.
    const trusted = fs.existsSync(file)
      ? (fs
          .readFileSync(file, 'utf8')
          .match(/^\[hooks\.state[^]*?(?=^\[(?!hooks\.state)|$(?![^]))/gm) ??
        [])
      : []
    // gpt-5.5: this Codex knows it, and it still gets tools one by one
    // instead of through code mode.
    fs.writeFileSync(
      file,
      `model = "gpt-5.5"
model_provider = "smoke"
model_auto_compact_token_limit = 50000
approval_policy = "never"
sandbox_mode = "danger-full-access"
[model_providers.smoke]
name = "smoke"
base_url = ${s(`${url}/v1`)}
wire_api = "responses"
env_key = "SMOKE_KEY"
[features]
multi_agent_v2 = true
[mcp_servers.neurostrata]
command = ${s(state.agentBin)}
[projects.${s(p.dir)}]
trust_level = "trusted"
${trusted.join('\n')}`
    )
  },
  asked: new Set(),
  /** Opens Codex on this terminal once per project, so that a person reviews
   *  and trusts NeuroStrata's hooks in Codex's own prompt. */
  async askTrust(p) {
    if (!options.askTrust || this.asked.has(p.dir)) return false
    this.asked.add(p.dir)
    console.log(
      `\nCodex opens now in ${p.dir}.\nTrust its hooks, keep the existing model if it asks, then type /quit.`
    )
    const c = spawn(path.join(bins('codex'), 'codex'), [], {
      cwd: p.dir,
      env: {
        PATH: process.env.PATH,
        HOME: state.HOME,
        LANG: 'C.UTF-8',
        TERM: process.env.TERM ?? 'xterm-256color',
        SMOKE_KEY: 'smoke'
      },
      stdio: 'inherit'
    })
    person.since = Date.now()
    try {
      await new Promise((ok, bad) => c.once('close', ok).once('error', bad))
    } finally {
      person.spent = person.time()
      person.since = undefined
    }
    return true
  },
  async drive(p, model, session) {
    model.note('prompt', 'requested')
    const c = child(
      path.join(bins('codex'), 'codex'),
      [
        ...['exec', ...(session.resume ? ['resume'] : []), '--json'],
        ...options.codexTrustArgs,
        ...(session.resume ? [session.resume.id] : []),
        'Please start.'
      ],
      {
        home: state.HOME,
        cwd: p.dir,
        log: 'codex.log',
        env: { SMOKE_KEY: 'smoke' }
      }
    )
    session.process = c
    c.stdin.end()
    createInterface({ input: c.stdout }).on('line', (line) => {
      try {
        session.id ??= JSON.parse(line).thread_id
      } catch {
        // Not an event.
      }
    })
    const code = await within(c.done, 2 * MINUTE, 'it did not finish its turn')
    need(code === 0, `it exited ${code}: ${lastLines(c.tail)}`)
  }
}

export const opencode = {
  name: 'opencode',
  title: 'OpenCode',
  pkg: '@opencode/cli@2.6.6',
  // It rebuilds its prompt for every model call, so each request holds the
  // current rules once and never an older text.
  wholeList: true,
  compactReason: 'manual',
  endReason: 'deleted',
  look: (p, file) => ({ tool: 'read', args: { path: path.join(p.dir, file) } }),
  touch(p) {
    return this.look(p, p.linked)
  },
  memory: (tool, args) => ({ tool: `neurostrata_neurostrata_${tool}`, args }),
  spawn: (p) => ({
    spawns: true,
    tool: 'subagent',
    args: {
      agent: 'general',
      description: 'Look',
      prompt: `Please look at ${p.plain}.`
    }
  }),
  edit: (p, file, from, to) => ({
    tool: 'edit',
    args: { path: path.join(p.dir, file), oldString: from, newString: to }
  }),
  setup(p, url) {
    const folder = path.join(state.HOME, '.config/opencode')
    fs.mkdirSync(folder, { recursive: true })
    fs.writeFileSync(
      path.join(folder, 'opencode.json'),
      JSON.stringify({
        model: 'smoke/smoke-model',
        providers: {
          smoke: {
            name: 'Smoke',
            package: '@opencode/ai/providers/openai-compatible',
            settings: { baseURL: `${url}/v1`, apiKey: 'smoke' },
            models: {
              'smoke-model': {
                name: 'Smoke',
                ...(this.autoCompact && {
                  limit: { context: 32_000, output: 4_000 }
                })
              }
            }
          }
        },
        mcp: {
          servers: {
            neurostrata: {
              type: 'local',
              command: [state.agentBin],
              codemode: this.codemode ?? false
            }
          }
        },
        // A small window, so a turn that reports a full context makes
        // OpenCode compact on its own.
        ...(this.autoCompact && {
          compaction: { auto: true, background: false }
        }),
        permissions: [{ action: '*', resource: '*', effect: 'allow' }]
      })
    )
  },
  async drive(p, model, session, whole) {
    const c = child(
      path.join(bins('opencode'), 'opencode'),
      ['serve', '--port', '0'],
      {
        home: state.HOME,
        cwd: p.dir,
        log: 'opencode.log'
      }
    )
    let exited = false
    c.once('exit', () => (exited = true))
    let stopped
    try {
      const found = await poll(() => {
        const url = /listening on (http:\/\/\S+)/.exec(c.tail)?.[1]
        const password = /password (\S+)/.exec(c.tail)?.[1]
        return url && password && { url, password }
      }, MINUTE)
      need(found, `its server did not start: ${lastLines(c.tail)}`)
      const auth = Buffer.from(`opencode:${found.password}`).toString('base64')
      const api = async (method, route, body) => {
        const r = await fetch(`${found.url}/api${route}`, {
          method,
          headers: {
            authorization: `Basic ${auth}`,
            'content-type': 'application/json'
          },
          body: body && JSON.stringify(body),
          signal: AbortSignal.timeout(MINUTE)
        })
        const text = await r.text()
        need(r.ok, `${method} ${route} gave ${r.status}: ${text.slice(0, 200)}`)
        return text ? JSON.parse(text) : null
      }
      const newSession = async () => {
        const made = await api('POST', '/session', {
          location: { directory: p.dir }
        })
        const id = made.id ?? made.data?.id
        need(id, 'it gave no session id')
        session.ids.push(id)
        return id
      }
      const prompt = async (id, text) => {
        model.note('prompt', 'requested')
        await api('POST', `/session/${id}/prompt`, { text })
        await api('POST', `/experimental/session/${id}/wait`)
      }
      if (session.plan) await session.plan({ api, newSession, prompt })
      else session.id = await newSession()
      const at = `/session/${session.id}`
      const wait = () => api('POST', `/experimental${at}/wait`)
      if (!session.plan) await prompt(session.id, 'Please start.')
      if (whole && !session.plan) {
        model.compacting = true
        model.note('compaction', 'requested')
        await api('POST', `${at}/compact`, {})
        await wait()
        model.compacting = false
        model.note('prompt', 'requested')
        await api('POST', `${at}/prompt`, { text: 'Please go on.' })
        await wait()
        // A plain exit reports no end; deleting the session does.
        await api('DELETE', at)
        session.endedHere = true
        await poll(session.sawEnd, 30_000)
      } else if (!session.plan)
        // Ended too, so a claim it made does not outlive it.
        await api('DELETE', at)
      need(!exited, `its server exited on its own: ${lastLines(c.tail)}`)
    } finally {
      killGroup(c, 'SIGTERM')
      stopped = await within(c.done, 10_000, '').catch(() => {
        killGroup(c, 'SIGKILL')
        return 'SIGKILL'
      })
    }
    need(
      [0, 143, 'SIGTERM'].includes(stopped),
      `its server stopped with ${stopped} instead of ending on SIGTERM`
    )
  }
}

/** OpenCode as users run it: Code Mode, its default, offers the model one
 *  `execute` tool that runs a script calling the server's tools. Built-in
 *  tools such as `read` stay direct. Same program as `opencode`. */
export const opencodeCode = {
  ...opencode,
  name: 'opencode-code',
  title: 'OpenCode in Code Mode',
  codemode: true,
  sameInstallAs: opencode,
  memory: (tool, args) => ({
    tool: 'execute',
    // Its answer is NeuroStrata's reply, not something a plugin added.
    memoryCall: true,
    args: {
      code: `return await tools["neurostrata"].neurostrata_${tool}(${JSON.stringify(args)})`
    }
  })
}

export const copilot = {
  name: 'copilot',
  title: 'Copilot CLI',
  pkg: '@github/copilot@1.0.129',
  harness: 'github-cli',
  // Its postToolUse hook runs after every tool, neurostrata_task_list too.
  hookOnList: true,
  // NeuroStrata has no hook that tells it Copilot's own session, so the
  // checks on claims and handoff notes do not apply.
  noHandoff: true,
  // At a resume it writes the text of its start hook anew.
  startRenewed: true,
  look: (p, file) => ({
    tool: 'view',
    args: { path: path.join(p.dir, file) }
  }),
  touch(p) {
    return this.look(p, p.linked)
  },
  memory: (tool, args) => ({ tool: `neurostrata-neurostrata_${tool}`, args }),
  spawn: (p) => ({
    spawns: true,
    tool: 'task',
    args: {
      agent_type: 'explore',
      name: 'look',
      description: 'Look',
      prompt: `Please look at ${p.plain}.`,
      mode: 'sync'
    }
  }),
  setup() {
    const folder = path.join(state.HOME, '.copilot')
    fs.mkdirSync(folder, { recursive: true })
    fs.writeFileSync(
      path.join(folder, 'mcp-config.json'),
      JSON.stringify({
        mcpServers: {
          neurostrata: {
            type: 'local',
            command: state.agentBin,
            args: [],
            tools: ['*']
          }
        }
      })
    )
  },
  async drive(p, model, session) {
    // Without --trust-folder it runs no hook of the project. The user's own
    // hooks folder needs no trust, so NeuroStrata's hooks stand there for a
    // resume.
    const own = path.join(state.HOME, '.copilot/hooks')
    fs.rmSync(own, { recursive: true, force: true })
    if (session.resume) {
      fs.cpSync(path.join(p.dir, '.github/hooks'), own, { recursive: true })
      const beside = path.join(p.dir, '.claude/settings.local.json')
      if (fs.existsSync(beside)) {
        const { hooks } = JSON.parse(fs.readFileSync(beside, 'utf8'))
        const file = path.join(own, 'claude.json')
        fs.writeFileSync(file, JSON.stringify({ version: 1, hooks }))
      }
    }
    model.note('prompt', 'requested')
    const c = child(
      path.join(bins('copilot'), 'copilot'),
      [
        ...['-p', 'Please start.'],
        // Its own option for a run without a person: this folder is ours. It
        // cannot go with --continue, the newest session of this folder.
        session.resume ? '--continue' : '--trust-folder',
        ...['--allow-all-tools', '--no-auto-update', '--log-level', 'info'],
        ...['--log-dir', path.join(logs, 'copilot-logs')]
      ],
      {
        home: state.HOME,
        cwd: p.dir,
        log: 'copilot.log',
        // Offline: no sign-in and no GitHub service, only this model.
        env: {
          COPILOT_OFFLINE: 'true',
          COPILOT_PROVIDER_BASE_URL: `${model.url}/v1`,
          COPILOT_MODEL: 'smoke-model',
          ...session.env
        }
      }
    )
    session.process = c
    c.stdin.end()
    const code = await within(c.done, 2 * MINUTE, 'it did not finish its turn')
    need(code === 0, `it exited ${code}: ${lastLines(c.tail)}`)
  }
}

/** Puts the version that an unpinned installer brought in the run's record.
 *  Returns what went wrong, or null. */
function recordVersion(a) {
  if (!a.readVersion) return null
  try {
    a.version = a.readVersion()
  } catch (e) {
    return `its installer left no version: ${e.message}`
  }
  manifest.installed(a.name, a.version)
  console.log(`installed ${a.name} ${a.version}`)
  return null
}

/** Installs the programs one after another, to keep memory use low. */
export async function install(agents) {
  for (const a of agents) {
    if (a.sameInstallAs) continue
    const prefix = dir('agents', a.name)
    const at = { home: dir('npm-home'), cwd: prefix, log: `npm-${a.name}.log` }
    const args = [
      'install',
      '--no-audit',
      '--no-fund',
      '--prefix',
      prefix,
      a.pkg
    ]
    // Some agents come only with an installer of their own, which puts the
    // program under HOME.
    // With pipefail a download that failed is a failed install.
    const installs = a.installer
      ? [
          'bash',
          ['-o', 'pipefail', '-c', a.installer],
          { ...at, home: prefix },
          13 * MINUTE
        ]
      : ['npm', args, at, 5 * MINUTE]
    // The log tells what was run, even when the installer says nothing.
    fs.writeFileSync(
      path.join(logs, at.log),
      `$ ${installs[0]} ${installs[1].join(' ')}\n`
    )
    const trouble = await run(...installs).then(
      ({ code, tail }) =>
        code === 0 ? null : `${installs[0]}: ${lastLines(tail, 6)}`,
      (e) => `its installer failed, see ${at.log}: ${e.message}`
    )
    a.installed.resolve(trouble ?? recordVersion(a))
  }
}

// ------------------------------------------------------------ agent sessions

/** Runs a session and always returns its record: what went wrong in it is
 *  kept, so each check can still judge the part that it needs. */
export async function runSession(
  a,
  p,
  turns,
  whole,
  label = whole ? '' : '-next',
  more = {}
) {
  // `late`: a session of the checks after `upgrade`, which run on purpose.
  need(!state.movedOn || more.late, 'the run moved on')
  const key = scenarioKey((a.sameInstallAs ?? a).name, !!a.sameInstallAs, label)
  const model = await Model.start(`${a.name}${label}`, turns, {
    logDir: logs,
    capture,
    port: a.modelPort
  })
  // Some agents keep the model's address with a session they resume.
  if (a.keepsModelAddress) a.modelPort = Number(new URL(model.url).port)
  model.scenario = key
  model.workPerPrompt = a.workPerPrompt
  model.helperWords = a.helperWords
  model.summaryWords = a.summaryWords
  // OpenCode compacts inside one session: a shorter history shows it.
  // Not in a subagent session: a child's shorter history is no compaction.
  model.infersCompaction =
    (a.sameInstallAs ?? a).name === 'opencode' && label !== '-child'
  more.onModel?.(model)
  const session = { model, at: {}, id: undefined, ids: [], trouble: null }
  Object.assign(session, more)
  let endSeen = false
  session.sawEnd = async () => {
    const ended = (await readTask(state.client, state.HOME, p)).ended
    if (ended && !endSeen) {
      endSeen = true
      model.note('end', 'observed')
    }
    return ended
  }
  let ranOk = true
  try {
    a.setup(p, model.url)
    // Codex may also have offered a newer model and saved it: written again.
    if (await a.askTrust?.(p)) a.setup(p, model.url)
    await within(a.drive(p, model, session, whole), 5 * MINUTE, 'it hung')
  } catch (e) {
    session.trouble = `${a.title}: ${e.message}`
    ranOk = false
  }
  // A session that reached the model ran, whatever its checks find later.
  // A session whose driver threw after reaching the model ran only in part.
  manifest.ran(
    key,
    // No request reached the model: the session did not run, however its
    // driver ended.
    model.requests.length === 0
      ? 'failed to run'
      : ranOk
        ? 'ran'
        : 'ran with trouble'
  )
  if (model.failure)
    session.trouble = `${model.failure.message}${session.trouble ? ` (${session.trouble})` : ''}`
  // A program that hung past its limit is still running: stop its whole
  // process group, which also holds node-based programs and the MCP program
  // it started, so nothing of it can restart a daemon later.
  if (session.process) {
    killGroup(session.process, 'SIGTERM')
    await within(session.process.done, 5000, '').catch(() =>
      killGroup(session.process, 'SIGKILL')
    )
  }
  await stopAll(path.join(root, 'agents', (a.sameInstallAs ?? a).name))
  model.stop()
  return session
}

/** Fails with the session's own trouble when it explains the failure. */
export function judge(session, ok, why) {
  need(!session.model.overLimit, 'capture limit reached')
  need(ok, session.trouble ? `${why}; ${session.trouble}` : why)
}
