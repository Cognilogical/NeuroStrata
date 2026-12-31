// The smoke test's arguments, folders, child processes and results. Importing it
// reads the command line and takes the ports, so nothing else may come first.
import { spawn } from 'node:child_process'
import { createHash, randomBytes } from 'node:crypto'
import fs from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { parseArgs } from 'node:util'
import { CaptureLog } from '../smoke-capture.mjs'
import { codexTrust } from '../smoke-codex-trust.mjs'
import { RunManifest, markerKind } from '../smoke-manifest.mjs'
import { daemon } from './daemon.mjs'

/** What cases replace while they run: a home of their own, for example. */
export const state = {}

const USAGE = `usage: node scripts/smoke-test.mjs --binary PATH --old-binary PATH
           [--model-cache DIR] [--skip NAME[,NAME]] [--keep] [--logs DIR]
           [--ask-codex-trust] [--skip-trust-prompts]
  --skip takes claude, codex, opencode, copilot, pi, hermes, antigravity,
         muse, handoff, upgrade
  --skip-trust-prompts lets Pi, Antigravity and Muse Code run with their own
         options that skip a trust or permission prompt; only in a container`
export const DAEMON_PORT = 34343 // fixed in src/daemon.rs
const LOCK_PORT = 34344
const SKIPS = [
  ...['claude', 'codex', 'opencode', 'copilot'],
  ...['pi', 'hermes', 'antigravity', 'muse', 'handoff', 'upgrade']
]
// Checks that claim a task, compact or read handoff notes.
const HANDOFF_CHECKS = [
  'claim',
  'compact',
  'after-compact',
  'end',
  'next',
  'cold-start-note',
  'resume-note-copies',
  'full-note-once',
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
  'subagent-compacted',
  'compacted-rule',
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
  'gate-session',
  'many-rules-claimed',
  'many-claim',
  'session-end',
  'many-resumed',
  'full-rules',
  'full-old-rules',
  'full-session'
]
export const MINUTE = 60_000
const MAX_LOG = 20 * 1024 * 1024

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
export const marker = (prefix) => {
  const value = prefix + randomBytes(6).toString('hex')
  const kind = markerKind(value)
  if (kind) manifest.marker(kind, value)
  return value
}
export const ruleText = (word) => `Keep the word ${word} in mind.`
export const steadyText = (word) => `The word at the door is ${word}.`
export const need = (ok, why) => {
  if (!ok) throw new Error(why)
}

export function refuse(why) {
  console.error(`smoke-test: ${why}`)
  process.exit(2)
}

/** Rejects when `promise` takes longer than `ms`. */
export function within(promise, ms, why) {
  let timer
  const late = new Promise((_, bad) => {
    timer = setTimeout(() => bad(new Error(why)), ms)
  })
  return Promise.race([promise, late]).finally(() => clearTimeout(timer))
}

/** Calls `probe` until it returns something truthy, or gives up with null. */
export async function poll(probe, ms, every = 250) {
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

export function portOpen(port) {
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
        'ask-codex-trust': { type: 'boolean', default: false },
        'skip-trust-prompts': { type: 'boolean', default: false }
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
  const skipTrustPrompts = v['skip-trust-prompts']
  if (skipTrustPrompts && !contained)
    refuse('--skip-trust-prompts is only for a container, which is thrown away')
  const trust = codexTrust({ contained, askTrust })
  const skipWhy = new Map()
  if (process.arch !== 'x64' && !skip.has('antigravity')) {
    skip.add('antigravity')
    skipWhy.set('antigravity', 'the test downloads its x64 build only')
  }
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
    codexTrustArgs: trust.args,
    skipTrustPrompts
  }
}

export const options = readArguments()

/** Why agent `a` cannot run the session `scenario` in this run: it would
 *  need an option that skips a trust or permission prompt. */
export const barred = (a, scenario) =>
  options.skipTrustPrompts ? undefined : a.withoutTrust?.cases?.[scenario]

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

export const root = fs.realpathSync(
  fs.mkdtempSync(path.join(os.tmpdir(), 'neurostrata-smoke-'))
)
export const dir = (...parts) => {
  const p = path.join(root, ...parts)
  fs.mkdirSync(p, { recursive: true })
  return p
}
export const logs = dir('logs')
// For scripts/harness-pages.mjs: what ran, and every request, call and event.
export const capture = new CaptureLog(logs)
export const manifest = new RunManifest(logs)
export const finish = (state, failedChecks) =>
  manifest.end(state, {
    captureIncomplete: capture.incomplete,
    captureLines: capture.lines,
    failedChecks
  })
const models = options.cache ?? dir('models')

export function program(name, { source }) {
  const bin = path.join(dir('bin', name), 'neurostrata-mcp')
  fs.copyFileSync(source, bin)
  fs.chmodSync(bin, 0o755)
  return bin
}
export const NEW = program('new', options.binary)
export const OLD = program('old', options.old)

export function makeHome(name) {
  const home = dir(name)
  fs.mkdirSync(path.join(home, '.cache/neuro'), { recursive: true })
  fs.symlinkSync(models, path.join(home, '.cache/neuro/models'))
  return home
}

export const children = new Set()

/** Starts a program with a clean environment, in its own process group. */
export function child(bin, args, { home, cwd, env = {}, log }) {
  const p = spawn(bin, args, {
    cwd,
    detached: true,
    env: {
      PATH: process.env.PATH,
      HOME: home,
      TMPDIR: dir('tmp'),
      LANG: 'C.UTF-8',
      ...state.extraEnv,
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

export const lastLines = (text, n = 3) =>
  text.trim().split('\n').slice(-n).join(' | ').slice(-600)

export function killGroup(p, signal) {
  try {
    process.kill(-p.pid, signal)
  } catch {
    // Already gone.
  }
}

/** Runs a program to its end and returns its exit code and output. */
export async function run(bin, args, opts, limit = MINUTE) {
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
export function ownProcesses(under = root) {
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

export async function stopAll(under = root) {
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

export const results = new Map()
export const began = Date.now()
/** The minutes the checks before `upgrade` may take: 30 for the four older
 *  agents, and about four times what each other one took. Hermes's installer
 *  alone may take 13. */
const MORE_MINUTES = { pi: 10, hermes: 25, antigravity: 10, muse: 10 }
const mainMinutes = Object.entries(MORE_MINUTES).reduce(
  (sum, [name, minutes]) => sum + (options.skip.has(name) ? 0 : minutes),
  30
)
const mainDeadline = began + mainMinutes * MINUTE

/** Time a person spent at --ask-codex-trust: no limit of this script counts
 *  it. */
export const person = {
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
export async function check(
  name,
  needs,
  limit,
  fn,
  { ownClock = false, moot } = {}
) {
  const [agent, part = ''] = name.split(' ')
  if (
    options.skip.has(agent) ||
    // `opencode-code` runs the same program as `opencode`.
    options.skip.has(agent.split('-')[0]) ||
    (options.skip.has('handoff') &&
      (HANDOFF_CHECKS.includes(part) ||
        [
          'codex file-memory',
          'claude subagent-slow-lookup',
          'codex subagent-slow-lookup'
        ].includes(name))) ||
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
      `not run: the ${mainMinutes} minutes are used up`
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
      state.diagnose.bin,
      ['status'],
      { home: state.diagnose.home, cwd: WORK, log: 'status.log' },
      20_000
    ).catch(() => {})
  }
}

// --------------------------------------------------------- NeuroStrata access

/** The agents' home; the installed-project checks after `upgrade` swap in
 *  that check's own home. */
state.HOME = makeHome('home')
export const WORK = dir('work')
/** Where a failed check's `status` is read: `upgrade` has its own home. */
state.diagnose = { home: state.HOME, bin: NEW }
/** Set before `upgrade`: work a timed-out check left behind starts nothing. */
state.movedOn = false
