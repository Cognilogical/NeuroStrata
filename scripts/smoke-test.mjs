#!/usr/bin/env node
// Smoke test of a built neurostrata-mcp: starts it the way an agent does and
// runs real Claude Code, Codex and OpenCode sessions against a scripted model.
// Runs only in a throwaway container or on a GitHub-hosted runner.
// How to run it and what it checks: docs/features-api/ops/smoke-test.md
import { spawn } from 'node:child_process'
import { createHash, randomBytes } from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { createInterface } from 'node:readline'
import { parseArgs, isDeepStrictEqual } from 'node:util'

const USAGE = `usage: node scripts/smoke-test.mjs --binary PATH --old-binary PATH
           [--model-cache DIR] [--skip NAME[,NAME]] [--keep] [--logs DIR]
  --skip takes claude, codex, opencode, handoff, upgrade`
const DAEMON_PORT = 34343 // fixed in src/daemon.rs
const LOCK_PORT = 34344
const SKIPS = ['claude', 'codex', 'opencode', 'handoff', 'upgrade']
// Checks that claim a task, compact or read handoff notes.
const HANDOFF_CHECKS = [
  'claim',
  'compact',
  'after-compact',
  'end',
  'next',
  'clear',
  'after-clear',
  'worktree-compact',
  'worktree-end',
  'subagent',
  'parent-claim',
  'beside',
  'resume',
  'auto-compact',
  'edit-allowed',
  'upgraded-session',
  // The sessions behind those checks claim too, so they are left out whole.
  'clear-session',
  'worktree-session',
  'subagent-session',
  'two-sessions',
  'auto-session',
  'edit-refused',
  'gate-session'
]
const MINUTE = 60_000
const MAX_LOG = 20 * 1024 * 1024
const MAX_REQUESTS = 200
const MAX_REQUEST_BYTES = 4 * 1024 * 1024
const MAX_CAPTURE_BYTES = 200 * 1024 * 1024

const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const marker = (prefix) => prefix + randomBytes(6).toString('hex')
const need = (ok, why) => {
  if (!ok) throw new Error(why)
}

function refuse(why) {
  console.error(`smoke-test: ${why}`)
  process.exit(2)
}

/** Rejects when `promise` takes longer than `ms`. */
function within(promise, ms, why) {
  let timer
  const late = new Promise((_, bad) => {
    timer = setTimeout(() => bad(new Error(why)), ms)
  })
  return Promise.race([promise, late]).finally(() => clearTimeout(timer))
}

/** Calls `probe` until it returns something truthy, or gives up with null. */
async function poll(probe, ms, every = 250) {
  const until = Date.now() + ms
  for (;;) {
    // A probe that fails once (a busy store, say) is tried again.
    const value = await Promise.resolve()
      .then(probe)
      .catch(() => null)
    if (value) return value
    if (Date.now() > until) return null
    await sleep(every)
  }
}

function portOpen(port) {
  return new Promise((done) => {
    const s = net.connect(port, '127.0.0.1')
    // A listener that never answers counts as in use: the test must not
    // share the port with anything.
    s.setTimeout(5000, () => (s.destroy(), done(true)))
    s.once('connect', () => (s.destroy(), done(true)))
    // Only a refused connection means free; any other error is not proof.
    s.once('error', (e) => done(e.code !== 'ECONNREFUSED'))
  })
}

// ---------------------------------------------------------------- arguments

function readArguments() {
  let v
  try {
    v = parseArgs({
      options: {
        binary: { type: 'string' },
        'old-binary': { type: 'string' },
        'model-cache': { type: 'string' },
        skip: { type: 'string' },
        keep: { type: 'boolean', default: false },
        logs: { type: 'string' }
      }
    }).values
  } catch (e) {
    refuse(`${e.message}\n${USAGE}`)
  }
  if (!v.binary || !v['old-binary'])
    refuse(`--binary and --old-binary are both required\n${USAGE}`)
  const skip = new Set(
    v.skip === undefined ? [] : v.skip.split(',').map((s) => s.trim())
  )
  for (const name of skip)
    if (!SKIPS.includes(name))
      refuse(`--skip does not know "${name}"\n${USAGE}`)
  if (Number(process.versions.node.split('.')[0]) < 22)
    refuse('needs Node 22 or later')
  const contained =
    fs.existsSync('/run/.containerenv') || fs.existsSync('/.dockerenv')
  if (
    process.platform !== 'linux' ||
    !(contained || process.env.RUNNER_ENVIRONMENT === 'github-hosted')
  )
    refuse(
      'runs only on Linux, in a container or on a GitHub-hosted runner, so it cannot touch a real store'
    )
  const file = (flag) => {
    const p = path.resolve(v[flag])
    if (!fs.statSync(p, { throwIfNoEntry: false })?.isFile())
      refuse(`--${flag}: no such file: ${p}`)
    const digest = createHash('sha256').update(fs.readFileSync(p)).digest('hex')
    return { source: p, digest }
  }
  const binary = file('binary')
  const old = file('old-binary')
  if (binary.digest === old.digest)
    refuse('--binary and --old-binary are the same program')
  const cache = v['model-cache'] && path.resolve(v['model-cache'])
  if (cache && !fs.statSync(cache, { throwIfNoEntry: false })?.isDirectory())
    refuse(`--model-cache: no such folder: ${cache}`)
  const logsTo = v.logs && path.resolve(v.logs)
  if (logsTo && !fs.statSync(logsTo, { throwIfNoEntry: false })?.isDirectory())
    refuse(`--logs: no such folder: ${logsTo}`)
  if (logsTo)
    try {
      fs.accessSync(logsTo, fs.constants.W_OK | fs.constants.X_OK)
    } catch {
      refuse(`--logs: cannot write to ${logsTo}`)
    }
  return { binary, old, cache, skip, keep: v.keep, logsTo }
}

const options = readArguments()
if (await portOpen(DAEMON_PORT))
  refuse(`port ${DAEMON_PORT} is in use: a NeuroStrata daemon is running here`)
await new Promise((ok) => {
  const lock = net.createServer()
  lock.once('error', (e) =>
    refuse(
      e.code === 'EADDRINUSE'
        ? 'another smoke test is running here'
        : `cannot hold port ${LOCK_PORT}: ${e.message}`
    )
  )
  lock.listen(LOCK_PORT, '127.0.0.1', ok)
  lock.unref()
})

// ------------------------------------------------- folders, children, results

const root = fs.realpathSync(
  fs.mkdtempSync(path.join(os.tmpdir(), 'neurostrata-smoke-'))
)
const dir = (...parts) => {
  const p = path.join(root, ...parts)
  fs.mkdirSync(p, { recursive: true })
  return p
}
const logs = dir('logs')
const models = options.cache ?? dir('models')

function program(name, { source }) {
  const bin = path.join(dir('bin', name), 'neurostrata-mcp')
  fs.copyFileSync(source, bin)
  fs.chmodSync(bin, 0o755)
  return bin
}
const NEW = program('new', options.binary)
const OLD = program('old', options.old)

function makeHome(name) {
  const home = dir(name)
  fs.mkdirSync(path.join(home, '.cache/neuro'), { recursive: true })
  fs.symlinkSync(models, path.join(home, '.cache/neuro/models'))
  return home
}

const children = new Set()

/** Starts a program with a clean environment, in its own process group. */
function child(bin, args, { home, cwd, env = {}, log }) {
  const p = spawn(bin, args, {
    cwd,
    detached: true,
    env: {
      PATH: process.env.PATH,
      HOME: home,
      TMPDIR: dir('tmp'),
      LANG: 'C.UTF-8',
      ...env
    }
  })
  children.add(p)
  const file = path.join(logs, log)
  let size = 0
  p.tail = ''
  const keep = (chunk) => {
    p.tail = (p.tail + chunk).slice(-4000)
    if ((size += chunk.length) <= MAX_LOG) fs.appendFileSync(file, chunk)
  }
  p.stdout.on('data', keep)
  p.stderr.on('data', keep)
  p.stdin.on('error', () => {})
  p.done = new Promise((ok) => {
    p.once('error', (e) => ok(e.message))
    // "close" comes after the last output, "exit" may come before it.
    p.once('close', (code, signal) => ok(code ?? signal))
  }).then((code) => {
    children.delete(p)
    return code
  })
  return p
}

const lastLines = (text, n = 3) =>
  text.trim().split('\n').slice(-n).join(' | ').slice(-600)

function killGroup(p, signal) {
  try {
    process.kill(-p.pid, signal)
  } catch {
    // Already gone.
  }
}

/** Runs a program to its end and returns its exit code and output. */
async function run(bin, args, opts, limit = MINUTE) {
  const p = child(bin, args, opts)
  p.stdin.end()
  const what = `${path.basename(bin)} ${args[0]}`
  try {
    return {
      code: await within(p.done, limit, `${what} did not finish in time`),
      tail: p.tail
    }
  } finally {
    killGroup(p, 'SIGKILL')
  }
}

/** Processes whose program file is in this run's folder. */
function ownProcesses(under = root) {
  const found = []
  for (const pid of fs.readdirSync('/proc')) {
    if (!/^\d+$/.test(pid)) continue
    try {
      const exe = fs.readlinkSync(`/proc/${pid}/exe`)
      if (exe === under || exe.startsWith(under + '/')) found.push(Number(pid))
    } catch {
      // Gone, or not ours to read.
    }
  }
  return found
}

async function stopAll(under = root) {
  const signal = (s) => {
    if (under === root) for (const p of children) killGroup(p, s)
    for (const pid of ownProcesses(under))
      try {
        process.kill(pid, s)
      } catch {
        // Already gone.
      }
  }
  signal('SIGTERM')
  if (!(await poll(() => ownProcesses(under).length === 0, 5000)))
    signal('SIGKILL')
  if (under === root) for (const p of children) killGroup(p, 'SIGKILL')
}

const results = new Map()
const began = Date.now()
const mainDeadline = began + 30 * MINUTE

function report(name, result, seconds, why) {
  results.set(name, result)
  const time = seconds === undefined ? '' : ` (${seconds.toFixed(1)}s)`
  console.log(`${result} ${name}${time}${why ? `: ${why}` : ''}`)
}

/** Runs one check and prints its line. `needs` names checks that must have
 *  passed; without them the check counts as failed, never as passed. */
async function check(name, needs, limit, fn, { ownClock = false } = {}) {
  const [agent, part] = name.split(' ')
  if (
    options.skip.has(agent) ||
    // `opencode-code` runs the same program as `opencode`.
    options.skip.has(agent.split('-')[0]) ||
    (options.skip.has('handoff') &&
      (HANDOFF_CHECKS.includes(part) || name === 'codex file-memory')) ||
    // The upgraded session needs the upgrade.
    (options.skip.has('upgrade') && part === 'upgraded-session')
  )
    return report(name, 'SKIP')
  const missing = needs.find((n) => results.get(n) !== 'PASS')
  if (missing)
    return report(name, 'FAIL', undefined, `not run: ${missing} failed`)
  const left = ownClock ? limit : Math.min(limit, mainDeadline - Date.now())
  if (left <= 0)
    return report(
      name,
      'FAIL',
      undefined,
      'not run: the 30 minutes are used up'
    )
  const began = Date.now()
  const seconds = () => (Date.now() - began) / 1000
  try {
    await within(fn(), left, `no result within ${Math.round(left / 1000)}s`)
    await daemon.assertSame()
    report(name, 'PASS', seconds())
  } catch (e) {
    report(name, 'FAIL', seconds(), String(e.message).replace(/\s+/g, ' '))
    await run(
      diagnose.bin,
      ['status'],
      { home: diagnose.home, cwd: WORK, log: 'status.log' },
      20_000
    ).catch(() => {})
  }
}

// --------------------------------------------------------- NeuroStrata access

/** The agents' home; the installed-project checks after `upgrade` swap in
 *  that check's own home. */
let HOME = makeHome('home')
const WORK = dir('work')
/** Where a failed check's `status` is read: `upgrade` has its own home. */
let diagnose = { home: HOME, bin: NEW }
/** Set before `upgrade`: work a timed-out check left behind starts nothing. */
let movedOn = false

/** Fetches a daemon route with the token of `home`. */
async function daemonFetch(home, route, body) {
  const token = fs
    .readFileSync(path.join(home, '.config/neurostrata/daemon.token'), 'utf8')
    .trim()
  const r = await fetch(`http://127.0.0.1:${DAEMON_PORT}${route}`, {
    method: body ? 'POST' : 'GET',
    headers: {
      authorization: `Bearer ${token}`,
      'content-type': 'application/json'
    },
    body: body && JSON.stringify(body),
    signal: AbortSignal.timeout(30_000)
  })
  const text = await r.text()
  need(r.ok, `daemon answered ${r.status} on ${route}: ${text.slice(0, 200)}`)
  return JSON.parse(text)
}

/** The daemon that must be serving, so a crash and silent restart shows. */
const daemon = {
  expected: null,
  async read(home, bin) {
    const { pid, started_at } = await daemonFetch(home, '/info')
    const exe = fs.readlinkSync(`/proc/${pid}/exe`)
    need(exe === bin, `the daemon that answers is ${exe}, not ${bin}`)
    return { pid, started_at }
  },
  async adopt(home, bin) {
    // The stdio proxy answers its MCP handshake locally before the daemon it
    // spawned is listening, so wait for a first /info answer instead of
    // racing startup.
    need(
      await poll(async () => {
        await daemonFetch(home, '/info')
        return true
      }, 60_000),
      'the daemon did not answer /info within 60s'
    )
    this.expected = { home, bin, id: await this.read(home, bin) }
  },
  async assertSame() {
    if (!this.expected) return
    const { home, bin, id } = this.expected
    const now = await this.read(home, bin).catch((e) => {
      throw new Error(`the daemon is gone: ${e.message}`)
    })
    need(
      isDeepStrictEqual(now, id),
      'the daemon was replaced during this check'
    )
  },
  /** Every shutdown's outcome, for the `stop` check: 'pending' until it
   *  settles, then null or the failure. */
  stops: [],
  /** Stops the daemon the way a user does and proves that it stopped. */
  async shutdown() {
    if (!this.expected) return
    const at = this.stops.push('pending') - 1
    try {
      await this.stopOnce()
      this.stops[at] = null
    } catch (e) {
      this.stops[at] = e.message
      throw e
    }
  },
  async stopOnce() {
    const { home, bin, id } = this.expected
    this.expected = null
    const at = { home, cwd: WORK, log: 'shutdown.log' }
    // The CLI itself waits up to 90s, or 240s for a daemon that hangs, after
    // a request of up to 10s.
    const stop = await run(bin, ['shutdown'], at, 280_000)
    need(
      stop.code === 0,
      `shutdown exited ${stop.code}: ${lastLines(stop.tail)}`
    )
    need(
      await poll(() => !alive(id.pid), 10_000),
      'the daemon process is still there after shutdown'
    )
    need(
      !(await portOpen(DAEMON_PORT)),
      'the port is still open after shutdown'
    )
    const status = await run(bin, ['status'], at)
    need(
      status.code === 1,
      `status exited ${status.code} after shutdown, not 1`
    )
  }
}

/** Whether a process runs; a zombie, which nobody reaped, does not. */
function alive(pid) {
  try {
    return !/^\d+ \(.*\) Z/.test(fs.readFileSync(`/proc/${pid}/stat`, 'utf8'))
  } catch {
    return false
  }
}

/** The daemon processes of `bin` that run now. */
function daemonsOf(bin) {
  return ownProcesses(bin).filter((pid) => {
    try {
      const args = fs.readFileSync(`/proc/${pid}/cmdline`, 'utf8').split('\0')
      return args.includes('daemon') && alive(pid)
    } catch {
      return false
    }
  })
}

const daemonRunning = (bin) => daemonsOf(bin).length > 0

/** Rejects when the MCP program starts no daemon, or the daemon it started
 *  exits without ever answering, with the reason. A slow first start, whose
 *  daemon is still running, is left to wait. */
async function daemonDied(home, bin, handshake, client) {
  let settled = false
  handshake.then(
    () => (settled = true),
    () => (settled = true)
  )
  const up = async () => daemonRunning(bin) || (await portOpen(DAEMON_PORT))
  const started = await poll(async () => settled || (await up()), 30_000, 1000)
  if (settled) return
  // Finding the reason stops the MCP program too; its own error must not
  // win over this one.
  if (!started) {
    client.dying = true
    const said = lastLines(client.process.tail)
    throw new Error(`the MCP program started no daemon in 30s: ${said}`)
  }
  await poll(async () => settled || !(await up()), Infinity, 1000)
  if (settled) return
  client.dying = true
  throw new Error(`its daemon exited: ${await whyNoStart(home, bin)}`)
}

/** The script's own MCP client: the same program an agent starts. */
class Mcp {
  static async open(home, bin, limit = 10 * MINUTE) {
    const m = new Mcp()
    m.waiting = new Map()
    m.next = 1
    m.process = child(bin, [], { home, cwd: WORK, log: 'mcp-client.log' })
    createInterface({ input: m.process.stdout }).on('line', (line) => {
      let reply
      try {
        reply = JSON.parse(line)
      } catch {
        return
      }
      // A request from the server is not an answer to one of ours.
      if (reply.method !== undefined) return
      m.waiting.get(reply.id)?.(reply)
      m.waiting.delete(reply.id)
    })
    m.process.done.then((code) => {
      m.gone = `the MCP program ended (${code}): ${lastLines(m.process.tail)}`
      for (const answer of m.waiting.values())
        answer({ error: { message: m.gone } })
      m.waiting.clear()
    })
    const until = Date.now() + limit
    const handshake = m.request(
      'initialize',
      {
        protocolVersion: '2025-06-18',
        capabilities: {},
        clientInfo: { name: 'smoke-test', version: '1' }
      },
      limit
    )
    const died = daemonDied(home, bin, handshake, m)
    await Promise.race([
      handshake.catch(async (e) => {
        if (m.dying) await died
        throw e
      }),
      died
    ])
    m.send({ jsonrpc: '2.0', method: 'notifications/initialized' })
    const { tools } = await m.request('tools/list', {}, until - Date.now())
    m.tools = new Set(tools.map((t) => t.name))
    return m
  }
  send(message) {
    this.process.stdin.write(JSON.stringify(message) + '\n')
  }
  async request(method, params, limit = MINUTE) {
    need(!this.gone, this.gone)
    const id = this.next++
    const answer = new Promise((ok) => this.waiting.set(id, ok))
    this.send({ jsonrpc: '2.0', id, method, params })
    const reply = await within(
      answer,
      limit,
      `${params.name ?? method}: no answer`
    )
    need(!reply.error, `${params.name ?? method}: ${reply.error?.message}`)
    return reply.result
  }
  /** The text of a tool's reply; an error the tool reports as text is `error`. */
  async raw(tool, args) {
    const result = await this.request('tools/call', {
      name: tool,
      arguments: args
    })
    const text = (result.content ?? []).map((c) => c.text ?? '').join('\n')
    return { text, error: result.isError === true || /^\s*ERROR/.test(text) }
  }
  /** Calls a tool; a reply without `expect` counts as a failure. */
  async call(tool, args, expect = '') {
    const { text, error } = await this.raw(tool, args)
    need(!error && text.includes(expect), `${tool}: ${text.slice(0, 300)}`)
    return text
  }
  async close() {
    this.process.stdin.end()
    await within(this.process.done, 15_000, 'the MCP program did not end')
  }
}

const UUID = /[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}/g

async function saveMemory(mcp, p, type, content, extra) {
  const reply = await mcp.call('neurostrata_add_memory', {
    namespace: p.ns,
    memory_type: type,
    content,
    project_root: p.dir,
    ...extra
  })
  const id = reply.match(UUID)?.[0]
  need(id, `add_memory gave no id: ${reply.slice(0, 200)}`)
  return id
}

const saveFact = (mcp, p) =>
  saveMemory(mcp, p, 'fact', `The linked file needs the word ${p.fact}.`, {
    locations: [{ path: p.linked }]
  })

/** A git project with a pinned rule, a fact tied to a file, and a task. */
async function makeProject(mcp, name, { harness, factLater = false } = {}) {
  const p = {
    ns: `smoke-${name}`,
    dir: dir('projects', name),
    plain: 'src/plain.rs',
    linked: 'src/linked.rs',
    rule: marker('rule'),
    fact: marker('fact')
  }
  fs.mkdirSync(path.join(p.dir, 'src'))
  fs.writeFileSync(path.join(p.dir, p.plain), 'fn plain() {}\n')
  fs.writeFileSync(path.join(p.dir, p.linked), 'fn linked() {}\n')
  const git = await run('git', ['init', '-q'], {
    home: HOME,
    cwd: p.dir,
    log: 'git.log'
  })
  need(git.code === 0, `git init: ${git.code} ${lastLines(git.tail)}`)
  await mcp.call('neurostrata_bootstrap', {
    namespace: p.ns,
    project_root: p.dir,
    ...(harness ? { harness } : {})
  })
  p.ruleId = await saveMemory(
    mcp,
    p,
    'rule',
    `Keep the word ${p.rule} in mind.`,
    {
      metadata: { pinned: true }
    }
  )
  if (!factLater) p.factId = await saveFact(mcp, p)
  // Not the defaults, so a store that drops them shows it.
  p.label = marker('label')
  const task = await mcp.call('neurostrata_task_create', {
    namespace: p.ns,
    title: `Smoke task ${name}`,
    priority: 1,
    labels: [p.label]
  })
  p.taskId = JSON.parse(task).task?.id
  need(p.taskId, `task_create gave no task id: ${task.slice(0, 200)}`)
  return p
}

async function rowsOf(home, ns) {
  const { rows } = await daemonFetch(home, '/cli/read', {
    op: 'list',
    namespace: ns
  })
  return new Map(rows.map((r) => [r.id, r.payload]))
}

/** What must survive a restart, for the three records of a project. */
async function records(home, p) {
  const rows = await rowsOf(home, p.ns)
  const row = (what, id) => {
    need(rows.has(id), `the ${what} of ${p.ns} is not in the store`)
    return rows.get(id)
  }
  const rule = row('rule', p.ruleId)
  const fact = row('fact', p.factId)
  const task = row('task', p.taskId)
  need(rule.content.includes(p.rule), 'the rule lost its text')
  need(rule.metadata.pinned === true, 'the rule is not pinned')
  need(fact.content.includes(p.fact), 'the fact lost its text')
  need(fact.location.includes(p.linked), 'the fact lost its file')
  const { status, history, priority, labels } = task.metadata.task ?? {}
  need(status && Array.isArray(history), 'the task lost its status or notes')
  need(priority === 1, `the task's priority is ${priority}, not 1`)
  need(labels?.includes(p.label), 'the task lost its label')
  need(task.metadata.archived !== true, 'the task was archived')
  if (p.note)
    need(
      history.some((h) => h.note?.includes(p.note)),
      'the task lost its note'
    )
  // Whole stored rows, so no field can change unseen.
  return { rule, fact, task }
}

/** Mirrors opaque_session_token in src/task/claim.rs. */
const sessionToken = (id) =>
  'sid:' +
  createHash('sha256')
    .update(`neurostrata:session:v1:${id}`)
    .digest('hex')
    .slice(0, 16)

/** Holder, state and handoff notes of a task. Older programs have no
 *  neurostrata_task_get, so their stored row is read instead. */
async function readTask(mcp, home, p) {
  let task, claim, live
  if (mcp.tools.has('neurostrata_task_get')) {
    const text = await mcp.call(
      'neurostrata_task_get',
      { id: p.taskId, namespace: p.ns, include_history: true },
      p.taskId
    )
    try {
      ;({ task, claim } = JSON.parse(text))
    } catch {
      throw new Error(`task_get did not return the task: ${text.slice(0, 200)}`)
    }
    live = claim?.live === true
  } else {
    task = (await rowsOf(home, p.ns)).get(p.taskId)?.metadata.task
    claim = task?.claim
    live = Boolean(claim && !claim.ended)
  }
  need(task, 'the task cannot be read')
  const notes = (task.history ?? []).map((h) => h.note ?? '')
  return {
    holder: task.session_token ?? task.session_id ?? claim?.holder?.session_id,
    worktree: task.worktree,
    live,
    ended: Boolean(claim?.ended),
    knowsClaims: Boolean(claim),
    handoffs: notes.flatMap((text) => {
      // "handoff (<reason>, <time>): <text>": src/task/session_events.rs
      // reads its own notes back by the same prefix.
      const m = /^handoff \((.+?), (\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ)\): /.exec(
        text
      )
      const real = (at) =>
        !Number.isNaN(Date.parse(at)) &&
        new Date(at).toISOString().replace('.000', '') === at
      return m && real(m[2]) ? [{ reason: m[1], text }] : []
    })
  }
}

// ------------------------------------------------------------ scripted model

/** Answers one agent session from a fixed list of turns and keeps what the
 *  agent sent. A turn is {say}, {tool, args} or a function returning one. */
class Model {
  static async start(name, turns) {
    const m = new Model()
    Object.assign(m, {
      name,
      turns,
      requests: [],
      bytes: 0,
      calls: 0,
      memoryCalls: new Set(),
      callOf: {},
      compacting: false,
      overLimit: false
    })
    m.server = http.createServer((req, res) =>
      m.answer(req, res).catch((e) => {
        m.failure ??= e
        res.destroy()
      })
    )
    await new Promise((ok) => m.server.listen(0, '127.0.0.1', ok))
    m.url = `http://127.0.0.1:${m.server.address().port}`
    return m
  }
  get work() {
    return this.requests.filter((r) => r.kind === 'work')
  }
  /** Positions, in work request `at`, of the messages after the answer to
   *  the call made in request `index` that carry `word` outside the model's
   *  own calls: a fresh copy delivered with or after that answer. */
  after(at, index, word) {
    const id = this.callOf[index]
    const list = this.work[at]?.body.messages ?? this.work[at]?.body.input ?? []
    const has = (v) =>
      v && typeof v === 'object'
        ? (v.tool_use_id ?? v.call_id ?? v.tool_call_id) === id ||
          Object.values(v).some(has)
        : false
    const from = list.findIndex(has)
    if (from < 0) return []
    return list
      .map((m, i) => [i, i >= from ? this.countIn(m, word) : 0])
      .filter(([, n]) => n > 0)
      .map(([i]) => i)
  }
  /** The answer to the call the model made in work request `index`, as it
   *  stands in a later request: { text, error }, or null when absent. */
  replyTo(index) {
    const id = this.callOf[index]
    let found = null
    const look = (v) => {
      if (found || !v || typeof v !== 'object') return
      if ((v.tool_use_id ?? v.call_id ?? v.tool_call_id) === id && !v.name) {
        const text = JSON.stringify(v.content ?? v.output ?? '')
        found = {
          text,
          error: v.is_error === true || /^"?\s*error\b/i.test(text)
        }
        return
      }
      Object.values(v).forEach(look)
    }
    for (const r of this.work.slice(index + 1))
      look(r.body.messages ?? r.body.input)
    return found
  }
  stop() {
    this.server.closeAllConnections()
    this.server.close()
  }
  async answer(req, res) {
    const chunks = []
    let size = 0
    for await (const c of req) {
      size += c.length
      if (size <= MAX_REQUEST_BYTES) chunks.push(c)
    }
    const route = req.url.split('?')[0]
    const json = (code, value) => {
      res.writeHead(code, { 'content-type': 'application/json' })
      res.end(JSON.stringify(value))
    }
    if (route.endsWith('/count_tokens')) return json(200, { input_tokens: 100 })
    const format = [
      ['/messages', anthropicReply],
      ['/responses', responsesReply],
      ['/chat/completions', chatReply]
    ].find(([end]) => route.endsWith(end))?.[1]
    if (req.method !== 'POST' || !format)
      return json(404, { error: { message: 'not served here' } })
    this.bytes += size
    if (
      size > MAX_REQUEST_BYTES ||
      this.bytes > MAX_CAPTURE_BYTES ||
      this.requests.length >= MAX_REQUESTS
    ) {
      this.overLimit = true
      return json(400, { error: { message: 'capture limit reached' } })
    }
    const body = JSON.parse(Buffer.concat(chunks).toString())
    const kind = this.compacting
      ? 'summary'
      : (body.tools ?? []).length > 0
        ? 'work'
        : 'other'
    this.requests.push({ kind, body })
    fs.appendFileSync(
      path.join(logs, `${this.name}-requests.jsonl`),
      JSON.stringify({ kind, body }) + '\n'
    )
    let turn = { say: 'ok' }
    if (kind === 'summary') {
      turn = { say: '<summary>Some files were read.</summary>' }
      if (this.compactsItself) this.compacting = false
    } else if (kind === 'work') {
      turn = this.turns.shift() ?? { say: 'Done.' }
      if (typeof turn === 'function') turn = await turn(this.work.length - 1)
    }
    if (turn.fillsContext) this.compacting = this.compactsItself = true
    const id = `smoke${++this.calls}`
    if (turn.memoryCall || /neurostrata_/.test(turn.tool ?? ''))
      this.memoryCalls.add(`call_${id}`)
    if (kind === 'work' && turn.tool)
      this.callOf[this.work.length - 1] = `call_${id}`
    const reply = format(id, body, turn)
    if (!body.stream) return json(200, reply.whole)
    res.writeHead(200, { 'content-type': 'text/event-stream' })
    for (const [event, data] of reply.events)
      res.write(
        `${event ? `event: ${event}\n` : ''}data: ${typeof data === 'string' ? data : JSON.stringify(data)}\n\n`
      )
    res.end()
  }
  /** How often `word` stands in work request `index`, outside the model's own
   *  calls and the replies of the NeuroStrata tools it called: that leaves
   *  what a hook or plugin added. */
  added(index, word) {
    const body = this.work[index]?.body
    return body
      ? this.countIn(body.messages ?? body.input, word) +
          this.countIn(body.system ?? body.instructions, word)
      : 0
  }
  /** Counts of `word` (see `added`) in every request of any kind that came
   *  after work request `from` and before work request `to`, such as the
   *  compaction request. */
  addedBetween(from, to, word) {
    const at = (i) => this.requests.indexOf(this.work[i])
    const end = to < this.work.length ? at(to) : this.requests.length
    return this.requests
      .slice(at(from) + 1, end)
      .map(
        (r) =>
          this.countIn(r.body.messages ?? r.body.input, word) +
          this.countIn(r.body.system ?? r.body.instructions, word)
      )
  }
  /** Whether one string added to work request `index` (see `added`) holds
   *  every one of `words`: a note delivered whole, not cut. */
  addedTogether(index, ...words) {
    const body = this.work[index]?.body
    let found = false
    const walk = (v) => {
      if (found) return
      if (typeof v === 'string') {
        found = words.every((w) => v.includes(w))
        return
      }
      if (!v || typeof v !== 'object') return
      if (/^(tool_use|function_call|custom_tool_call)$/.test(v.type)) return
      if (this.memoryCalls.has(v.tool_use_id ?? v.call_id ?? v.tool_call_id))
        return
      for (const [key, x] of Object.entries(v))
        if (key !== 'tool_calls') walk(x)
    }
    if (body)
      for (const v of [
        body.messages ?? body.input,
        body.system ?? body.instructions
      ])
        walk(v)
    return found
  }
  /** How often `word` stands in `v`, leaving out the model's own calls and
   *  the replies of the NeuroStrata tools it called. */
  countIn(v, word) {
    if (typeof v === 'string') return v.split(word).length - 1
    if (!v || typeof v !== 'object') return 0
    if (/^(tool_use|function_call|custom_tool_call)$/.test(v.type)) return 0
    const answers = v.tool_use_id ?? v.call_id ?? v.tool_call_id
    if (this.memoryCalls.has(answers)) return 0
    return Object.entries(v).reduce(
      (n, [key, x]) => n + (key === 'tool_calls' ? 0 : this.countIn(x, word)),
      0
    )
  }
}

/** `fillsContext` also expects the agent to compact before its next model
 *  call; `reportsFull` only reports the size, for an agent that compacts
 *  between prompts. */
const tokensFor = (turn) =>
  turn.fillsContext || turn.reportsFull ? 60_000 : 100

function anthropicReply(id, body, turn) {
  const usage = { input_tokens: tokensFor(turn), output_tokens: 10 }
  const block = turn.tool
    ? { type: 'tool_use', id: `call_${id}`, name: turn.tool, input: turn.args }
    : { type: 'text', text: turn.say }
  const stop_reason = turn.tool ? 'tool_use' : 'end_turn'
  const message = {
    id: `msg_${id}`,
    type: 'message',
    role: 'assistant',
    model: body.model,
    content: [],
    stop_reason: null,
    stop_sequence: null,
    usage
  }
  const events = [
    { type: 'message_start', message },
    {
      type: 'content_block_start',
      index: 0,
      content_block: turn.tool
        ? { ...block, input: {} }
        : { ...block, text: '' }
    },
    {
      type: 'content_block_delta',
      index: 0,
      delta: turn.tool
        ? { type: 'input_json_delta', partial_json: JSON.stringify(turn.args) }
        : { type: 'text_delta', text: turn.say }
    },
    { type: 'content_block_stop', index: 0 },
    {
      type: 'message_delta',
      delta: { stop_reason, stop_sequence: null },
      usage
    },
    { type: 'message_stop' }
  ]
  return {
    whole: { ...message, content: [block], stop_reason },
    events: events.map((e) => [e.type, e])
  }
}

function responsesReply(id, body, turn) {
  const call = { call_id: `call_${id}`, name: turn.tool, status: 'completed' }
  const item = turn.patch
    ? { ...call, type: 'custom_tool_call', id: `ctc_${id}`, input: turn.patch }
    : turn.tool
      ? {
          ...call,
          type: 'function_call',
          id: `fc_${id}`,
          ...(turn.server ? { namespace: turn.server } : {}),
          arguments: JSON.stringify(turn.args)
        }
      : {
          type: 'message',
          id: `msg_${id}`,
          role: 'assistant',
          status: 'completed',
          content: [{ type: 'output_text', text: turn.say, annotations: [] }]
        }
  const input_tokens = tokensFor(turn)
  const response = {
    id: `resp_${id}`,
    object: 'response',
    created_at: 1,
    model: body.model,
    status: 'completed',
    output: [item],
    usage: {
      input_tokens,
      input_tokens_details: { cached_tokens: 0 },
      output_tokens: 10,
      output_tokens_details: { reasoning_tokens: 0 },
      total_tokens: input_tokens + 10
    }
  }
  const events = [
    {
      type: 'response.created',
      response: { ...response, status: 'in_progress', output: [], usage: null }
    },
    { type: 'response.output_item.added', output_index: 0, item },
    { type: 'response.output_item.done', output_index: 0, item },
    { type: 'response.completed', response }
  ]
  return { whole: response, events: events.map((e) => [e.type, e]) }
}

function chatReply(id, body, turn) {
  const message = turn.tool
    ? {
        role: 'assistant',
        content: null,
        tool_calls: [
          {
            index: 0,
            id: `call_${id}`,
            type: 'function',
            function: { name: turn.tool, arguments: JSON.stringify(turn.args) }
          }
        ]
      }
    : { role: 'assistant', content: turn.say }
  const finish_reason = turn.tool ? 'tool_calls' : 'stop'
  const base = { id: `chat_${id}`, created: 1, model: body.model }
  const prompt_tokens = tokensFor(turn)
  const usage = {
    prompt_tokens,
    completion_tokens: 10,
    total_tokens: prompt_tokens + 10
  }
  const chunk = (choice, more) => [
    '',
    {
      ...base,
      object: 'chat.completion.chunk',
      choices: [{ index: 0, ...choice }],
      ...more
    }
  ]
  return {
    whole: {
      ...base,
      object: 'chat.completion',
      choices: [{ index: 0, message, finish_reason }],
      usage
    },
    events: [
      chunk({ delta: message, finish_reason: null }),
      chunk({ delta: {}, finish_reason }, { usage }),
      ['', '[DONE]']
    ]
  }
}

// ------------------------------------------------------------ agent programs
//
// `setup` writes only what a user adds by hand: the model's address, the MCP
// server, trust and permissions, in the user-level config files, which
// NeuroStrata's installer does not write (it writes the project's own). Hooks and plugins come from NeuroStrata's own
// installer, so a broken installer fails the checks. `drive` runs one session;
// with `whole` it is compacted halfway, inside the running program.

const bins = (name) => path.join(root, 'agents', name, 'node_modules/.bin')

const claude = {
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
    const server = { type: 'stdio', command: NEW, args: [] }
    fs.writeFileSync(
      path.join(HOME, '.claude.json'),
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
        ...['--allowedTools', 'Read,Agent,mcp__neurostrata']
      ],
      {
        home: HOME,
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
      c.stdin.write(JSON.stringify({ type: 'user', message }) + '\n')
      const ok = await poll(() => answered > before || ended, MINUTE)
      need(ok && !ended, `no answer to "${content}": ${lastLines(c.tail, 1)}`)
    }
    await say('Please start.')
    for (const said of session.then ?? []) {
      if (said === '/clear') {
        // A /clear asks the model nothing, and its answer is no result.
        const message = { role: 'user', content: said }
        c.stdin.write(JSON.stringify({ type: 'user', message }) + '\n')
        const ids = session.ids.length
        need(
          await poll(() => session.ids.length > ids || ended, MINUTE),
          `no new session after /clear: ${lastLines(c.tail, 1)}`
        )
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

const codex = {
  name: 'codex',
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
    tool: 'spawn_agent',
    server: 'collaboration',
    args: {
      task_name: 'look',
      message: `Please look at ${p.plain}.`,
      fork_turns: 'none'
    }
  }),
  waitChild: { tool: 'exec_command', args: { cmd: 'sleep 15' } },
  encryptsTasks: true,
  edit: (p, file, from, to) => ({
    tool: 'apply_patch',
    patch: `*** Begin Patch\n*** Update File: ${file}\n@@\n-${from}\n+${to}\n*** End Patch`
  }),
  setup(p, url) {
    const s = JSON.stringify // A JSON string is a valid TOML string here.
    fs.mkdirSync(path.join(HOME, '.codex'), { recursive: true })
    // gpt-5.5: this Codex knows it, and it still gets tools one by one
    // instead of through code mode.
    fs.writeFileSync(
      path.join(HOME, '.codex/config.toml'),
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
command = ${s(NEW)}
[projects.${s(p.dir)}]
trust_level = "trusted"
`
    )
  },
  async drive(p, model, session) {
    const c = child(
      path.join(bins('codex'), 'codex'),
      ['exec', '--json', '--dangerously-bypass-hook-trust', 'Please start.'],
      { home: HOME, cwd: p.dir, log: 'codex.log', env: { SMOKE_KEY: 'smoke' } }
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

const opencode = {
  name: 'opencode',
  title: 'OpenCode',
  pkg: '@opencode/cli@2.6.6',
  compactReason: 'manual',
  endReason: 'deleted',
  look: (p, file) => ({ tool: 'read', args: { path: path.join(p.dir, file) } }),
  touch(p) {
    return this.look(p, p.linked)
  },
  memory: (tool, args) => ({ tool: `neurostrata_neurostrata_${tool}`, args }),
  spawn: (p) => ({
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
    const folder = path.join(HOME, '.config/opencode')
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
              command: [NEW],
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
        home: HOME,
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
        await api('POST', `${at}/compact`, {})
        await wait()
        model.compacting = false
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
const opencodeCode = {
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

/** Installs the programs one after another, to keep memory use low. */
async function install(agents) {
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
    a.installed.resolve(
      await run('npm', args, at, 5 * MINUTE).then(
        ({ code, tail }) => (code === 0 ? null : `npm: ${lastLines(tail, 6)}`),
        (e) => e.message
      )
    )
  }
}

// ------------------------------------------------------------ agent sessions

/** Runs a session and always returns its record: what went wrong in it is
 *  kept, so each check can still judge the part that it needs. */
async function runSession(
  a,
  p,
  turns,
  whole,
  label = whole ? '' : '-next',
  more = {}
) {
  // `late`: a session of the checks after `upgrade`, which run on purpose.
  need(!movedOn || more.late, 'the run moved on')
  const model = await Model.start(`${a.name}${label}`, turns)
  more.onModel?.(model)
  const session = { model, at: {}, id: undefined, ids: [], trouble: null }
  Object.assign(session, more)
  session.sawEnd = async () => (await readTask(client, HOME, p)).ended
  try {
    a.setup(p, model.url)
    await within(a.drive(p, model, session, whole), 5 * MINUTE, 'it hung')
  } catch (e) {
    session.trouble = `${a.title}: ${e.message}`
  }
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
function judge(session, ok, why) {
  need(!session.model.overLimit, 'capture limit reached')
  need(ok, session.trouble ? `${why}; ${session.trouble}` : why)
}

/** First session: read, touch the linked file twice, claim, look a file up,
 *  compact, look another one up, end. The store is read while the program
 *  waits for the model's answer, so nothing else moves meanwhile. */
async function firstSession(a) {
  const trouble = await a.installed.promise
  need(!trouble, trouble)
  need(!movedOn, 'the run moved on')
  const p = (a.project = await makeProject(client, a.name, {
    harness: (a.sameInstallAs ?? a).name,
    factLater: a.edits
  }))
  p.first = marker('look')
  p.second = marker('look')
  const s = { at: {} }
  const lookUp = (word) =>
    a.memory('memories_for_file', { namespace: p.ns, path: `src/${word}.rs` })
  const touch = (nth) => async (index) => {
    s.at[`touch${nth}`] = index
    if (a.edits && nth === 1) p.factId = await saveFact(client, p)
    return a.touch(p, nth)
  }
  const claim = (index) => {
    s.at.claim = index
    return a.memory('task_claim', {
      id: p.taskId,
      namespace: p.ns,
      assignee: 'smoke',
      session_id: 'made-up-id'
    })
  }
  // With --skip handoff, the session only reads and touches the file: no
  // claim, no compaction, no end to wait for.
  if (options.skip.has('handoff')) {
    // Codex touches the file by editing, which needs a claim: it only reads,
    // and its fact is saved here so `kept` still covers its project.
    if (a.edits) p.factId = await saveFact(client, p)
    const turns = a.edits
      ? [() => a.look(p, p.plain), { say: 'Done.' }]
      : [() => a.look(p, p.plain), touch(1), touch(2), { say: 'Done.' }]
    return Object.assign(await runSession(a, p, turns, false, ''), s)
  }
  const steps = a.edits
    ? [claim, touch(1), touch(2)]
    : [touch(1), touch(2), claim]
  const turns = [
    () => a.look(p, p.plain),
    ...steps,
    async () => {
      s.claimed = await readTask(client, HOME, p)
      s.madeUp = await client.raw('neurostrata_task_claim', {
        id: p.taskId,
        namespace: p.ns,
        assignee: 'someone-else',
        session_id: 'made-up-id'
      })
      s.afterRefusal = s.beforeCompact = await readTask(client, HOME, p)
      return { ...lookUp(p.first), fillsContext: a.edits }
    },
    // The notes as they stand just before the compaction, so the compaction
    // note must be a new one. Codex compacts right after the lookup, with no
    // turn between, so its notes are read just before the lookup.
    ...(a.edits
      ? []
      : [
          async () => {
            s.beforeCompact = await readTask(client, HOME, p)
            return { say: 'First part done.' }
          }
        ]),
    async (index) => {
      s.at.afterCompact = index
      const was = s.beforeCompact.handoffs
      s.compacted = await poll(async () => {
        const t = await readTask(client, HOME, p)
        const latest = t.handoffs.at(-1)
        const isNew =
          latest &&
          (t.handoffs.length > was.length || latest.text !== was.at(-1)?.text)
        return isNew && t
      }, 30_000)
      return lookUp(p.second)
    },
    { say: 'Second part done.' }
  ]
  const session = await runSession(a, p, turns, true)
  Object.assign(session, s)
  // The end note may follow the compaction note or, since the end replays
  // into the latest handoff, take its place: either way it is a new latest.
  session.before = s.compacted?.handoffs.length ?? 0
  const compactNote = (session.compactNote = s.compacted?.handoffs.at(-1)?.text)
  session.closed = await poll(async () => {
    const t = await readTask(client, HOME, p)
    const latest = t.handoffs.at(-1)
    return t.ended && latest && latest.text !== compactNote && t
  }, 30_000)
  // A second end note may land after the first one: read again a little later.
  if (session.closed) await sleep(3000)
  session.last = await readTask(client, HOME, p)
  return session
}

/** The agent program ran the whole session and ended without an error.
 *  Each other check judges only its own part, so this one reports what
 *  went wrong with the program itself. */
function clean(s) {
  need(!s.model.overLimit, 'capture limit reached')
  need(!s.trouble, s.trouble)
  need(
    s.model.turns.length === 0,
    `the session ended with ${s.model.turns.length} scripted turns unused`
  )
}

/** A refusal because the claim is live: its code where the program sends
 *  one (src/task/claim.rs), else older programs' wording. */
const refusedAsLive = (text) => {
  // The last code wins, as in refusal_code(): a reply may quote another.
  const code = [...text.matchAll(/\[code: (\w+)\]/g)].at(-1)?.[1]
  return code ? code === 'holder_live' : /claim\b.*\blive\b/i.test(text)
}

const firstChecks = {
  session: clean,
  rules(s, a, p) {
    judge(s, s.model.work.length > 0, 'the model was never asked')
    judge(s, firstAt(s, p.rule) === 0, late(s, p.rule, 'the pinned rule'))
  },
  claim(s) {
    judge(s, s.claimed, 'the task was not claimed')
    judge(s, s.id, 'the session id is unknown')
    const mine = (t) => t.holder === s.id || t.holder === sessionToken(s.id)
    judge(s, mine(s.claimed), 'the claim is not held by the real session')
    judge(
      s,
      s.madeUp.error &&
        refusedAsLive(s.madeUp.text) &&
        mine(s.afterRefusal) &&
        s.afterRefusal.live,
      `another session could take the live claim: ${s.madeUp.text.slice(0, 200)}`
    )
  },
  'file-memory'(s, a, p) {
    const { touch1, touch2 } = s.at
    judge(s, touch2 !== undefined, 'the linked file was not touched twice')
    judge(s, s.model.work[touch2 + 1], 'the second touch did not complete')
    for (const [nth, at] of [
      [1, touch1],
      [2, touch2]
    ]) {
      const got = s.model.replyTo(at)
      judge(s, got, `touch ${nth} got no answer`)
      judge(s, !got.error, `touch ${nth} failed: ${got.text.slice(0, 200)}`)
      // A read proves itself by the file's text; an edit by the file below.
      if (!a.edits)
        judge(
          s,
          got.text.includes('fn linked()'),
          `touch ${nth} did not read the file: ${got.text.slice(0, 200)}`
        )
    }
    const seen = (i) => s.model.added(i, p.fact)
    for (let i = 0; i <= touch1; i++)
      judge(s, seen(i) === 0, `the fact was in request ${i}, before the touch`)
    judge(s, seen(touch1 + 1) > 0, 'touching the file did not bring its fact')
    judge(s, seen(touch1 + 1) === 1, 'the fact came twice with the first touch')
    judge(
      s,
      seen(touch2 + 1) <= seen(touch2),
      'the fact was sent a second time'
    )
    // Equal counts can hide a copy that was dropped and sent again: no copy
    // may stand at or after the second touch's answer.
    // Nor in any later request before the compaction: a copy held back
    // until a later reply is still a second delivery.
    const until = s.at.afterCompact ?? s.model.work.length
    // Any request up to the compaction, the compaction request and the
    // system prompt included, may hold no more copies than the second
    // touch's answer did.
    const most = Math.max(...s.model.addedBetween(touch2 + 1, until, p.fact), 0)
    judge(
      s,
      most <= seen(touch2 + 1),
      `a later request held the fact ${most} times`
    )
    for (let r = touch2 + 1; r < until; r++) {
      const fresh = s.model.after(r, touch2, p.fact)
      judge(
        s,
        fresh.length === 0,
        `the fact was sent again after the second touch (request ${r}, message ${fresh[0]})`
      )
    }
    if (a.edits)
      judge(
        s,
        fs.readFileSync(path.join(p.dir, p.linked), 'utf8').includes('/* 2 */'),
        'the second edit did not reach the file'
      )
  },
  compact(s, a, p) {
    // OpenCode compacts a short conversation without asking the model, so
    // the proof is that the conversation the model gets afterwards is shorter.
    const after = s.at.afterCompact
    judge(s, after !== undefined, 'the session did not go on')
    const size = (i) => {
      const body = s.model.work[i].body
      return (body.messages ?? body.input).length
    }
    judge(
      s,
      size(after) < size(after - 1),
      'the conversation was not compacted'
    )
    judge(s, s.compacted, 'no new handoff note within 30s of the compaction')
    const note = s.compacted.handoffs.at(-1)
    judge(
      s,
      note.reason === a.compactReason,
      `the note's reason is "${note.reason}", not "${a.compactReason}"`
    )
    judge(
      s,
      note.text.includes(p.first),
      'the note does not name the file looked up'
    )
    judge(s, s.compacted.live, 'the claim is no longer live')
    judge(
      s,
      s.compacted.holder === s.claimed.holder,
      'the claim moved to another holder'
    )
  },
  // The file looked up before the compaction is named only in the handoff
  // note, so only a hook or plugin can bring it back into the conversation.
  'after-compact'(s, a, p) {
    judge(s, s.at.afterCompact !== undefined, 'the session did not go on')
    judge(s, s.compacted, 'no handoff note was written at the compaction')
    judge(
      s,
      s.model.addedTogether(
        s.at.afterCompact,
        s.compacted.handoffs.at(-1).text.trim(),
        p.first
      ),
      s.model.added(s.at.afterCompact, noteHead(s.compacted.handoffs.at(-1))) >
        0
        ? 'the handoff note reached the first request after the compaction, but not whole'
        : 'the handoff note did not reach the first request after the compaction'
    )
  },
  end(s, a, p) {
    judge(
      s,
      s.closed,
      'no new handoff note and ended claim within 30s of the end'
    )
    const note = s.closed.handoffs.at(-1)
    judge(
      s,
      note.reason === a.endReason,
      `the note's reason is "${note.reason}", not "${a.endReason}"`
    )
    judge(
      s,
      note.text.includes(p.second),
      'the note does not name the last file looked up'
    )
    judge(
      s,
      s.last.handoffs.at(-1).text === note.text &&
        s.last.handoffs.filter((n) => n.reason === a.endReason).length === 1 &&
        // Notes other than the compaction and end notes stay as they were.
        s.last.handoffs.length ===
          s.before -
            (s.compactNote ? 1 : 0) +
            (s.last.handoffs.some((n) => n.text === s.compactNote) ? 1 : 0) +
            1,
      'more than one new handoff note'
    )
  }
}

/** Next session in the same folder, after the pinned rule was corrected. */
/** Replaces the project's rule with one naming `word`; the replacement is
 *  the live rule from then on. */
async function correctRule(p, word, reason) {
  const content = `Keep the word ${word} in mind.`
  const text = await client.call('neurostrata_supersede_memory', {
    namespace: p.ns,
    id: p.ruleId,
    content,
    reason
  })
  // The new row is found in the store by its random word, not read from the
  // reply's wording: search result headers carry each row's id.
  const found = await client.call('neurostrata_search_memory', {
    namespace: p.ns,
    query: content
  })
  // Each result is its header followed by its text; only a row whose own
  // text has the new word counts.
  const ids = found
    .split(/(?=--- Memory ID: )/)
    .map((block) => [/^--- Memory ID: (\S+) ---/.exec(block)?.[1], block])
    .filter(([id, block]) => id && id !== p.ruleId && block.includes(word))
    .map(([id]) => id)
  need(
    ids.length > 0,
    `the corrected rule is not in the store: ${text.slice(0, 200)}`
  )
  p.ruleId = ids[0]
}

async function nextSession(a) {
  const p = a.project
  need(p?.ruleId, 'its project was not set up')
  p.oldRule = p.rule
  p.rule = marker('newrule')
  await correctRule(p, p.rule, 'corrected by the smoke test')
  const turns = [() => a.look(p, p.plain), { say: 'Looked.' }]
  return runSession(a, p, turns, false)
}

const reached = (s, word) =>
  s.model.work.some((_, i) => s.model.added(i, word) > 0)

/** The first work request that carries `word`, or -1. */
const firstAt = (s, word) =>
  s.model.work.findIndex((_, i) => s.model.added(i, word) > 0)

/** Why `what` was not in the first request: missing, or late. */
const late = (s, word, what) => {
  const at = firstAt(s, word)
  return at < 0
    ? `${what} reached no request`
    : `${what} came only with request ${at}, not before the first decision`
}

/** "handoff (<reason>, <time>)": only the note carries it. */
const noteHead = (note) => note.text.slice(0, note.text.indexOf('): ') + 1)

const nextChecks = {
  'next-session': clean,
  async next(s, a, p) {
    const notes = (await readTask(client, HOME, p)).handoffs
    // The end note as `end` saw it, so a note changed since cannot pass.
    const latest = a.first && (await a.first()).closed.handoffs.at(-1)
    need(latest, 'no end note was recorded')
    need(
      notes.at(-1)?.text === latest.text,
      'the end note changed in the store after the session ended'
    )
    // A second end note that came after the end check shows here.
    const ends = notes.filter((n) => n.reason === a.endReason).length
    need(ends === 1, `${ends} end notes in the store`)
    judge(s, s.model.work.length > 0, 'the model was never asked')
    judge(
      s,
      s.model.addedTogether(0, latest.text.trim(), p.second),
      firstAt(s, noteHead(latest)) !== 0
        ? late(s, noteHead(latest), 'the latest handoff note')
        : 'the handoff note reached the first request, but not whole'
    )
  },
  'corrected-rule'(s, a, p) {
    judge(s, s.model.work.length > 0, 'the model was never asked')
    const old = s.model.requests.some((r) =>
      JSON.stringify(r.body).includes(p.oldRule)
    )
    const now = reached(s, p.rule)
    judge(
      s,
      !old,
      `the old rule was sent${now ? ' beside the new one' : ' and the new one was not'}`
    )
    judge(s, firstAt(s, p.rule) === 0, late(s, p.rule, 'the corrected rule'))
  }
}

/** A third session, on a stopped daemon: the agent starts it. Mid-session
 *  the rule is corrected, then the daemon is restarted cleanly, and the
 *  agent must still reach NeuroStrata. Only the test's own steps move meanwhile:
 *  the turns run while the agent waits for the model. */
async function liveSession(a) {
  const p = a.project
  need(p?.ruleId, 'its project was not set up')
  need(!movedOn, 'the run moved on')
  await client.close()
  await daemon.shutdown()
  const s = { at: {} }
  const list = () => a.memory('task_list', { namespace: p.ns })
  const turns = [
    (index) => {
      s.at.first = index
      return list()
    },
    async (index) => {
      s.daemons = daemonsOf(NEW).length
      client = await Mcp.open(HOME, NEW, MINUTE)
      await daemon.adopt(HOME, NEW)
      p.liveRule = marker('liverule')
      await correctRule(p, p.liveRule, 'corrected during a session')
      s.at.ruleChanged = index
      return a.look(p, p.plain)
    },
    async (index) => {
      s.at.restart = index
      await client.close()
      await daemon.shutdown()
      // A clean restart: a new daemon is up before the agent calls again. The
      // MCP program starts a daemon only when it starts itself, so the
      // agent's own one must reach the new daemon.
      client = await Mcp.open(HOME, NEW, MINUTE)
      await client.call('neurostrata_list_namespaces', {}, ownProject.ns)
      await daemon.adopt(HOME, NEW)
      return list()
    },
    { say: 'Done.' }
  ]
  try {
    return Object.assign(await runSession(a, p, turns, false, '-live'), s)
  } finally {
    // Whoever started the daemon now, the next check talks to it.
    client = await Mcp.open(HOME, NEW, MINUTE)
    await client.call('neurostrata_list_namespaces', {}, ownProject.ns)
    await daemon.adopt(HOME, NEW)
  }
}

/** The tool answer to the call made at work request `at`, without error. */
// What a successful reply holds, for each kind of call the cases make. The
// reply is JSON inside the agent's JSON, so its quotes may be escaped.
const CLAIMED = /\\?"claimed\\?"\s*:\s*true/
const LISTED = /\\?"tasks\\?"\s*:\s*\[/
const UPDATED = /\\?"appended\\?"\s*:\s*\{/

const answered = (s, at, what, p, ok = /./) => {
  judge(s, at !== undefined, `the session did not reach ${what}`)
  const got = s.model.replyTo(at)
  judge(s, got, `${what} got no answer`)
  judge(s, !got.error, `${what} failed: ${got.text.slice(0, 200)}`)
  // Some agents hand the model a failed call as plain text with no error
  // flag, so a call counts as answered only when its reply names the task.
  judge(
    s,
    got.text.includes(p.taskId) && ok.test(got.text),
    `${what} did not answer about the task: ${got.text.slice(0, 200)}`
  )
}

const liveChecks = {
  'cold-start'(s, a, p) {
    answered(s, s.at.first, 'its first NeuroStrata call', p, LISTED)
    judge(
      s,
      s.daemons === 1,
      `${s.daemons} daemons ran after the agent started one`
    )
  },
  'mid-rule'(s, a, p) {
    const at = s.at.ruleChanged
    judge(s, at !== undefined, 'the session did not reach the correction')
    judge(
      s,
      s.model.work.some((_, i) => i > at && s.model.added(i, p.liveRule) > 0),
      'no request after the correction carried the corrected rule'
    )
  },
  'across-restart'(s, a, p) {
    answered(s, s.at.restart, 'its call after the daemon restarted', p, LISTED)
  },
  'live-session': clean
}

/** Claude Code only: claim the task, /clear, go on. The new session takes
 *  the claim over and is shown the task's handoff. Codex can clear only in
 *  an interactive terminal session, which this script does not drive. */
async function clearSession(a) {
  const p = a.project
  need(p?.taskId, 'its project was not set up')
  const s = { at: {} }
  const turns = [
    () =>
      a.memory('task_claim', {
        id: p.taskId,
        namespace: p.ns,
        assignee: 'smoke',
        session_id: 'made-up-id'
      }),
    async () => {
      s.before = await readTask(client, HOME, p)
      return { say: 'Claimed.' }
    },
    async (index) => {
      s.at.afterClear = index
      s.after = await readTask(client, HOME, p)
      return { say: 'Going on.' }
    }
  ]
  const more = { then: ['/clear', 'Please go on.'] }
  return Object.assign(await runSession(a, p, turns, false, '-clear', more), s)
}

const clearChecks = {
  clear(s) {
    judge(s, s.before, 'the session did not claim the task')
    judge(
      s,
      s.before.live && s.before.holder === sessionToken(s.ids[0]),
      'the claim was not held by the session before /clear'
    )
    judge(s, s.ids.length === 2, `${s.ids.length} sessions, not 2`)
    judge(s, s.after, 'the session did not go on after /clear')
    judge(s, s.after.live, 'the claim is not live after /clear')
    judge(
      s,
      s.after.holder === sessionToken(s.ids[1]),
      'the new session did not take the claim over'
    )
  },
  'after-clear'(s) {
    const note = s.after?.handoffs.at(-1)
    judge(s, note, 'the task has no handoff note')
    judge(
      s,
      s.model.addedTogether(s.at.afterClear, note.text.trim()),
      "the task's handoff note did not reach the first request after /clear"
    )
  },
  'clear-session': clean
}

/** A project of its own for one case: a case that fails may leave its
 *  claim live, which must not decide the next case. */
async function caseProject(a, what) {
  need(a.project, 'its project was not set up')
  need(!movedOn, 'the run moved on')
  const p = await makeProject(client, `${a.name}-${what}`, {
    harness: (a.sameInstallAs ?? a).name
  })
  a.caseProjects = [...(a.caseProjects ?? []), p]
  return p
}

const claimTurn = (a, p) => () =>
  a.memory('task_claim', {
    id: p.taskId,
    namespace: p.ns,
    assignee: 'smoke',
    session_id: 'made-up-id'
  })

/** OpenCode only: session A claims the task, a new session B runs on the
 *  same server, then A goes on. B must neither take nor see A's task. */
async function twoSessions(a) {
  const p = await caseProject(a, 'two')
  const s = { at: {}, project: p }
  const turns = [
    (index) => {
      s.at.claim = index
      return claimTurn(a, p)()
    },
    async () => {
      s.afterA = await readTask(client, HOME, p)
      return { say: 'Claimed.' }
    },
    async (index) => {
      s.at.b = index
      s.duringB = await readTask(client, HOME, p)
      return { say: 'Hello.' }
    },
    (index) => {
      s.at.resumed = index
      return a.memory('task_update', {
        id: p.taskId,
        namespace: p.ns,
        note: `Smoke resumed ${marker('note')}`
      })
    },
    async () => {
      s.afterResume = await readTask(client, HOME, p)
      return { say: 'Done.' }
    }
  ]
  const plan = async ({ api, newSession, prompt }) => {
    const first = await newSession()
    s.firstId = first
    await prompt(first, 'Please start.')
    const second = await newSession()
    await prompt(second, 'Hello.')
    await prompt(first, 'Please go on.')
    await api('DELETE', `/session/${second}`)
    await api('DELETE', `/session/${first}`)
  }
  return Object.assign(
    await runSession(a, p, turns, false, '-two', { plan }),
    s
  )
}

/** OpenCode only: with a small context window, a turn that reports a full
 *  context makes OpenCode compact by itself, which must write a handoff. */
async function autoCompactSession(a) {
  const p = await caseProject(a, 'auto')
  const s = { at: {}, project: p }
  const turns = [
    (index) => {
      s.at.claim = index
      return claimTurn(a, p)()
    },
    async () => {
      s.beforeCompact = await readTask(client, HOME, p)
      return { say: 'First part done.', reportsFull: true }
    },
    async (index) => {
      s.at.afterCompact = index
      const was = s.beforeCompact.handoffs
      s.compacted = await poll(async () => {
        const t = await readTask(client, HOME, p)
        const latest = t.handoffs.at(-1)
        const isNew =
          latest &&
          (t.handoffs.length > was.length || latest.text !== was.at(-1)?.text)
        return isNew && t
      }, 30_000)
      return { say: 'Done.' }
    }
  ]
  const plan = async ({ api, newSession, prompt }) => {
    const id = await newSession()
    await prompt(id, 'Please start.')
    await prompt(id, 'Please go on.')
    await api('DELETE', `/session/${id}`)
  }
  a.autoCompact = true
  try {
    return Object.assign(
      await runSession(a, p, turns, false, '-auto', { plan }),
      s
    )
  } finally {
    a.autoCompact = false
  }
}

/** Codex and OpenCode: an edit before a claim is refused, the same edit
 *  after the claim goes through. Judged by the file itself. */
async function gateSession(a) {
  // Its own project: the guard lets edits through while any task of the
  // project is in progress, and earlier sessions left this agent's one so.
  const p = await caseProject(a, 'gate')
  const s = { at: {}, project: p, file: 'src/gated.rs' }
  const at = path.join(p.dir, s.file)
  const [from, to] = ['fn gated() {}', `fn gated() { /* ${marker('edit')} */ }`]
  fs.writeFileSync(at, `${from}\n`)
  s.from = `${from}\n`
  s.to = to
  const turns = [
    () => a.edit(p, s.file, from, to),
    async (index) => {
      s.afterRefusal = fs.readFileSync(at, 'utf8')
      s.at.claim = index
      return claimTurn(a, p)()
    },
    () => a.edit(p, s.file, from, to),
    () => {
      s.afterClaim = fs.readFileSync(at, 'utf8')
      return { say: 'Done.' }
    }
  ]
  return Object.assign(await runSession(a, p, turns, false, '-gate'), s)
}

/** The agent's own subagent: it must be told its parent's task and no
 *  other, and the parent's claim must outlive it. */
async function subagentSession(a) {
  const p = await caseProject(a, 'child')
  const s = { at: {}, project: p }
  const asked = `Please look at ${p.plain}.`
  // Whose request it is shows in its first user message: the parent's is
  // the prompt, the subagent's is what the parent asked it. The subagent
  // starts without the parent's history.
  const fromChild = (index) => {
    const body = s.model?.work[index]?.body ?? {}
    const said = (body.messages ?? body.input ?? [])
      .filter((m) => m.role === 'user')
      .map((m) => JSON.stringify(m.content ?? ''))
    // Codex sends the subagent its task encrypted, so only the parent's
    // prompt tells them apart there.
    return (
      !said.some((t) => t.includes('Please start.')) &&
      (a.encryptsTasks || said.some((t) => t.includes(asked)))
    )
  }
  // The parent waits for its subagent in Claude Code and OpenCode, but the
  // order is read from each request, not assumed.
  const next = async (index) => {
    if (fromChild(index)) {
      s.at.child ??= index
      return { say: 'Looked.' }
    }
    // A parent that goes on before its subagent asked waits once; its
    // request after the wait is one turn more.
    if (a.waitChild && !s.waited && s.at.child === undefined) {
      s.waited = true
      s.model.turns.unshift(next)
      return a.waitChild
    }
    // A subagent may still be ending when its parent goes on, so the claim
    // is read again for 10s: one read that lost it is enough to fail.
    const held = (t) => t?.live && t.holder === s.claimed?.holder
    s.afterChild = await readTask(client, HOME, p)
    for (let t = 0; t < 10 && held(s.afterChild); t++) {
      await sleep(1000)
      s.afterChild = await readTask(client, HOME, p)
    }
    s.parentWentOn = s.at.child !== undefined
    return { say: 'Done.' }
  }
  const turns = [
    (index) => {
      s.at.claim = index
      return claimTurn(a, p)()
    },
    async () => {
      s.claimed = await readTask(client, HOME, p)
      return a.spawn(p)
    },
    next,
    next
  ]
  const model = { work: [] }
  s.model = model
  const session = await runSession(a, p, turns, false, '-child', {
    onModel: (m) => (s.model = m)
  })
  return Object.assign(session, s)
}

/** Claude Code and OpenCode: the session runs in a second git worktree
 *  of the project and claims the task for the first one. Its compaction
 *  and its end must still reach the claim. */
async function worktreeSession(a) {
  const p = await caseProject(a, 'worktree')
  const git = (...args) =>
    run(
      'git',
      ['-c', 'user.name=smoke', '-c', 'user.email=smoke@invalid', ...args],
      {
        home: HOME,
        cwd: p.dir,
        log: 'git.log'
      }
    )
  const second = `${p.dir}-second`
  for (const args of [
    ['add', '-A'],
    ['commit', '-q', '--allow-empty', '-m', 'smoke'],
    ['worktree', 'add', '-q', second]
  ]) {
    const r = await git(...args)
    need(r.code === 0, `git ${args[0]}: ${lastLines(r.tail)}`)
  }
  const q = { ...p, dir: second, mainDir: p.dir }
  const s = { at: {}, project: p }
  const turns = [
    (index) => {
      s.at.claim = index
      return a.memory('task_claim', {
        id: p.taskId,
        namespace: p.ns,
        assignee: 'smoke',
        session_id: 'made-up-id',
        project_root: p.dir,
        worktree: p.dir
      })
    },
    async () => {
      s.claimed = s.beforeCompact = await readTask(client, HOME, p)
      return { say: 'First part done.' }
    },
    async (index) => {
      s.at.afterCompact = index
      const was = s.beforeCompact.handoffs
      s.compacted = await poll(async () => {
        const t = await readTask(client, HOME, p)
        const latest = t.handoffs.at(-1)
        const isNew =
          latest &&
          (t.handoffs.length > was.length || latest.text !== was.at(-1)?.text)
        return isNew && t
      }, 30_000)
      return { say: 'Second part done.' }
    }
  ]
  const session = Object.assign(
    await runSession(a, q, turns, true, '-worktree'),
    s
  )
  const compactNote = s.compacted?.handoffs.at(-1)?.text
  // The end note: new since the compaction and written for the end, so a
  // compaction note that arrives late does not pass for it.
  session.closed = await poll(async () => {
    const t = await readTask(client, HOME, p)
    const latest = t.handoffs.at(-1)
    return (
      t.ended &&
      latest &&
      latest.text !== compactNote &&
      latest.reason === a.endReason &&
      t
    )
  }, 30_000)
  return session
}

const sharedChecks = {
  'worktree-compact'(s, a, p) {
    answered(s, s.at.claim, 'the claim for the first worktree', p, CLAIMED)
    judge(s, s.claimed?.live, 'the session did not hold the claim')
    judge(s, s.id, 'the session id is unknown')
    judge(
      s,
      s.claimed.holder === s.id || s.claimed.holder === sessionToken(s.id),
      "the claim is not held by the session's own id"
    )
    // The claim must name the first worktree, or the case is an ordinary
    // same-worktree session.
    judge(
      s,
      s.claimed.worktree === p.dir,
      `the claim names worktree ${s.claimed.worktree}, not ${p.dir}`
    )
    judge(s, s.compacted, 'no new handoff note within 30s of the compaction')
    const note = s.compacted.handoffs.at(-1)
    judge(
      s,
      note.reason === a.compactReason,
      `the note's reason is "${note.reason}", not "${a.compactReason}"`
    )
    judge(s, s.compacted.live, 'the claim is no longer live')
    judge(
      s,
      s.compacted.holder === s.claimed.holder,
      'the claim moved to another session at the compaction'
    )
  },
  'worktree-end'(s) {
    judge(s, s.closed, 'no end and new note within 30s of the session end')
  },
  'worktree-session': clean,
  subagent(s, a, p) {
    const at = s.at.child
    judge(s, at !== undefined, 'no subagent asked the model')
    judge(
      s,
      s.model.added(at, p.taskId) > 0,
      "the subagent's first request does not name its parent's task"
    )
    const others = [
      ownProject,
      ...agents.flatMap((b) => [b.project, ...(b.caseProjects ?? [])])
    ]
      .filter((o) => o && o !== p)
      .map((o) => o.taskId)
    judge(
      s,
      others.every((id) => s.model.added(at, id) === 0),
      "the subagent's first request names another task"
    )
  },
  'parent-claim'(s, a, p) {
    answered(s, s.at.claim, 'the claim', p, CLAIMED)
    judge(s, s.claimed?.live, 'the parent did not hold the claim')
    judge(s, s.id, 'the session id is unknown')
    judge(
      s,
      s.claimed.holder === s.id || s.claimed.holder === sessionToken(s.id),
      "the claim is not held by the parent's own session"
    )
    judge(s, s.parentWentOn, 'the parent did not go on after its subagent')
    judge(
      s,
      s.afterChild?.live && s.afterChild.holder === s.claimed.holder,
      'the parent lost its claim when the subagent ended'
    )
  },
  'subagent-session': clean,
  'edit-refused'(s) {
    judge(s, s.afterRefusal !== undefined, 'the session did not go on')
    judge(s, s.afterRefusal === s.from, 'the file changed before the claim')
    // The same edit must work once claimed, so a refusal by the agent's own
    // edit tool does not pass for the guard's.
    judge(
      s,
      s.afterClaim?.includes(s.to),
      'the same edit failed after the claim too'
    )
  },
  'edit-allowed'(s, a, p) {
    answered(s, s.at.claim, 'the claim', p, CLAIMED)
    judge(s, s.afterClaim !== undefined, 'the session did not go on')
    judge(
      s,
      s.afterClaim.includes(s.to),
      'the edit was refused after the claim'
    )
  },
  'gate-session': clean,
  beside(s, a, p) {
    answered(s, s.at.claim, "session A's claim", p, CLAIMED)
    judge(s, s.afterA?.live, 'session A did not hold the claim')
    judge(
      s,
      s.firstId && s.afterA.holder === sessionToken(s.firstId),
      "the claim is not held by session A's own session"
    )
    judge(s, s.duringB, 'session B did not run')
    judge(
      s,
      s.duringB.live && s.duringB.holder === s.afterA.holder,
      'the claim moved or ended when session B started'
    )
    judge(
      s,
      s.model.added(s.at.b, p.taskId) === 0,
      "session B was shown session A's task"
    )
  },
  resume(s, a, p) {
    answered(s, s.at.resumed, "session A's task update after B", p, UPDATED)
    judge(
      s,
      s.afterResume?.live && s.afterResume.holder === s.afterA.holder,
      'session A no longer held the claim when it went on'
    )
  },
  'two-sessions': clean,
  'auto-compact'(s, a, p) {
    answered(s, s.at.claim, 'the claim', p, CLAIMED)
    const after = s.at.afterCompact
    judge(s, after !== undefined, 'the session did not go on')
    const size = (i) => s.model.work[i].body.messages.length
    judge(s, size(after) < size(after - 1), 'OpenCode did not compact')
    judge(s, s.compacted, 'no new handoff note within 30s of the compaction')
    const note = s.compacted.handoffs.at(-1)
    judge(
      s,
      note.reason !== a.endReason,
      `the note is an end note ("${note.reason}"), not a compaction note`
    )
    judge(s, s.compacted.live, 'the claim is no longer live')
    judge(
      s,
      s.beforeCompact?.holder && s.compacted.holder === s.beforeCompact.holder,
      'the claim moved to another session at the compaction'
    )
  },
  'auto-session': clean
}

async function agentChecks(a, session, checks) {
  // The first check of an agent also waits for its install and runs its
  // session; the later ones only read what that session recorded.
  for (const [name, needs] of checks)
    await check(`${a.name} ${name}`, needs, 13 * MINUTE, async () => {
      const s = await session()
      const checks = { ...firstChecks, ...nextChecks, ...liveChecks }
      // A case with a project of its own is judged against that project.
      await (checks[name] ?? clearChecks[name] ?? sharedChecks[name])(
        s,
        a,
        s.project ?? a.project
      )
    })
}

/** Runs `fn` on the first call only; later calls share its result. */
const once = (fn) => {
  let result
  return () => (result ??= fn())
}

// ---------------------------------------------------------------- the checks

let client
let ownProject

/** The daemon an MCP program starts discards its output, so its reason for
 *  not starting shows only when it runs in the foreground. */
async function whyNoStart(home, bin) {
  const at = { home, cwd: WORK, log: 'status.log' }
  await run(bin, ['status'], at, 20_000).catch(() => {})
  await stopAll(bin)
  need(!movedOn || home !== HOME, 'the run moved on')
  const log = 'daemon-foreground.log'
  const p = child(bin, ['daemon'], { home, cwd: WORK, log })
  await within(p.done, 30_000, '').catch(() => {})
  await stopAll(bin)
  return lastLines(p.tail) || 'it said nothing'
}

async function start() {
  need(newVersion.ok, `--version: ${newVersion.text}`)
  try {
    client = await Mcp.open(HOME, NEW)
    await client.call('neurostrata_list_namespaces', {})
    // The first-start bug: the MCP program said the daemon it had just
    // started was not running, while the call worked.
    const said = fs
      .readFileSync(path.join(logs, 'mcp-client.log'), 'utf8')
      .split('\n')
      .filter((l) => !l.startsWith('{'))
      .find((l) =>
        /not running|is down|unreachable|could not (reach|connect)/i.test(l)
      )
    need(!said, `the MCP program said: ${said}`)
  } catch (e) {
    if (/its daemon exited/.test(e.message)) throw e
    const why = await whyNoStart(HOME, NEW)
    throw new Error(`${e.message}. Daemon in the foreground: ${why}`)
  }
  await daemon.adopt(HOME, NEW)
  ownProject = await makeProject(client, 'own')
  ownProject.note = marker('note')
  await client.call('neurostrata_task_update', {
    id: ownProject.taskId,
    namespace: ownProject.ns,
    note: `Smoke note ${ownProject.note}`
  })
}

let before
async function restart() {
  const projects = [ownProject, ...agents.map((a) => a.project)]
  before = []
  for (const p of projects)
    if (p?.taskId && p.factId) before.push([p, await records(HOME, p)])
  await daemon.assertSame()
  await client.close()
  await daemon.shutdown()
  need(!movedOn, 'the run moved on')
  client = await Mcp.open(HOME, NEW, MINUTE)
  await client.call('neurostrata_list_namespaces', {}, ownProject.ns)
  await daemon.adopt(HOME, NEW)
}

/** Every value `was` had, at any depth, stands unchanged in `now`; fields
 *  `now` adds are allowed. Whether the row is still live is the store's
 *  call: see `stillLive`. */
function survived(was, now) {
  return changedField(was, now) === null
}

/** The path of the first value of `was` that `now` lost or changed, or
 *  null. Added fields are allowed: a newer program may add its own. */
function changedField(was, now, at = '') {
  const show = (v) => JSON.stringify(v)?.slice(0, 80)
  if (Array.isArray(was)) {
    if (!Array.isArray(now) || now.length !== was.length)
      return `${at || '(value)'}: ${show(was)} -> ${show(now)}`
    for (let i = 0; i < was.length; i++) {
      const c = changedField(was[i], now[i], `${at}[${i}]`)
      if (c) return c
    }
    return null
  }
  if (!was || typeof was !== 'object')
    return isDeepStrictEqual(was, now)
      ? null
      : `${at || '(value)'}: ${show(was)} -> ${show(now)}`
  if (!now || typeof now !== 'object' || Array.isArray(now))
    return `${at || '(value)'}: an object became ${show(now)}`
  for (const k of Object.keys(was)) {
    const c = changedField(was[k], now[k], at ? `${at}.${k}` : k)
    if (c) return c
  }
  return null
}

/** The rule and fact still come up, by id, in NeuroStrata's own search,
 *  which leaves out retired and archived rows, and the task is still listed,
 *  which leaves out retired ones: the store itself judges that they are
 *  live. The listing keeps archived tasks, so `records` checks that flag. */
async function stillLive(mcp, p) {
  for (const [what, id, query] of [
    ['rule', p.ruleId, `Keep the word ${p.rule} in mind.`],
    ['fact', p.factId, `The linked file needs the word ${p.fact}.`]
  ]) {
    const text = await mcp.call('neurostrata_search_memory', {
      namespace: p.ns,
      query
    })
    // The row itself, by the id in its result header (src/server.rs
    // format_memory): a replacement row with the same words, or one that
    // names the original among its related rows, would hide a retired one.
    need(
      text.includes(`--- Memory ID: ${id} ---`),
      `the ${what} no longer comes up in search`
    )
  }
  const text = await mcp.call('neurostrata_task_list', { namespace: p.ns })
  let tasks
  try {
    ;({ tasks } = JSON.parse(text))
  } catch {
    throw new Error(`task_list did not return tasks: ${text.slice(0, 200)}`)
  }
  // A listed task by its own id, not one that names it in blocked_by.
  need(
    Array.isArray(tasks) && tasks.some((t) => t.id === p.taskId),
    'the task is no longer listed'
  )
}

async function kept() {
  need(before.length > 0, 'nothing was saved before the restart')
  for (const [p, was] of before) {
    const now = await records(HOME, p)
    for (const what of Object.keys(was))
      need(
        survived(was[what], now[what]),
        `the ${what} of ${p.ns} changed: ${changedField(was[what], now[what])}`
      )
    await stillLive(client, p)
  }
}

/** v1.19.1 writes storage_hygiene.buffer_pool_mb into every new config, and
 *  newer programs refuse that megabyte key on purpose. A user moves it to
 *  store.buffer_pool_bytes by hand when upgrading, so the test does the same. */
function migratePoolSetting(home) {
  const file = path.join(home, '.config/neurostrata/config.json')
  if (!fs.existsSync(file)) return
  const config = JSON.parse(fs.readFileSync(file, 'utf8'))
  const mb = config.storage_hygiene?.buffer_pool_mb
  if (mb === undefined) return
  delete config.storage_hygiene.buffer_pool_mb
  if (Number.isInteger(mb))
    config.store = { ...config.store, buffer_pool_bytes: mb * 1024 * 1024 }
  fs.writeFileSync(file, JSON.stringify(config, null, 2))
}

let upgraded

/** A project's hook and plugin files, with its own folder written as
 *  <project>, so two projects can be compared. */
function harnessFiles(projectDir, ns) {
  const found = {}
  const walk = (at) => {
    for (const e of fs.readdirSync(at, { withFileTypes: true })) {
      const full = path.join(at, e.name)
      if (e.isDirectory()) walk(full)
      else
        found[path.relative(projectDir, full)] = fs
          .readFileSync(full, 'utf8')
          .replaceAll(projectDir, '<project>')
          .replaceAll(ns, '<namespace>')
    }
  }
  for (const sub of ['.NeuroStrata/plugins', '.claude'])
    if (fs.existsSync(path.join(projectDir, sub)))
      walk(path.join(projectDir, sub))
  return found
}

/** The first line where `a` and `b` differ, shortened. */
function firstDifference(a, b) {
  const [x, y] = [a.split('\n'), b.split('\n')]
  const i = x.findIndex((line, k) => line !== y[k])
  const at = i < 0 ? x.length : i
  return `line ${at + 1}: ${JSON.stringify((x[at] ?? '').slice(0, 120))} vs ${JSON.stringify((y[at] ?? '').slice(0, 120))}`
}

/** After the new program first works in the project, its hook and plugin
 *  files are the ones it installs into a new project. */
async function upgradeHooks() {
  need(upgraded, 'the upgrade project was not made')
  const { home, p } = upgraded
  const mcp = await Mcp.open(home, NEW)
  try {
    await mcp.call('neurostrata_get_snapshot', {
      namespace: p.ns,
      project_root: p.dir
    })
    const fresh = await makeProject(mcp, 'fresh', { harness: 'claude' })
    const [now, want] = [
      harnessFiles(p.dir, p.ns),
      harnessFiles(fresh.dir, fresh.ns)
    ]
    need(Object.keys(want).length > 0, 'the new program installed no hooks')
    for (const file of new Set([...Object.keys(now), ...Object.keys(want)]))
      need(
        now[file] === want[file],
        `${file} ${
          now[file] === undefined
            ? 'is missing'
            : want[file] === undefined
              ? 'is left from the older release'
              : `differs from a new install: ${firstDifference(now[file], want[file])}`
        }`
      )
  } finally {
    await mcp.close()
  }
}

/** A real Claude Code session in the upgraded project: its claim is held by
 *  its own session, which only working hooks can tell NeuroStrata. */
async function upgradeSession() {
  need(upgraded, 'the upgrade project was not made')
  const { home, p } = upgraded
  const s = {}
  const mcp = await Mcp.open(home, NEW)
  const saved = HOME
  HOME = home
  try {
    const turns = [
      claimTurn(claude, p),
      async () => {
        s.claimed = await readTask(mcp, home, p)
        return { say: 'Done.' }
      }
    ]
    const session = await runSession(claude, p, turns, false, '-upgraded', {
      late: true
    })
    clean(session)
    need(s.claimed?.live, 'the task was not claimed')
    need(
      s.claimed.holder === sessionToken(session.id),
      "the claim is not held by the session's own id"
    )
  } finally {
    HOME = saved
    await mcp.close()
  }
}

async function upgrade() {
  need(oldVersion.ok, `the older release's --version: ${oldVersion.text}`)
  // Without both versions the release order is not known.
  need(newVersion.ok, `--version: ${newVersion.text}`)
  const home = makeHome('upgrade-home')
  let mcp = await Mcp.open(home, OLD)
  await daemon.adopt(home, OLD)
  diagnose = { home, bin: OLD }
  // The older release installs its Claude Code hooks into this project.
  const p = await makeProject(mcp, 'upgrade', { harness: 'claude' })
  upgraded = { home, p }
  p.note = marker('note')
  await mcp.call('neurostrata_task_update', {
    id: p.taskId,
    namespace: p.ns,
    note: `Smoke note ${p.note}`
  })
  const was = await records(home, p)
  await mcp.close()
  await daemon.shutdown()
  migratePoolSetting(home)
  diagnose = { home, bin: NEW }
  mcp = await Mcp.open(home, NEW)
  await daemon.adopt(home, NEW)
  // Read the rows before the tool reads below, which count as accesses.
  const now = await records(home, p)
  for (const what of Object.keys(was))
    need(
      survived(was[what], now[what]),
      `the ${what} changed: ${changedField(was[what], now[what])}`
    )
  await stillLive(mcp, p)
  await mcp.call(
    'neurostrata_get_memory',
    { id: p.ruleId, namespace: p.ns },
    p.rule
  )
  await mcp.call(
    'neurostrata_get_memory',
    { id: p.factId, namespace: p.ns },
    p.fact
  )
  await mcp.close()
}

const agents = [claude, codex, opencode, opencodeCode].filter(
  (a) => !options.skip.has(a.name) && !options.skip.has(a.sameInstallAs?.name)
)
for (const a of agents)
  a.installed = a.sameInstallAs?.installed ?? Promise.withResolvers()

async function versionOf(bin) {
  const { code, tail } = await run(bin, ['--version'], {
    home: HOME,
    cwd: WORK,
    log: 'version.log'
  }).catch((e) => ({ code: e.message, tail: '' }))
  const text = tail.trim()
  return code === 0 && /\d+\.\d+/.test(text)
    ? { ok: true, text }
    : { ok: false, text: `exited ${code}: ${lastLines(tail)}` }
}

/** With --logs, copies the logs out, and only them: the programs, stores and
 *  installs stay behind and go unless --keep. Returns where the logs are. */
function saveLogs() {
  if (!options.logsTo) return root
  const kept = path.join(options.logsTo, path.basename(root))
  try {
    fs.cpSync(logs, kept, { recursive: true })
  } catch (e) {
    console.log(`could not copy the logs to ${kept}: ${e.message}`)
    return root
  }
  if (!options.keep) fs.rmSync(root, { recursive: true, force: true })
  return kept
}

let failing = false
process.on('uncaughtException', async (e) => {
  if (failing) return
  failing = true
  try {
    console.log(`the script failed: ${e.stack}`)
    await stopAll().catch(() => {})
    console.log(`logs are in ${saveLogs()}`)
  } finally {
    process.exit(1)
  }
})

let stopping = false
for (const signal of ['SIGINT', 'SIGTERM'])
  process.on(signal, async () => {
    if (stopping) return
    stopping = true
    await stopAll()
    console.log(`stopped by ${signal}; logs are in ${saveLogs()}`)
    process.exit(1)
  })
process.on('exit', () => {
  for (const p of children) killGroup(p, 'SIGKILL')
  for (const pid of ownProcesses())
    try {
      process.kill(pid, 'SIGKILL')
    } catch {
      // Already gone.
    }
})

const newVersion = await versionOf(NEW)
const oldVersion = await versionOf(OLD)
// `upgrade` reads what the older release wrote: a newer --old-binary would
// test a downgrade. Equal versions (a nightly and its release) are allowed.
const semver = (v) => {
  // Only the program's own line, "neurostrata-mcp x.y.z[-pre]".
  const m =
    /^neurostrata-mcp (0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-((?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?\s*$/m.exec(
      v.text
    )
  return m && { core: m.slice(1, 4).map(BigInt), pre: m[4] }
}
/** Below 0 when a is older than b, by SemVer precedence. */
const compareVersions = (a, b) => {
  for (let i = 0; i < 3; i++)
    if (a.core[i] !== b.core[i]) return a.core[i] < b.core[i] ? -1 : 1
  if (!a.pre || !b.pre) return (a.pre ? -1 : 0) - (b.pre ? -1 : 0)
  const [x, y] = [a.pre.split('.'), b.pre.split('.')]
  for (let i = 0; i < Math.max(x.length, y.length); i++) {
    if (x[i] === undefined) return -1
    if (y[i] === undefined) return 1
    const [nx, ny] = [/^\d+$/.test(x[i]), /^\d+$/.test(y[i])]
    if (nx && ny && BigInt(x[i]) !== BigInt(y[i]))
      return BigInt(x[i]) < BigInt(y[i]) ? -1 : 1
    if (nx !== ny) return nx ? -1 : 1
    if (x[i] !== y[i]) return x[i] < y[i] ? -1 : 1
  }
  return 0
}
const [nv, ov] = [semver(newVersion), semver(oldVersion)]
if (
  newVersion.ok &&
  oldVersion.ok &&
  (!nv || !ov) &&
  !options.skip.has('upgrade')
) {
  fs.rmSync(root, { recursive: true, force: true })
  refuse(
    `cannot tell which release is older: "${newVersion.text}", "${oldVersion.text}"`
  )
}
if (
  newVersion.ok &&
  oldVersion.ok &&
  nv &&
  ov &&
  !options.skip.has('upgrade')
) {
  if (compareVersions(ov, nv) > 0) {
    fs.rmSync(root, { recursive: true, force: true })
    refuse(
      `--old-binary (${oldVersion.text}) is newer than --binary (${newVersion.text})`
    )
  }
}
console.log(`testing  ${newVersion.text}  sha256 ${options.binary.digest}`)
console.log(`older    ${oldVersion.text}  sha256 ${options.old.digest}`)
if (agents.length)
  console.log(`agents   ${agents.map((a) => a.pkg).join('  ')}`)

const installing = install(agents)

await check('start', [], 15 * MINUTE, start)
for (const a of [claude, codex, opencode, opencodeCode]) {
  a.first = once(() => firstSession(a))
  const id = `${a.name} claim`
  await agentChecks(a, a.first, [
    ['rules', ['start']],
    ...(a.edits
      ? [
          ['claim', ['start']],
          ['file-memory', [id]]
        ]
      : [
          ['file-memory', ['start']],
          ['claim', ['start']]
        ]),
    ['compact', [id]],
    ['after-compact', [`${a.name} compact`]],
    ['end', [id]],
    ['session', ['start']]
  ])
}
await check('restart', ['start'], 7 * MINUTE, restart)
await check('kept', ['restart'], MINUTE, kept)
for (const a of [claude, codex, opencode, opencodeCode])
  await agentChecks(
    a,
    once(() => nextSession(a)),
    [
      ['next', ['kept', `${a.name} end`]],
      ['corrected-rule', ['kept']],
      ['next-session', ['kept']]
    ]
  )
for (const a of [claude, codex, opencode, opencodeCode])
  await agentChecks(
    a,
    once(() => liveSession(a)),
    [
      ['cold-start', ['kept']],
      ['mid-rule', ['kept']],
      ['across-restart', ['kept']],
      ['live-session', ['kept']]
    ]
  )
if (agents.includes(claude))
  await agentChecks(
    claude,
    once(() => clearSession(claude)),
    [
      ['clear', ['kept']],
      ['after-clear', ['claude clear']],
      ['clear-session', ['kept']]
    ]
  )
for (const a of [claude, opencode])
  await agentChecks(
    a,
    once(() => worktreeSession(a)),
    [
      ['worktree-compact', ['kept']],
      ['worktree-end', [`${a.name} worktree-compact`]],
      ['worktree-session', ['kept']]
    ]
  )
for (const a of [claude, codex, opencode])
  await agentChecks(
    a,
    once(() => subagentSession(a)),
    [
      ['subagent', ['kept']],
      ['parent-claim', ['kept']],
      ['subagent-session', ['kept']]
    ]
  )
for (const a of [codex, opencode])
  await agentChecks(
    a,
    once(() => gateSession(a)),
    [
      ['edit-refused', ['kept']],
      ['edit-allowed', [`${a.name} edit-refused`]],
      ['gate-session', ['kept']]
    ]
  )
await agentChecks(
  opencode,
  once(() => twoSessions(opencode)),
  [
    ['beside', ['kept']],
    ['resume', ['opencode beside']],
    ['two-sessions', ['kept']]
  ]
)
await agentChecks(
  opencode,
  once(() => autoCompactSession(opencode)),
  [
    ['auto-compact', ['kept']],
    ['auto-session', ['kept']]
  ]
)

// `upgrade` stands alone: it runs whatever happened before, on its own clock.
if (daemon.expected) {
  client?.process.stdin.end()
  await daemon.shutdown().catch(() => {})
}
daemon.expected = null
movedOn = true
// A check that ran out of time may have left an agent running; nothing it
// starts may reach the fixed port while `upgrade` runs.
await stopAll()
await check('upgrade', [], 10 * MINUTE, upgrade, { ownClock: true })
await check('upgrade-hooks', ['upgrade'], 2 * MINUTE, upgradeHooks, {
  ownClock: true
})
if (agents.includes(claude))
  await check(
    'claude upgraded-session',
    ['upgrade-hooks'],
    5 * MINUTE,
    upgradeSession,
    { ownClock: true }
  )
if (daemon.expected) await daemon.shutdown().catch(() => {})
// Each daemon the run started must stop the way a user stops it.
await check(
  'stop',
  [],
  MINUTE,
  async () => {
    need(
      !daemon.stops.includes('pending'),
      'a shutdown was still running when the run ended'
    )
    const failed = daemon.stops.filter(Boolean)
    need(daemon.stops.length > 0, 'no daemon was ever stopped')
    need(!failed.length, `a daemon did not stop: ${failed[0]}`)
  },
  { ownClock: true }
)

await Promise.race([installing, sleep(1000)])
await stopAll()
const count = (r) => [...results.values()].filter((x) => x === r).length
console.log(
  `${count('PASS')} passed, ${count('FAIL')} failed, ${count('SKIP')} skipped in ${Math.round((Date.now() - began) / 1000)}s`
)
if (count('FAIL') > 0 || options.keep) console.log(`logs are in ${saveLogs()}`)
else fs.rmSync(root, { recursive: true, force: true })
process.exit(count('FAIL') > 0 ? 1 : 0)
