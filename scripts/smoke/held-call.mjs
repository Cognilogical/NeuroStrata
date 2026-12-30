// One daemon call gets no answer while the daemon answers all the others.
import fs from 'node:fs'
import path from 'node:path'
import { ruleText, state } from './context.mjs'
import { judge, runSession } from './agents.mjs'
import { FAILED_WORDS } from './outage.mjs'
import { caseProject, claimTurn, fromChild } from './shared.mjs'

/** How long a session's start hook may take while its report gets no answer.
 *  The plugin gives a report 1.5s and may try it twice; a hook that waits for
 *  the answer takes 8s. */
const START_HOOK_LIMIT = 6000

/** Runs `session` with the hooks' calls named `call` held back from when it
 *  calls `hold`. Returns what the hooks that made them took and wrote, in the
 *  order they ended. */
export async function holdingCall(a, call, session) {
  const log = path.join(state.HOME, `${a.name}-held-calls`)
  const preload = path.join(import.meta.dirname, 'held-call-preload.mjs')
  state.extraEnv = {
    NODE_OPTIONS: `--import=${preload}`,
    SMOKE_HELD_CALL: call,
    SMOKE_HELD_LOG: log
  }
  try {
    const s = await session(() => fs.writeFileSync(log, ''))
    const lines = fs.existsSync(log) ? fs.readFileSync(log, 'utf8') : ''
    const heldHooks = lines
      .split('\n')
      .filter(Boolean)
      .map((line) => JSON.parse(line))
    return Object.assign(s, { heldHooks })
  } finally {
    delete state.extraEnv
    fs.rmSync(log, { force: true })
  }
}

/** The session's report of its own start gets no answer. */
export async function startReportHangs(a) {
  const p = await caseProject(a, 'start-hangs')
  const turns = [() => a.look(p, p.plain), { say: 'Done.' }]
  return holdingCall(a, 'neurostrata_session_report:start', async (hold) => {
    hold()
    const s = await runSession(a, p, turns, false, '-start-hangs')
    return Object.assign(s, { project: p })
  })
}

/** The daemon answers everything at once but the task lookup, from the moment
 *  the subagent is launched. The subagent calls no tool, so its first request
 *  is the only one that can bring it the rules. */
export async function slowLookup(a) {
  const p = await caseProject(a, 'child-slow')
  return holdingCall(a, 'neurostrata_task_list', async (hold) => {
    const s = { project: p }
    let model, spawned, waited
    const next = (index) => {
      model.turns.unshift(next)
      if (fromChild(a, p, model, index)) {
        s.child ??= index
        return { say: 'Looked.' }
      }
      if (!spawned) {
        spawned = true
        hold()
        return a.spawn(p)
      }
      if (a.waitChild && !waited) {
        waited = true
        return a.waitChild
      }
      return { say: 'Done.' }
    }
    const turns = a.waitChild ? [claimTurn(a, p), next] : [next]
    const more = { onModel: (m) => (model = m) }
    const session = await runSession(a, p, turns, false, '-child-slow', more)
    return Object.assign(session, s)
  })
}

export const heldCallChecks = {
  'subagent-slow-lookup'(s, a, p) {
    judge(s, s.heldHooks.length > 0, 'no task lookup was held back')
    judge(s, s.child !== undefined, 'no subagent asked the model')
    judge(
      s,
      s.model.added(s.child, ruleText(p.rule)) > 0,
      "the subagent's first request did not hold the whole rule after a task lookup that timed out"
    )
  },
  'start-report-hangs'(s, a, p) {
    const [start] = s.heldHooks
    judge(s, start, 'no start report was held back')
    judge(
      s,
      start.ms <= START_HOOK_LIMIT,
      `the start hook took ${start.ms} ms; the limit is ${START_HOOK_LIMIT}`
    )
    // The start hook's own output too: in Codex another hook runs before the
    // first request and can make up for it.
    const text = ruleText(p.rule)
    judge(
      s,
      start.output.includes(text) &&
        !FAILED_WORDS.some((words) => start.output.includes(words)),
      `the start hook did not show the whole rule: ${start.output.slice(0, 300)}`
    )
    judge(s, s.model.work[0], 'the model was not asked')
    judge(
      s,
      s.model.added(0, text) > 0,
      'the first request did not hold the whole rule'
    )
    judge(
      s,
      FAILED_WORDS.every((words) => s.model.added(0, words) === 0),
      `the first request said "${FAILED_WORDS.join('" or "')}"`
    )
  }
}
