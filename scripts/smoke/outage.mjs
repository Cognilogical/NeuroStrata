// Sessions whose daemon stops or hangs, and sessions that are resumed.
import fs from 'node:fs'
import {
  MINUTE,
  NEW,
  marker,
  ruleText,
  sleep,
  state,
  steadyText
} from './context.mjs'
import { judge, runSession } from './agents.mjs'
import { Mcp, daemon, daemonsOf, saveMemory } from './daemon.mjs'
import { clean, correctRule } from './first.mjs'
import { ownProject } from './program.mjs'
import { caseProject } from './shared.mjs'

/** What a failed rules read says, the second at a prompt
 *  (plugins/core/index.ts). */
export const FAILED_WORDS = [
  'Golden Rules could not be loaded',
  "can't load the current Golden Rules yet"
]
/** The line above rules that no daemon answered for: those a plugin that shows
 *  the whole list holds from before the daemon went away, and the saved ones a
 *  session start shows (plugins/core/index.ts). */
export const STALE_LINE =
  'NeuroStrata is not answering; these rules may be out of date.'

/** The daemon stops during a session, stays away for two model calls and
 *  comes back. */
export async function outageSession(a) {
  const p = await caseProject(a, 'down')
  const s = { at: {}, project: p }
  const turns = [
    () => a.look(p, p.plain),
    async (index) => {
      s.at.down = index
      await state.client.close()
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
      state.client = await Mcp.open(state.HOME, NEW, MINUTE)
      await state.client.call('neurostrata_list_namespaces', {}, ownProject.ns)
      await daemon.adopt(state.HOME, NEW)
      return a.look(p, p.plain)
    },
    { say: 'Done.' }
  ]
  try {
    return Object.assign(await runSession(a, p, turns, false, '-down'), s)
  } finally {
    if (!daemon.expected) {
      state.client = await Mcp.open(state.HOME, NEW, MINUTE)
      await state.client.call('neurostrata_list_namespaces', {}, ownProject.ns)
      await daemon.adopt(state.HOME, NEW)
    }
  }
}

export const outageChecks = {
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
        FAILED_WORDS.every((words) => s.model.added(i, words) === 0),
        `request ${i} said "${FAILED_WORDS.join('" or "')}"`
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
export async function frozenSession(a) {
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

export const frozenChecks = {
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
        FAILED_WORDS.every((words) => s.model.added(i, words) === 0),
        `request ${i} said "${FAILED_WORDS.join('" or "')}"`
      )
    }
  },
  'frozen-session': clean
}

/** A session gets its rules and a correction of one, and ends. The agent's
 *  own resume option goes on with it in a new process. */
export async function resumedSession(a) {
  const p = await downProject(a)
  const steady = marker('rule')
  await saveMemory(state.client, p, 'rule', steadyText(steady), {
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

export const resumeChecks = {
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
