// Starts and restarts the program under test, and checks what it kept.
import fs from 'node:fs'
import path from 'node:path'
import { isDeepStrictEqual } from 'node:util'
import {
  MINUTE,
  NEW,
  WORK,
  child,
  lastLines,
  logs,
  marker,
  need,
  ruleText,
  run,
  state,
  stopAll,
  within
} from './context.mjs'
import { Mcp, daemon, makeProject, records } from './daemon.mjs'

// ---------------------------------------------------------------- the checks

export let ownProject

/** The daemon an MCP program starts discards its output, so its reason for
 *  not starting shows only when it runs in the foreground. */
export async function whyNoStart(home, bin) {
  const at = { home, cwd: WORK, log: 'status.log' }
  await run(bin, ['status'], at, 20_000).catch(() => {})
  await stopAll(bin)
  need(!state.movedOn || home !== state.HOME, 'the run moved on')
  const log = 'daemon-foreground.log'
  const p = child(bin, ['daemon'], { home, cwd: WORK, log })
  await within(p.done, 30_000, '').catch(() => {})
  await stopAll(bin)
  return lastLines(p.tail) || 'it said nothing'
}

export async function start() {
  need(state.newVersion.ok, `--version: ${state.newVersion.text}`)
  try {
    state.client = await Mcp.open(state.HOME, NEW)
    await state.client.call('neurostrata_list_namespaces', {})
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
    const why = await whyNoStart(state.HOME, NEW)
    throw new Error(`${e.message}. Daemon in the foreground: ${why}`)
  }
  await daemon.adopt(state.HOME, NEW)
  ownProject = await makeProject(state.client, 'own')
  ownProject.note = marker('note')
  await state.client.call('neurostrata_task_update', {
    id: ownProject.taskId,
    namespace: ownProject.ns,
    note: `Smoke note ${ownProject.note}`
  })
}

let before
export async function restart() {
  const projects = [ownProject, ...state.agents.map((a) => a.project)]
  before = []
  for (const p of projects)
    if (p?.taskId && p.factId) before.push([p, await records(state.HOME, p)])
  await daemon.assertSame()
  await state.client.close()
  await daemon.shutdown()
  need(!state.movedOn, 'the run moved on')
  state.client = await Mcp.open(state.HOME, NEW, MINUTE)
  await state.client.call('neurostrata_list_namespaces', {}, ownProject.ns)
  await daemon.adopt(state.HOME, NEW)
}

/** Every value `was` had, at any depth, stands unchanged in `now`; fields
 *  `now` adds are allowed. Whether the row is still live is the store's
 *  call: see `stillLive`. */
export function survived(was, now) {
  return changedField(was, now) === null
}

/** The path of the first value of `was` that `now` lost or changed, or
 *  null. Added fields are allowed: a newer program may add its own. */
export function changedField(was, now, at = '') {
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
export async function stillLive(mcp, p) {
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

export async function kept() {
  need(before.length > 0, 'nothing was saved before the restart')
  for (const [p, was] of before) {
    const now = await records(state.HOME, p)
    for (const what of Object.keys(was))
      need(
        survived(was[what], now[what]),
        `the ${what} of ${p.ns} changed: ${changedField(was[what], now[what])}`
      )
    await stillLive(state.client, p)
  }
}
