// The daemon, an MCP client of our own, and the projects and tasks they keep.
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { createInterface } from 'node:readline'
import { isDeepStrictEqual } from 'node:util'
import {
  DAEMON_PORT,
  MINUTE,
  WORK,
  child,
  dir,
  lastLines,
  marker,
  need,
  ownProcesses,
  poll,
  portOpen,
  ruleText,
  run,
  state,
  within
} from './context.mjs'
import { whyNoStart } from './program.mjs'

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
export const daemon = {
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
export function daemonsOf(bin) {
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
export class Mcp {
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

export const UUID = /[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}/g

export async function saveMemory(mcp, p, type, content, extra) {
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

export const saveFact = (mcp, p) =>
  saveMemory(mcp, p, 'fact', `The linked file needs the word ${p.fact}.`, {
    locations: [{ path: p.linked }]
  })

/** A git project with a pinned rule, a fact tied to a file, and a task. */
export async function makeProject(
  mcp,
  name,
  { harness, factLater = false } = {}
) {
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
    home: state.HOME,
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
export async function records(home, p) {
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
export const sessionToken = (id) =>
  'sid:' +
  createHash('sha256')
    .update(`neurostrata:session:v1:${id}`)
    .digest('hex')
    .slice(0, 16)

/** Holder, state and handoff notes of a task. Older programs have no
 *  neurostrata_task_get, so their stored row is read instead. */
export async function readTask(mcp, home, p) {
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
