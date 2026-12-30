#!/usr/bin/env node
// Smoke test of a built neurostrata-mcp: starts it the way an agent does and
// runs real Claude Code, Codex, OpenCode and Copilot CLI sessions against a
// scripted model.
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
import { Model } from './smoke-model.mjs'
import { CaptureLog } from './smoke-capture.mjs'
import { codexTrust } from './smoke-codex-trust.mjs'
import { RunManifest, markerKind, scenarioKey } from './smoke-manifest.mjs'

const USAGE = `usage: node scripts/smoke-test.mjs --binary PATH --old-binary PATH
           [--model-cache DIR] [--skip NAME[,NAME]] [--keep] [--logs DIR]
           [--ask-codex-trust]
  --skip takes claude, codex, opencode, copilot, handoff, upgrade`
const DAEMON_PORT = 34343 // fixed in src/daemon.rs
const LOCK_PORT = 34344
const SKIPS = ['claude', 'codex', 'opencode', 'copilot', 'handoff', 'upgrade']
// Checks that claim a task, compact or read handoff notes.
const HANDOFF_CHECKS = [
  'claim',
  'compact',
  'after-compact',
  'end',
  'next',
  'cold-start-note',
  'resume-note',
  'resume-note-both',
  'clear',
  'after-clear',
  'worktree-compact',
  'worktree-end',
  'subagent',
  'parent-claim',
  'subagent-rule',
  'subagent-rule-both',
  'beside',
  'resume',
  'auto-compact',
  'edit-allowed',
  'upgraded-session',
  'upgrade-open',
  'upgrade-open-rules',
  'upgrade-new',
  'upgrade-new-rules',
  'upgrade-lines',
  'upgrade-restart',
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

const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const marker = (prefix) => {
  const value = prefix + randomBytes(6).toString('hex')
  const kind = markerKind(value)
  if (kind) manifest.marker(kind, value)
  return value
}
const ruleText = (word) => `Keep the word ${word} in mind.`
const steadyText = (word) => `The word at the door is ${word}.`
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
        logs: { type: 'string' },
        'ask-codex-trust': { type: 'boolean', default: false }
      }
    }).values
  } catch (e) {
    refuse(`${e.message}\n${USAGE}`)
  }
  if (!v.binary || !v['old-binary'])
    refuse(`--binary and --old-binary are both required\n${USAGE}`)
  const askTrust = v['ask-codex-trust']
  if (askTrust && !(process.stdin.isTTY && process.stdout.isTTY))
    refuse('--ask-codex-trust needs a person at a terminal (podman run -it)')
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
  const trust = codexTrust({ contained, askTrust })
  const skipWhy = new Map()
  if (trust.skip && !skip.has('codex')) {
    skip.add('codex')
    skipWhy.set('codex', trust.skip)
  }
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
  return {
    ...{ binary, old, cache, skip, skipWhy, keep: v.keep, logsTo, askTrust },
    codexTrustArgs: trust.args
  }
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
// For scripts/harness-pages.mjs: what ran, and every request, call and event.
const capture = new CaptureLog(logs)
const manifest = new RunManifest(logs)
const finish = (state) =>
  manifest.end(state, {
    captureIncomplete: capture.incomplete,
    captureLines: capture.lines
  })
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

/** Time a person spent at --ask-codex-trust: no limit of this script counts
 *  it. */
const person = {
  spent: 0,
  since: undefined,
  time: () =>
    person.spent + (person.since === undefined ? 0 : Date.now() - person.since)
}

/** `within`, leaving out the time of `person`. */
async function withinOwnTime(promise, ms, why) {
  const [from, waited] = [Date.now(), person.time()]
  let timer
  const over = new Promise((_, bad) => {
    const look = () => {
      const left = ms + person.time() - waited - (Date.now() - from)
      if (left <= 0) bad(new Error(why))
      else timer = setTimeout(look, left)
    }
    look()
  })
  try {
    return await Promise.race([promise, over])
  } finally {
    clearTimeout(timer)
  }
}

function report(name, result, seconds, why) {
  results.set(name, result)
  const time = seconds === undefined ? '' : ` (${seconds.toFixed(1)}s)`
  console.log(`${result} ${name}${time}${why ? `: ${why}` : ''}`)
}

/** Runs one check and prints its line. `needs` names checks that must have
 *  passed; without them the check counts as failed, never as passed. `moot`
 *  says why there is nothing to check. */
async function check(name, needs, limit, fn, { ownClock = false, moot } = {}) {
  const [agent, part = ''] = name.split(' ')
  if (
    options.skip.has(agent) ||
    // `opencode-code` runs the same program as `opencode`.
    options.skip.has(agent.split('-')[0]) ||
    (options.skip.has('handoff') &&
      (HANDOFF_CHECKS.includes(part) || name === 'codex file-memory')) ||
    // These sessions need the older release.
    (options.skip.has('upgrade') && /^upgrade/.test(part))
  )
    return report(name, 'SKIP', undefined, options.skipWhy.get(agent))
  if (moot) return report(name, 'SKIP', undefined, moot)
  const missing = needs.find((n) => results.get(n) !== 'PASS')
  if (missing)
    return report(name, 'FAIL', undefined, `not run: ${missing} failed`)
  const left = ownClock
    ? limit
    : Math.min(limit, mainDeadline + person.time() - Date.now())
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
    await withinOwnTime(
      fn(),
      left,
      `no result within ${Math.round(left / 1000)}s`
    )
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
  p.ruleId = await saveMemory(mcp, p, 'rule', ruleText(p.rule), {
    metadata: { pinned: true }
  })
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

// ------------------------------------------------------------ agent programs
//
// `setup` writes only what a user adds by hand: the model's address, the MCP
// server, trust and permissions, in the user-level config files, which
// NeuroStrata's installer does not write (it writes the project's own). Hooks and plugins come from NeuroStrata's own
// installer, so a broken installer fails the checks. `drive` runs one session;
// with `whole` it is compacted halfway, inside the running program.

/** The program the agents' MCP server entry names. */
let agentBin = NEW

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
    const server = { type: 'stdio', command: agentBin, args: [] }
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
        ...['--allowedTools', 'Read,Agent,mcp__neurostrata'],
        ...(session.resume ? ['--resume', session.resume.id] : [])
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

const codex = {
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
    fs.mkdirSync(path.join(HOME, '.codex'), { recursive: true })
    const file = path.join(HOME, '.codex/config.toml')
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
command = ${s(agentBin)}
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
        HOME,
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
              command: [agentBin],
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

const copilot = {
  name: 'copilot',
  title: 'Copilot CLI',
  pkg: '@github/copilot@1.0.129',
  harness: 'github-cli',
  // Its postToolUse hook runs after every tool, neurostrata_task_list too.
  hookOnList: true,
  // NeuroStrata has no hook that tells it Copilot's own session, so the
  // checks on claims and handoff notes do not apply.
  noHandoff: true,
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
    const folder = path.join(HOME, '.copilot')
    fs.mkdirSync(folder, { recursive: true })
    fs.writeFileSync(
      path.join(folder, 'mcp-config.json'),
      JSON.stringify({
        mcpServers: {
          neurostrata: {
            type: 'local',
            command: agentBin,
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
    const own = path.join(HOME, '.copilot/hooks')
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
        home: HOME,
        cwd: p.dir,
        log: 'copilot.log',
        // Offline: no sign-in and no GitHub service, only this model.
        env: {
          COPILOT_OFFLINE: 'true',
          COPILOT_PROVIDER_BASE_URL: `${model.url}/v1`,
          COPILOT_MODEL: 'smoke-model'
        }
      }
    )
    session.process = c
    c.stdin.end()
    const code = await within(c.done, 2 * MINUTE, 'it did not finish its turn')
    need(code === 0, `it exited ${code}: ${lastLines(c.tail)}`)
  }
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
  const key = scenarioKey((a.sameInstallAs ?? a).name, !!a.sameInstallAs, label)
  const model = await Model.start(`${a.name}${label}`, turns, {
    logDir: logs,
    capture
  })
  model.scenario = key
  // OpenCode compacts inside one session: a shorter history shows it.
  // Not in a subagent session: a child's shorter history is no compaction.
  model.infersCompaction =
    (a.sameInstallAs ?? a).name === 'opencode' && label !== '-child'
  more.onModel?.(model)
  const session = { model, at: {}, id: undefined, ids: [], trouble: null }
  Object.assign(session, more)
  let endSeen = false
  session.sawEnd = async () => {
    const ended = (await readTask(client, HOME, p)).ended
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
    harness: a.harness ?? (a.sameInstallAs ?? a).name,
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
  if (options.skip.has('handoff') || a.noHandoff) {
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
  const content = ruleText(word)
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

/** Why `word` did not first come with work request `at`. */
const lateBy = (s, word, at) => {
  const first = firstAt(s, word)
  return first < 0
    ? 'the corrected rule reached no request'
    : `the corrected rule came first with request ${first}, not ${at}`
}

/** Fails when a hook or plugin still puts `word` in any request from work
 *  request `from` on. */
function noOldText(s, from, word) {
  const at = s.model.work.findIndex(
    (_, i) => i >= from && s.model.added(i, word) > 0
  )
  judge(s, at < 0, `request ${at} still held the old rule`)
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
  // A second rule that stays as it is, to see each rule sent, not only the
  // corrected one.
  const steady = marker('rule')
  await saveMemory(client, p, 'rule', steadyText(steady), {
    metadata: { pinned: true }
  })
  const waiting = (await readTask(client, HOME, p)).handoffs.at(-1)
  await client.close()
  await daemon.shutdown()
  const s = { at: {}, steady, waiting }
  const list = () => a.memory('task_list', { namespace: p.ns })
  let live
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
      live?.note('daemon-restart', 'observed')
      return list()
    },
    // Two more calls after it, so a rule sent on every hook shows.
    () => a.look(p, p.plain),
    () => a.look(p, p.plain),
    { say: 'Done.' }
  ]
  try {
    return Object.assign(
      await runSession(a, p, turns, false, '-live', {
        onModel: (m) => (live = m)
      }),
      s
    )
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
    for (const text of [ruleText(p.rule), steadyText(s.steady)])
      judge(
        s,
        s.model.added(0, text) === 1,
        `the first request held "${text}" ${s.model.added(0, text)} times`
      )
    answered(s, s.at.first, 'its first NeuroStrata call', p, LISTED)
    judge(
      s,
      s.daemons === 1,
      `${s.daemons} daemons ran after the agent started one`
    )
  },
  /** The daemon answers late here, and the handoff note must not be lost for
   *  it. The agent's first session left the note. */
  'cold-start-note'(s) {
    judge(s, s.model.work.length > 0, 'the model was never asked')
    judge(s, s.waiting, 'no handoff note was waiting')
    const heads = s.model.added(0, noteHead(s.waiting))
    judge(
      s,
      heads === 1 && s.model.addedTogether(0, s.waiting.text.trim()),
      heads === 0
        ? late(s, noteHead(s.waiting), 'the waiting handoff note')
        : `the first request held the waiting handoff note ${heads} times, or not whole`
    )
  },
  'mid-rule'(s, a, p) {
    const at = s.at.ruleChanged
    judge(s, at !== undefined, 'the session did not reach the correction')
    // The next request is the first one a hook or plugin can add to.
    judge(s, s.model.work[at + 1], 'no request followed the correction')
    judge(s, firstAt(s, p.liveRule) === at + 1, lateBy(s, p.liveRule, at + 1))
    if (a.wholeList) noOldText(s, at + 1, p.rule)
  },
  'restart-once'(s, a, p) {
    const at = s.at.restart
    judge(s, at !== undefined, 'the session did not reach the restart')
    judge(s, s.model.work[at + 3], 'the session ended too soon after it')
    for (const word of [p.liveRule, s.steady]) {
      // Whole requests are counted: Copilot CLI puts a hook's text into the
      // tool's reply, and no reply in this session names a rule itself.
      const n = [0, 1, 2, 3].map(
        (i) => JSON.stringify(s.model.work[at + i].body).split(word).length - 1
      )
      // The hooks' texts stay in the conversation, so one more copy stands
      // there once a hook ran. The call right after the restart runs none in
      // Claude Code, whose hooks leave out neurostrata_task_list.
      const want = a.wholeList
        ? [1, 1, 1, 1]
        : a.hookOnList
          ? [1, 2, 2, 2]
          : [1, 1, 2, 2]
      judge(
        s,
        n.join() === want.join(),
        `the rule with ${word} stood ${n.join(', ')} times in the requests from the restart on, not ${want.join(', ')}`
      )
    }
  },
  'across-restart'(s, a, p) {
    answered(s, s.at.restart, 'its call after the daemon restarted', p, LISTED)
  },
  'live-session': clean
}

/** Sets the project up for Claude Code too, whose hooks Copilot CLI also
 *  runs. */
async function addClaudeHooks(p) {
  // The folder tells NeuroStrata that Claude Code is used here.
  fs.mkdirSync(path.join(p.dir, '.claude'), { recursive: true })
  await client.call('neurostrata_get_snapshot', {
    namespace: p.ns,
    project_root: p.dir
  })
  need(
    fs.existsSync(path.join(p.dir, '.claude/settings.local.json')),
    'no Claude Code hooks were installed'
  )
}

/** Copilot CLI only: it also reads a project's .claude settings, so a
 *  project set up for both agents runs NeuroStrata's hooks of both. */
async function besideClaudeSession(a) {
  const p = await caseProject(a, 'both')
  await addClaudeHooks(p)
  const turns = [
    () => a.look(p, p.plain),
    () => a.look(p, p.linked),
    { say: 'Done.' }
  ]
  return Object.assign(await runSession(a, p, turns, false, '-both'), {
    project: p
  })
}

const bothChecks = {
  'beside-claude'(s, a, p) {
    judge(s, s.model.work[2], 'the session ended too soon')
    // Copilot CLI's own hooks add no memory tied to a file, so this fact
    // tells that Claude Code's hooks ran.
    judge(
      s,
      s.model.added(2, p.fact) > 0,
      "the linked file's fact did not come: Claude Code's hooks did not run"
    )
    s.model.work.forEach((_, i) => {
      const n = s.model.added(i, p.rule)
      judge(s, n === 1, `request ${i} held the rule ${n} times`)
    })
  },
  'both-session': clean
}

/** A rule of about 12,000 bytes, longer than the 10,240 characters that
 *  Copilot CLI passes on from the hooks of one tool call. */
const longRule = (word, size = 12_000) => {
  const pieces = Array.from({ length: size / 8 }, (_, i) =>
    String(i).padStart(7, '0')
  )
  return `Long rule ${word} starts.${pieces.join(' ')} Long rule ${word} ends.`
}

/** Copilot CLI only: a long rule that is there when the session starts, and
 *  one that comes during a session, which is then resumed. */
async function longRuleSessions(a, beside) {
  const label = beside ? 'long-both' : 'long'
  const pin = async (p) => {
    const word = marker('rule')
    const id = await saveMemory(client, p, 'rule', longRule(word), {
      metadata: { pinned: true }
    })
    return { word, id }
  }
  const project = async (name) => {
    const p = await caseProject(a, name)
    if (beside) await addClaudeHooks(p)
    return p
  }
  const early = await project(label)
  const known = await pin(early)
  const looks = (p) => [() => a.look(p, p.plain), () => a.look(p, p.plain)]
  const done = { say: 'Done.' }
  const started = await runSession(
    ...[a, early, [...looks(early), done], false, `-${label}`]
  )
  const p = await project(`${label}-later`)
  let added
  const later = await runSession(
    a,
    p,
    [
      async () => {
        added = await pin(p)
        return a.look(p, p.plain)
      },
      ...looks(p),
      done
    ],
    false,
    `-${label}-later`
  )
  const resumed = await runSession(
    ...[a, p, [...looks(p), done], false, `-${label}-resumed`],
    { resume: { id: later.id } }
  )
  const all = { project: p, started, later, known, added, beside }
  return Object.assign(resumed, all)
}

/** With Claude Code's hooks beside ours, a start may show a rule twice. */
const heldRight = (n, beside) => (beside ? n > 0 : n === 1)

/** Copilot CLI only: more rule text at a session start than any one rule. */
async function manyLongRules(a, label, sizes, beside) {
  const p = await caseProject(a, label)
  if (beside) await addClaudeHooks(p)
  const texts = []
  for (const size of sizes) {
    texts.push(longRule(marker('rule'), size))
    await saveMemory(client, p, 'rule', texts.at(-1), {
      metadata: { pinned: true }
    })
  }
  const turns = [() => a.look(p, p.plain), { say: 'Done.' }]
  const s = await runSession(a, p, turns, false, `-${label}`)
  return Object.assign(s, { project: p, texts, beside })
}

const manyChecks = {
  'long-rules-many'(s) {
    judge(s, s.model.work[1], 'the session ended too soon')
    s.model.work.forEach((_, i) =>
      s.texts.forEach((text, k) => {
        const n = s.model.added(i, text)
        judge(
          s,
          heldRight(n, s.beside),
          `request ${i} held long rule ${k} whole ${n} times`
        )
      })
    )
    clean(s)
  }
}
manyChecks['long-rules-two'] = manyChecks['long-rules-many']

/** How many lines of request `i` name the rule as not shown. */
const namings = (s, i, { id }) =>
  JSON.stringify(s.model.work[i].body)
    .split('[NeuroStrata Golden Rules Not Shown]')
    .slice(1)
    .filter((rest) => rest.split('\\n')[0].includes(id)).length

/** Fails when request `i` holds a piece of a long rule but not all of it. */
function neverCut(s, i, { word }) {
  const [starts, whole] = [`Long rule ${word} starts.`, longRule(word)]
  const [n, all] = [s.model.added(i, starts), s.model.added(i, whole)]
  judge(s, n === all, `request ${i} held a cut copy of the long rule`)
  return all
}

const longChecks = {
  'long-rule'({ started: s, known, beside }) {
    judge(s, s.model.work[2], 'the session ended too soon')
    s.model.work.forEach((_, i) => {
      const n = neverCut(s, i, known)
      judge(
        s,
        heldRight(n, beside),
        `request ${i} held the whole long rule ${n} times`
      )
    })
  },
  'long-rule-later'(resumed) {
    const { later: s, added, beside } = resumed
    judge(s, s.model.work[3], 'the session ended too soon')
    s.model.work.forEach((_, i) => {
      const n = neverCut(s, i, added)
      judge(
        s,
        i === 0 || n > 0 || s.model.added(i, added.id) > 0,
        `request ${i} neither held nor named the long rule`
      )
    })
    judge(resumed, resumed.model.work.length > 0, 'the model was never asked')
    resumed.model.work.forEach((_, i) => {
      const n = neverCut(resumed, i, added)
      judge(
        resumed,
        heldRight(n, beside),
        `resumed: request ${i} held it whole ${n} times`
      )
      // The naming lines of the first session come back with its tool replies.
      judge(
        resumed,
        i === 0 || namings(resumed, i, added) === namings(resumed, 0, added),
        `resumed: request ${i} named the rule as not shown, though it stood whole`
      )
    })
  },
  'long-session'(resumed) {
    for (const s of [resumed.started, resumed.later, resumed]) clean(s)
  }
}

/** Copilot CLI only: a Claude Code session leaves a handoff note, then a
 *  Copilot session starts, ends and is resumed. */
async function resumedWithNote(a, beside) {
  const label = beside ? 'again-both' : 'again'
  const p = await caseProject(a, label)
  await addClaudeHooks(p)
  const wrote = await runSession(
    ...[claude, p, [claimTurn(claude, p), { say: 'Done.' }], false],
    `-${label}-note`
  )
  clean(wrote)
  const note = (await readTask(client, HOME, p)).handoffs.at(-1)
  need(note, 'Claude Code left no handoff note')
  if (!beside)
    fs.rmSync(path.join(p.dir, '.claude'), { recursive: true, force: true })
  const turns = () => [() => a.look(p, p.plain), { say: 'Done.' }]
  const first = await runSession(a, p, turns(), false, `-${label}`)
  clean(first)
  const s = await runSession(a, p, turns(), false, `-${label}-resumed`, {
    resume: { id: first.id }
  })
  return Object.assign(s, { project: p, first, note, beside })
}

const againChecks = {
  'resume-note'(s, a, p) {
    for (const [name, x] of [
      ['first', s.first],
      ['resumed', s]
    ]) {
      judge(x, x.model.work.length > 0, `${name}: the model was never asked`)
      const rules = x.model.added(0, p.rule)
      judge(
        x,
        heldRight(rules, s.beside),
        `${name}: the rule stood ${rules} times`
      )
      // The start text is a message of its own, the tool replies are others.
      const body = x.model.work[0].body
      const said = body.messages.filter((m) => m.role === 'user')
      const frames = JSON.stringify(said).split('[NeuroStrata Active Context]')
      judge(
        x,
        frames.length === 2,
        `${name}: the context frame stood ${frames.length - 1} times`
      )
      const notes = x.model.added(0, noteHead(s.note))
      judge(
        x,
        notes === 1 && x.model.addedTogether(0, s.note.text.trim()),
        `${name}: the handoff note stood ${notes} times, or not whole`
      )
    }
  }
}
againChecks['resume-note-both'] = againChecks['resume-note']

/** The line a plugin that shows the whole list puts above rules it holds
 *  from before the daemon went away (plugins/core/index.ts). */
const FAILED_WORDS = 'Golden Rules could not be loaded'
const STALE_LINE =
  'NeuroStrata is not answering; these rules may be out of date.'

/** The daemon stops during a session, stays away for two model calls and
 *  comes back. */
async function outageSession(a) {
  const p = await caseProject(a, 'down')
  const s = { at: {}, project: p }
  const turns = [
    () => a.look(p, p.plain),
    async (index) => {
      s.at.down = index
      await client.close()
      await daemon.shutdown()
      return a.look(p, p.plain)
    },
    async () => {
      s.stayedDown = daemonsOf(NEW).length === 0
      return a.look(p, p.plain)
    },
    async (index) => {
      s.at.back = index
      s.stayedDown &&= daemonsOf(NEW).length === 0
      client = await Mcp.open(HOME, NEW, MINUTE)
      await client.call('neurostrata_list_namespaces', {}, ownProject.ns)
      await daemon.adopt(HOME, NEW)
      return a.look(p, p.plain)
    },
    { say: 'Done.' }
  ]
  try {
    return Object.assign(await runSession(a, p, turns, false, '-down'), s)
  } finally {
    if (!daemon.expected) {
      client = await Mcp.open(HOME, NEW, MINUTE)
      await client.call('neurostrata_list_namespaces', {}, ownProject.ns)
      await daemon.adopt(HOME, NEW)
    }
  }
}

const outageChecks = {
  'daemon-down'(s, a, p) {
    const { down, back } = s.at
    judge(s, back !== undefined, 'the session did not go on')
    judge(s, s.stayedDown, 'something started a daemon during the outage')
    judge(s, s.model.work[back + 1], 'no request followed the outage')
    for (let i = 0; i <= back + 1; i++) {
      // A hook's text stays in the conversation, and the new daemon has no
      // record of it: the first hook after the outage adds one more copy.
      const copies = !a.wholeList && i > back ? 2 : 1
      const rules = s.model.added(i, p.rule)
      judge(
        s,
        rules === copies,
        `request ${i} held the rule ${rules} times, not ${copies}`
      )
      const lines = s.model.added(i, STALE_LINE)
      const want = a.wholeList && i > down && i <= back ? 1 : 0
      judge(
        s,
        lines === want,
        `request ${i} held the not-answering line ${lines} times, not ${want}`
      )
      judge(
        s,
        s.model.added(i, FAILED_WORDS) === 0,
        `request ${i} said "${FAILED_WORDS}"`
      )
    }
  },
  'down-session': clean
}

/** The project of `daemon-down`, for the cases after it: a person asked to
 *  trust Codex's hooks answers once per project. */
const downProject = async (a) =>
  a.caseProjects?.find((p) => p.ns === `smoke-${a.name}-down`) ??
  caseProject(a, 'down')

/** How long one file read may take while the daemon takes calls and never
 *  answers: the shortest time limit an agent sets for one hook (Copilot CLI). */
const FROZEN_STEP_LIMIT = 30_000

/** The daemon freezes during a session: its port still takes connections and
 *  nothing answers. Two file reads later it goes on. */
async function frozenSession(a) {
  const p = await downProject(a)
  const s = { at: {}, asked: [], answered: [], project: p }
  let frozen = []
  const signal = (name) => frozen.forEach((pid) => process.kill(pid, name))
  const stopped = (pid) =>
    /^State:\s+T/m.test(fs.readFileSync(`/proc/${pid}/status`, 'utf8'))
  /** A file read, with the time its request came and the time it was
   *  answered. */
  const look = (before) => async (index) => {
    s.asked[index] = Date.now()
    await before?.(index)
    const call = a.look(p, p.plain)
    s.answered[index] = Date.now()
    return call
  }
  const turns = [
    look(),
    look(async (index) => {
      s.at.frozen = index
      frozen = daemonsOf(NEW)
      s.frozenDaemons = frozen.length
      signal('SIGSTOP')
      await sleep(100)
      s.stopped = frozen.map(stopped)
    }),
    look(),
    look((index) => {
      s.at.back = index
      s.stopped.push(...frozen.map(stopped))
      signal('SIGCONT')
      frozen = []
    }),
    { say: 'Done.' }
  ]
  try {
    const session = await runSession(a, p, turns, false, '-frozen')
    return Object.assign(session, s, { ended: Date.now() })
  } finally {
    signal('SIGCONT')
  }
}

const frozenChecks = {
  'daemon-frozen'(s, a, p) {
    const { frozen, back } = s.at
    judge(s, frozen !== undefined, 'the session did not reach the freeze')
    judge(
      s,
      s.frozenDaemons === 1 && s.stopped?.[0],
      `${s.frozenDaemons} daemons were there to freeze, or the one did not stop`
    )
    // Judged before the rest: a read that never ended is over the limit too.
    for (let i = frozen; i < (back ?? s.asked.length); i++) {
      const next = s.asked[i + 1]
      const took = (next ?? s.ended) - s.answered[i]
      judge(
        s,
        next !== undefined && took <= FROZEN_STEP_LIMIT,
        `the file read of request ${i} ${next ? 'took' : 'had not ended after'} ${took} ms with a frozen daemon; the limit is ${FROZEN_STEP_LIMIT}`
      )
    }
    judge(
      s,
      s.stopped.length === 2 && s.stopped.every(Boolean),
      `not one daemon frozen from the first of these reads to the last: ${s.stopped}`
    )
    judge(s, s.model.work[back + 1], 'no request followed')
    for (let i = 0; i <= back + 1; i++) {
      const rules = s.model.added(i, p.rule)
      judge(s, rules === 1, `request ${i} held the rule ${rules} times`)
      const lines = s.model.added(i, STALE_LINE)
      const want = a.wholeList && i > frozen && i <= back ? 1 : 0
      judge(
        s,
        lines === want,
        `request ${i} held the not-answering line ${lines} times, not ${want}`
      )
      judge(
        s,
        s.model.added(i, FAILED_WORDS) === 0,
        `request ${i} said "${FAILED_WORDS}"`
      )
    }
  },
  'frozen-session': clean
}

/** A session gets its rules and a correction of one, and ends. The agent's
 *  own resume option goes on with it in a new process. */
async function resumedSession(a) {
  const p = await downProject(a)
  const steady = marker('rule')
  await saveMemory(client, p, 'rule', steadyText(steady), {
    metadata: { pinned: true }
  })
  const word = marker('liverule')
  const first = await runSession(
    a,
    p,
    [
      () => a.look(p, p.plain),
      async () => {
        await correctRule(p, word, 'corrected before a resume')
        return a.look(p, p.plain)
      },
      { say: 'Done.' }
    ],
    false,
    '-resume'
  )
  clean(first)
  const turns = [() => a.look(p, p.plain), { say: 'Done.' }]
  const session = await runSession(a, p, turns, false, '-resumed', {
    resume: { id: first.id }
  })
  return Object.assign(session, { project: p, first, word, steady })
}

const resumeChecks = {
  'resume-rules'(s) {
    const [steady, corrected] = [steadyText(s.steady), ruleText(s.word)]
    // `mid-rule` asks for the correction in the session itself.
    judge(
      s.first,
      s.first.model.added(0, steady) > 0,
      `the first session started without "${steady}"`
    )
    judge(s, s.model.work.length > 0, 'the model was never asked')
    const asked = JSON.stringify(s.model.work[0].body).split('Please start.')
    judge(s, asked.length > 2, 'the agent did not go on with the session')
    for (const text of [steady, corrected])
      judge(
        s,
        s.model.added(0, text) > 0,
        `the first request after the resume did not hold "${text}"`
      )
  },
  'resumed-session': clean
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
    harness: a.harness ?? (a.sameInstallAs ?? a).name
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
  let model
  const plan = async ({ api, newSession, prompt }) => {
    const first = await newSession()
    s.firstId = first
    model.session = 'A'
    await prompt(first, 'Please start.')
    const second = await newSession()
    model.session = 'B'
    await prompt(second, 'Hello.')
    model.session = 'A'
    await prompt(first, 'Please go on.')
    await api('DELETE', `/session/${second}`)
    await api('DELETE', `/session/${first}`)
  }
  return Object.assign(
    await runSession(a, p, turns, false, '-two', {
      plan,
      onModel: (m) => (model = m)
    }),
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
async function subagentSession(a, beside = false) {
  const p = await caseProject(a, beside ? 'child-both' : 'child')
  if (beside) await addClaudeHooks(p)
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
  // The parent waits for its subagent in Claude Code and goes on in OpenCode;
  // the order is read from each request, not assumed.
  const next = async (index) => {
    if (fromChild(index)) {
      if (s.at.child !== undefined) {
        s.at.childAgain ??= index
        return { say: 'Looked.' }
      }
      s.at.child = index
      // The rule changes while the subagent runs: its next request is the
      // first one that can carry the new text.
      s.childRule = marker('liverule')
      s.oldRule = p.rule
      await correctRule(p, s.childRule, 'corrected while a subagent runs')
      return a.look(p, p.plain)
    }
    if (s.at.parentAfter !== undefined) {
      s.at.parentLast ??= index
      return { say: 'Done.' }
    }
    // A parent that goes on before its subagent is done waits once; its
    // request after the wait is one turn more.
    if (a.waitChild && !s.waited && s.at.childAgain === undefined) {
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
    // One more call, so a hook of the parent runs after the correction.
    s.at.parentAfter = index
    return a.look(p, p.plain)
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
    next,
    next,
    next
  ]
  const model = { work: [] }
  s.model = model
  const session = await runSession(
    a,
    p,
    turns,
    false,
    beside ? '-child-both' : '-child',
    {
      onModel: (m) => (s.model = m)
    }
  )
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
  // The parent is judged too: a subagent's hooks must not use up the rules
  // its parent is owed.
  // Claude Code's hooks run beside ours: the subagent's rules blocks still hold
  // each rule once. The task briefs quote rules too, in lines of another form.
  'subagent-rule-both'(s, a) {
    sharedChecks['subagent-rule'](s, a)
    const { child, childAgain } = s.at
    for (const [i, rule] of [
      [child, s.oldRule],
      [childAgain, s.childRule]
    ]) {
      const n = s.model.added(i, ` | ${ruleText(rule)}`)
      judge(s, n === 1, `the subagent's request ${i} held the rule ${n} times`)
    }
  },
  'subagent-rule'(s, a) {
    const { child, childAgain, parentLast } = s.at
    judge(s, child !== undefined, 'no subagent asked the model')
    judge(
      s,
      s.model.added(child, s.oldRule) > 0,
      'the subagent started without the pinned rule'
    )
    judge(s, childAgain !== undefined, 'the subagent did not go on')
    judge(
      s,
      s.model.added(childAgain, s.childRule) > 0,
      "the subagent's next request did not carry the corrected rule"
    )
    judge(s, parentLast !== undefined, 'the parent did not go on')
    judge(
      s,
      s.model.added(parentLast, s.childRule) > 0,
      'the corrected rule did not reach the parent'
    )
    // The whole list is new in every request, so the parent's first one after
    // the correction must have it. OpenCode's parent goes on while its
    // subagent runs: only a request after the subagent's is surely later.
    if (a.wholeList) {
      const from = s.at.parentAfter > childAgain ? s.at.parentAfter : parentLast
      judge(
        s,
        s.model.added(from, s.childRule) === 1,
        `the parent's request ${from} did not hold the corrected rule once`
      )
      noOldText(s, from, s.oldRule)
    }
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
      await (
        checks[name] ??
        clearChecks[name] ??
        outageChecks[name] ??
        frozenChecks[name] ??
        resumeChecks[name] ??
        bothChecks[name] ??
        manyChecks[name.replace(/-both$/, '')] ??
        longChecks[name.replace(/-both$/, '')] ??
        againChecks[name] ??
        sharedChecks[name]
      )(s, a, s.project ?? a.project)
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
    ['rule', p.ruleId, ruleText(p.rule)],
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

/** Whether a plugin bundle is one that the program under test installs: it
 *  carries them as they are. A bundle that is gone or empty is none. */
const isNewBundle = (bundle) =>
  bundle.trim() !== '' &&
  fs.readFileSync(options.binary.source).includes(bundle)

/** The program and the rules a project's plugin files and session file hold. */
function installedState(p, harness) {
  const read = (file) => {
    try {
      return fs.readFileSync(path.join(p.dir, '.NeuroStrata', file), 'utf8')
    } catch {
      return ''
    }
  }
  return {
    bundle: read(`plugins/${harness}/dist/index.js`),
    file: read('active_session.json')
  }
}

/** Puts the program under test at `bin`, the way an installer does. */
function replaceProgram(bin) {
  const next = `${bin}.new`
  fs.copyFileSync(options.binary.source, next)
  fs.chmodSync(next, 0o755)
  fs.renameSync(next, bin)
}

/** The program is replaced by a newer one while an agent session is open, as
 *  an installer does it: same path, new file, daemon restarted. A second
 *  session then starts beside the older release's plugin files, and for an
 *  agent that may keep its plugin loaded a third one after the refresh. */
async function upgradeWhileOpen(a) {
  const trouble = await a.installed.promise
  need(!trouble, trouble)
  const home = makeHome(`upgrade-open-${a.name}`)
  const bin = program(`installed-${a.name}`, options.old)
  const saved = { HOME, client, agentBin, diagnose }
  HOME = home
  agentBin = bin
  diagnose = { home, bin }
  client = await Mcp.open(home, bin)
  const late = { late: true }
  try {
    await daemon.adopt(home, bin)
    const [open, fresh] = [
      await makeProject(client, `${a.name}-open`, { harness: a.name }),
      await makeProject(client, `${a.name}-fresh`, { harness: a.name })
    ]
    // An agent's session start: the older release writes the rules to the
    // session file only when one asks for the snapshot.
    for (const p of [open, fresh])
      await client.call('neurostrata_get_snapshot', {
        namespace: p.ns,
        project_root: p.dir
      })
    /** Corrects the rule and looks, while the model is asked: a hook or
     *  plugin must bring the new text with the next request. */
    const correct = async (p, s, index) => {
      const word = marker('liverule')
      await correctRule(p, word, 'corrected after an upgrade')
      s.fixes.push({ at: index, word })
      return a.look(p, p.plain)
    }
    const claimAndCorrect = (p, s) => [
      claimTurn(a, p),
      async (index) => {
        s.at.claimed = index
        s.claimed = await readTask(client, home, p)
        s.afterClaim = installedState(p, a.name)
        return correct(p, s, index)
      },
      async () => {
        s.afterWrite = installedState(p, a.name)
        return a.look(p, p.plain)
      },
      { say: 'Done.' }
    ]
    const session = async (p, label, turns, s) =>
      Object.assign(await runSession(a, p, turns, false, label, late), s, {
        project: p
      })
    const one = { at: {}, rule: open.rule, fixes: [] }
    const opened = await session(
      open,
      '-upgrade-open',
      [
        () => a.look(open, open.plain),
        async (index) => {
          one.before = installedState(open, a.name)
          await client.close()
          await daemon.shutdown()
          replaceProgram(bin)
          migratePoolSetting(home)
          client = await Mcp.open(home, bin, MINUTE)
          await daemon.adopt(home, bin)
          one.upgraded = true
          return correct(open, one, index)
        },
        ...claimAndCorrect(open, one)
      ],
      one
    )
    need(one.upgraded, opened.trouble ?? 'no upgrade was made')
    const two = { at: {}, rule: fresh.rule, fixes: [] }
    two.before = installedState(fresh, a.name)
    const started = await session(
      fresh,
      '-upgrade-new',
      [
        () => a.look(fresh, fresh.plain),
        (index) => correct(fresh, two, index),
        ...claimAndCorrect(fresh, two)
      ],
      two
    )
    let restarted
    if (a.wholeList) {
      const words = [one.rule, ...one.fixes.map((f) => f.word)]
      restarted = await session(
        open,
        '-upgrade-restart',
        [() => a.look(open, open.plain), { say: 'Done.' }],
        { at: {}, rule: words.pop(), oldRules: words }
      )
    }
    return { opened, started, restarted }
  } finally {
    await client.close().catch(() => {})
    await daemon.shutdown().catch(() => {})
    ;({ HOME, client, agentBin, diagnose } = saved)
  }
}

/** The claim replaced the older release's plugin files, and from then on a
 *  hook brings a corrected rule. */
function pluginReplaced(s, a) {
  judge(s, s.model.work.length > 0, 'the model was never asked')
  judge(s, s.claimed?.live, 'the task was not claimed')
  judge(s, s.before.bundle, 'the older release installed no plugin')
  judge(
    s,
    s.before.file.includes(s.rule),
    'the older release wrote no rule to the session file'
  )
  judge(
    s,
    s.afterClaim.bundle !== s.before.bundle,
    "the claim left the older release's plugin in place"
  )
  judge(
    s,
    isNewBundle(s.afterClaim.bundle),
    "after the claim the plugin is not the new program's"
  )
  judge(s, s.fixes.length === 2, 'the session ended before both corrections')
  // A running OpenCode need not load the new files; its restart does.
  if (!a.wholeList) broughtFix(s, a, s.fixes.at(-1))
  clean(s)
}

/** The request after a correction holds the new text, which none did
 *  before: an older copy in the conversation cannot stand in for it. */
function broughtFix(s, a, { at, word }) {
  judge(s, s.model.work[at + 1], 'no request followed a correction')
  judge(s, firstAt(s, word) === at + 1, lateBy(s, word, at + 1))
}

/** No request went without the rules, with the older plugin, across the
 *  change of program and with the new plugin. */
function neverWithoutRules(s, a) {
  judge(
    s,
    s.model.added(0, s.rule) > 0,
    'the first request, with the older plugin, held no rule'
  )
  judge(s, s.fixes.length === 2, 'the session ended before both corrections')
  for (const fix of s.fixes) broughtFix(s, a, fix)
  const words = [s.rule, ...s.fixes.map((f) => f.word)]
  s.model.work.forEach((_, i) => {
    const current = s.fixes.filter((f) => f.at < i).length
    const n = words.map((word) => s.model.added(i, word))
    // Where hook text stays in the conversation, an earlier copy counts and
    // the older texts stay too.
    judge(
      s,
      a.wholeList
        ? n.every((k, w) => k === (w === current ? 1 : 0))
        : n[current] > 0,
      `request ${i} held the rule and its corrections ${n.join(', ')} times`
    )
  })
}

/** Whether a session file still has the rule lines older plugins read. */
const ruleLines = (file, words) =>
  /rule%5D/.test(file) || words.some((word) => file.includes(word))

/** Judges the session file of an upgraded project after a write. A plugin
 *  that hooks load anew each time is current at once, so its lines go. A
 *  program that loads it once may run the older one for days: they stay as
 *  the older release wrote them, and a correction shows after its restart. */
function rightLines(file, stay, words, when) {
  need(file, `${when} the session file is empty or gone`)
  if (stay)
    need(
      file.includes(words[0]),
      `${when} the session file lost the rule an older plugin still reads`
    )
  else
    need(
      !ruleLines(file, words),
      `${when} the session file still holds rule lines`
    )
}

const upgradeChecks = {
  'upgrade-open': ({ opened }, a) => pluginReplaced(opened, a),
  'upgrade-open-rules': ({ opened }, a) => neverWithoutRules(opened, a),
  'upgrade-new': ({ started }, a) => pluginReplaced(started, a),
  'upgrade-new-rules': ({ started }, a) => neverWithoutRules(started, a),
  'upgrade-lines'({ opened, started }, a) {
    for (const s of [opened, started]) {
      judge(s, s.before.file.includes(s.rule), 'it held no rule to begin with')
      judge(s, s.afterWrite, 'the session ended too soon')
      const words = [s.rule, ...s.fixes.map((f) => f.word)]
      rightLines(
        s.afterClaim.file,
        a.wholeList,
        words.slice(0, -1),
        'after the claim'
      )
      rightLines(s.afterWrite.file, a.wholeList, words, 'after the next write')
    }
  },
  'upgrade-restart'({ restarted: s }) {
    judge(s, s.model.work.length > 0, 'the model was never asked')
    s.model.work.forEach((_, i) => {
      const n = s.model.added(i, s.rule)
      judge(s, n === 1, `request ${i} held the current rule ${n} times`)
    })
    for (const word of s.oldRules) noOldText(s, 0, word)
    clean(s)
  }
}

/** The session file after an upgrade, for the plugins no session here runs:
 *  only the program under test reads and writes the files. */
async function upgradeFiles() {
  const home = makeHome('upgrade-files')
  const bin = program('installed-files', options.old)
  const saved = { HOME, client, diagnose }
  HOME = home
  diagnose = { home, bin }
  client = await Mcp.open(home, bin)
  try {
    await daemon.adopt(home, bin)
    const projects = []
    for (const harness of ['hermes', 'openclaw']) {
      const p = await makeProject(client, `${harness}-files`, { harness })
      await client.call('neurostrata_get_snapshot', {
        namespace: p.ns,
        project_root: p.dir
      })
      const before = installedState(p, harness)
      need(before.bundle, `the older release installed no ${harness} plugin`)
      need(
        before.file.includes(p.rule),
        `the older release wrote no rule for ${harness}`
      )
      projects.push({ p, harness, before })
    }
    await client.close()
    await daemon.shutdown()
    replaceProgram(bin)
    migratePoolSetting(home)
    client = await Mcp.open(home, bin, MINUTE)
    await daemon.adopt(home, bin)
    for (const { p, harness, before } of projects) {
      const word = marker('liverule')
      const words = [p.rule, word]
      await correctRule(p, word, 'corrected after an upgrade')
      const now = installedState(p, harness)
      need(
        now.bundle !== before.bundle,
        `the first write left the older ${harness} plugin in place`
      )
      need(
        isNewBundle(now.bundle),
        `after the first write the ${harness} plugin is not the new program's`
      )
      rightLines(now.file, true, words, `${harness}: after the first write`)
    }
  } finally {
    await client.close().catch(() => {})
    await daemon.shutdown().catch(() => {})
    ;({ HOME, client, diagnose } = saved)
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

const agents = [claude, codex, opencode, opencodeCode, copilot].filter(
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
    finish('interrupted')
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
    finish('interrupted')
    await stopAll()
    console.log(`stopped by ${signal}; logs are in ${saveLogs()}`)
    process.exit(1)
  })
process.on('exit', () => {
  if (manifest.data?.state === 'running') finish('interrupted')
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

// The scenarios the main flow below runs, for the manifest: each is one
// runSession label per harness and mode.
const HANDOFF_SCENARIOS = [
  'clear',
  'worktree',
  'child',
  'child-both',
  'gate',
  'two',
  'auto'
]
const planned = [
  ['first', [claude, codex, opencode, opencodeCode, copilot]],
  ['next', [claude, codex, opencode, opencodeCode, copilot]],
  ['live', [claude, codex, opencode, opencodeCode, copilot]],
  ['down', [claude, codex, opencode, opencodeCode, copilot]],
  ['frozen', [claude, codex, opencode, opencodeCode, copilot]],
  ['clear', [claude]],
  ['worktree', [claude, opencode]],
  ['child', [claude, codex, opencode, copilot]],
  ['child-both', [copilot]],
  ['resume', [claude, codex, copilot]],
  ['resumed', [claude, codex, copilot]],
  ['both', [copilot]],
  ...['long-many', 'long-two', 'long-many-both', 'long-two-both'].map(
    (name) => [name, [copilot]]
  ),
  ...['long', 'long-both'].flatMap((name) => [
    [name, [copilot]],
    [`${name}-later`, [copilot]],
    [`${name}-resumed`, [copilot]]
  ]),
  ...(agents.includes(claude) ? ['again', 'again-both'] : []).flatMap(
    (name) => [
      [`${name}-note`, [claude]],
      [name, [copilot]],
      [`${name}-resumed`, [copilot]]
    ]
  ),
  ['gate', [codex, opencode]],
  ['two', [opencode]],
  ['auto', [opencode]],
  ['upgraded', [claude]],
  ['upgrade-open', [claude, codex, opencode]],
  ['upgrade-new', [claude, codex, opencode]],
  ['upgrade-restart', [opencode]]
].flatMap(([scenario, list]) =>
  list
    .filter(
      (a) =>
        agents.includes(a) &&
        !(
          options.skip.has('handoff') &&
          (HANDOFF_SCENARIOS.includes(scenario) || scenario === 'upgraded')
        ) &&
        !(options.skip.has('upgrade') && scenario.startsWith('upgrade'))
    )
    .map((a) => {
      const harness = (a.sameInstallAs ?? a).name
      const key = scenarioKey(harness, !!a.sameInstallAs, `-${scenario}`)
      const mode = a.sameInstallAs ? 'code' : 'plain'
      return { key, harness, mode, scenario }
    })
)
const userName = () => {
  try {
    return os.userInfo().username
  } catch {
    return undefined
  }
}
manifest.start({
  newVersion,
  oldVersion,
  harnesses: agents.map((a) => ({
    name: (a.sameInstallAs ?? a).name,
    package: a.pkg.slice(0, a.pkg.lastIndexOf('@')),
    version: a.pkg.slice(a.pkg.lastIndexOf('@') + 1),
    mode: a.sameInstallAs ? 'code' : 'plain'
  })),
  planned,
  privateNames: [userName(), path.basename(os.homedir()), path.basename(root)],
  options: { skip: [...options.skip].sort() }
})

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
copilot.first = once(() => firstSession(copilot))
await agentChecks(copilot, copilot.first, [
  ['rules', ['start']],
  ['session', ['start']]
])
await check('restart', ['start'], 7 * MINUTE, restart)
await check('kept', ['restart'], MINUTE, kept)
await agentChecks(
  copilot,
  once(() => nextSession(copilot)),
  [
    ['corrected-rule', ['kept']],
    ['next-session', ['kept']]
  ]
)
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
for (const a of [claude, codex, opencode, opencodeCode, copilot])
  await agentChecks(
    a,
    once(() => liveSession(a)),
    [
      ['cold-start', ['kept']],
      ...(a.noHandoff ? [] : [['cold-start-note', ['kept']]]),
      ['mid-rule', ['kept']],
      ['restart-once', ['kept']],
      ['across-restart', ['kept']],
      ['live-session', ['kept']]
    ]
  )
for (const a of [claude, codex, opencode, opencodeCode, copilot])
  await agentChecks(
    a,
    once(() => outageSession(a)),
    [
      ['daemon-down', ['kept']],
      ['down-session', ['kept']]
    ]
  )
for (const a of [claude, codex, opencode, opencodeCode, copilot])
  await agentChecks(
    a,
    once(() => frozenSession(a)),
    [
      ['daemon-frozen', ['kept']],
      ['frozen-session', ['kept']]
    ]
  )
for (const a of [claude, codex, copilot])
  await agentChecks(
    a,
    once(() => resumedSession(a)),
    [
      ['resume-rules', ['kept']],
      ['resumed-session', ['kept']]
    ]
  )
await agentChecks(
  copilot,
  once(() => besideClaudeSession(copilot)),
  [
    ['beside-claude', ['kept']],
    ['both-session', ['kept']]
  ]
)
for (const beside of [false, true]) {
  const end = beside ? '-both' : ''
  for (const [name, sizes] of [
    ['many', [39_840, 8_960, 8_960, 8_960, 8_960]],
    ['two', [30_000, 15_000]]
  ])
    await agentChecks(
      copilot,
      once(() => manyLongRules(copilot, `long-${name}${end}`, sizes, beside)),
      [[`long-rules-${name}${end}`, ['kept']]]
    )
  await agentChecks(
    copilot,
    once(() => longRuleSessions(copilot, beside)),
    [
      [`long-rule${end}`, ['kept']],
      [`long-rule-later${end}`, ['kept']],
      [`long-session${end}`, ['kept']]
    ]
  )
  // Claude Code writes the note these need.
  if (agents.includes(claude))
    await agentChecks(
      copilot,
      once(() => resumedWithNote(copilot, beside)),
      [[`resume-note${end}`, ['kept']]]
    )
}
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
for (const a of [claude, codex, opencode, copilot])
  await agentChecks(
    a,
    once(() => subagentSession(a)),
    [
      ...(a.noHandoff ? [] : [['subagent', ['kept']]]),
      ['subagent-rule', ['kept']],
      ...(a.noHandoff ? [] : [['parent-claim', ['kept']]]),
      ['subagent-session', ['kept']]
    ]
  )
await agentChecks(
  copilot,
  once(() => subagentSession(copilot, true)),
  [['subagent-rule-both', ['kept']]]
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
await check('upgrade-files', ['upgrade'], 5 * MINUTE, upgradeFiles, {
  ownClock: true
})
// v1.19.1 shows these agents no Golden Rules, so there are none to lose.
const SHOWS_RULES = { text: 'neurostrata-mcp 1.20.0-0' }
const noOldRules =
  ov && compareVersions(ov, semver(SHOWS_RULES)) < 0
    ? `${oldVersion.text} shows agents no Golden Rules; give one from 1.20.0 on`
    : undefined
for (const a of [claude, codex, opencode]) {
  const sessions = once(() => upgradeWhileOpen(a))
  for (const name of [
    'upgrade-open',
    'upgrade-open-rules',
    'upgrade-new',
    'upgrade-new-rules',
    'upgrade-lines',
    ...(a.wholeList ? ['upgrade-restart'] : [])
  ])
    await check(
      `${a.name} ${name}`,
      ['upgrade'],
      // The first check runs all the sessions, each with up to 5 minutes.
      (a.wholeList ? 3 : 2) * 5 * MINUTE + 3 * MINUTE,
      async () => upgradeChecks[name](await sessions(), a),
      { ownClock: true, moot: /-rules$/.test(name) ? noOldRules : undefined }
    )
}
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
// A planned session that never started (a check it needs failed) is skipped.
for (const { key } of planned)
  if (!manifest.data.outcomes[key]) manifest.ran(key, 'skipped')
finish('complete')
const count = (r) => [...results.values()].filter((x) => x === r).length
console.log(
  `${count('PASS')} passed, ${count('FAIL')} failed, ${count('SKIP')} skipped in ${Math.round((Date.now() - began) / 1000)}s`
)
if (count('FAIL') > 0 || options.keep) console.log(`logs are in ${saveLogs()}`)
else fs.rmSync(root, { recursive: true, force: true })
process.exit(count('FAIL') > 0 ? 1 : 0)
