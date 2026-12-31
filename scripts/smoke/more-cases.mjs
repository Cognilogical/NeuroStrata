// Cases of Pi, Hermes, Antigravity and Muse Code beside the shared ones.
import { randomUUID } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import {
  MINUTE,
  child,
  marker,
  need,
  options,
  poll,
  ruleText,
  state,
  steadyText,
  within
} from './context.mjs'
import { judge, runSession } from './agents.mjs'
import { addClaudeHooks, longRule } from './copilot.mjs'
import { readTask, saveMemory, sessionToken } from './daemon.mjs'
import { clean, correctRule, noteHead } from './first.mjs'
import { caseProject, claimTurn, fromChild } from './shared.mjs'
import { addRetiring, retire } from './upgrade.mjs'

/** Leaves a handoff note as a Claude Code session does that claims the task
 *  and ends: its own hook runner is told of both. No agent runs. */
async function leaveNote(p) {
  await addClaudeHooks(p)
  const session_id = randomUUID()
  const hook = async (event) => {
    const c = child(
      process.execPath,
      [path.join(p.dir, '.NeuroStrata/plugins/claude/cli-hook.mjs')],
      { home: state.HOME, cwd: p.dir, log: 'leave-note.log' }
    )
    let out = ''
    c.stdout.on('data', (chunk) => (out += chunk))
    c.stdin.end(JSON.stringify({ ...event, session_id, cwd: p.dir }))
    await within(c.done, 30_000, 'the hook that leaves a note hung')
    return JSON.parse(out || '{}').hookSpecificOutput
  }
  const claim = { id: p.taskId, namespace: p.ns, assignee: 'smoke' }
  const stamped = await hook({
    hook_event_name: 'PreToolUse',
    tool_name: 'mcp__neurostrata__neurostrata_task_claim',
    tool_input: claim
  })
  await state.client.call('neurostrata_task_claim', {
    ...claim,
    ...stamped?.updatedInput
  })
  await hook({ hook_event_name: 'SessionEnd', reason: 'other' })
  fs.rmSync(path.join(p.dir, '.claude'), { recursive: true, force: true })
  const note = (await readTask(state.client, state.HOME, p)).handoffs.at(-1)
  need(note, 'no handoff note was left')
  return note
}

/** Leaves the note that the next session of `p` shall be shown, for an agent
 *  whose own sessions leave none. */
export const waitingNote = async (a, p) =>
  a.bringsNote && !options.skip.has('handoff') ? leaveNote(p) : undefined

/** Together more than one hook carries in Hermes and in Muse Code. */
const MANY = [6_400, 6_400, 6_400, 6_400]

/** Pins the rules of `MANY`. */
async function pinMany(p) {
  const rules = []
  for (const size of MANY) {
    const word = marker('rule')
    const text = longRule(word, size)
    const id = await saveMemory(state.client, p, 'rule', text, {
      metadata: { pinned: true }
    })
    rules.push({ word, text, id })
  }
  return rules
}

/** Several long rules wait at the start. With `claims` the session claims its
 *  task first, and goes on. */
export async function manyRulesSession(a, claims = false) {
  const label = claims ? 'many-claimed' : 'many'
  const p = await caseProject(a, label)
  const s = { project: p }
  const rules = await pinMany(p)
  const look = () => a.look(p, p.plain)
  const last = async () => {
    if (claims) s.held = await readTask(state.client, state.HOME, p)
    return look()
  }
  const turns = [
    ...(claims ? [claimTurn(a, p)] : []),
    ...MANY.slice(1).map(() => look),
    last,
    { say: 'Done.' }
  ]
  const requests = turns.length
  const session = await runSession(a, p, turns, false, `-${label}`)
  if (claims && a.reportsEnd)
    s.closed = await poll(async () => {
      const t = await readTask(state.client, state.HOME, p)
      return t.ended && t.handoffs.length > 0 && t
    }, 30_000)
  return Object.assign(session, s, { rules, requests, claims })
}

/** Hermes only: its subagent asks the model several times and has one prompt,
 *  so its rules can come only with its first request. */
export async function startedSubagent(a) {
  const p = await caseProject(a, 'child-start')
  const s = { project: p, child: [] }
  const next = async (index) => {
    if (!fromChild(a, p, s.model, index)) {
      // It runs in the background: its parent's prompts must not use up the
      // turns before it asked.
      await poll(() => s.child.length > 0, MINUTE)
      return { say: 'Done.' }
    }
    s.child.push(index)
    return a.look(p, p.plain)
  }
  const session = await runSession(
    a,
    p,
    [() => a.spawn(p), next, next],
    false,
    '-child-start',
    { onModel: (m) => (s.model = m) }
  )
  return Object.assign(session, s)
}

/** Hermes only: its command line claims the task and closes, and its background
 *  program ends. Then more rules are saved than one prompt carries, and a new
 *  program resumes the session and goes on for several prompts. */
export async function resumedMany(a) {
  const p = await caseProject(a, 'many-resume')
  const programs = {}
  const first = await runSession(
    a,
    p,
    [
      () => {
        programs.before = a.programs()
        return claimTurn(a, p)()
      }
    ],
    false,
    '-many-resume',
    { once: true }
  )
  clean(first)
  need(first.id, 'it named no session to resume')
  await a.quit(p)
  // Saved now, or the claim's reply had brought them all.
  const rules = await pinMany(p)
  const turns = [...MANY, 0].map(() => () => {
    programs.after ??= a.programs()
    return a.look(p, p.plain)
  })
  const s = await runSession(
    a,
    p,
    [...turns, { say: 'Done.' }],
    false,
    '-many-resumed',
    { resume: { id: first.id } }
  )
  return Object.assign(s, { project: p, rules, programs })
}

/** Hermes only: it tells its plugins of an end when its own command line
 *  closes, not when an editor's connection does, as in the other cases. The
 *  note is looked for before the test stops what still runs of Hermes. */
export async function endedSession(a) {
  const p = await caseProject(a, 'end')
  let closed
  const closing = async () => {
    closed = await poll(async () => {
      const t = await readTask(state.client, state.HOME, p)
      return t.ended && t.handoffs.length > 0 && t
    }, 30_000)
  }
  const s = await runSession(a, p, [claimTurn(a, p)], false, '-end', {
    once: true,
    closing
  })
  const last = await readTask(state.client, state.HOME, p)
  return Object.assign(s, { project: p, closed, last })
}

/** A rule of 9,000 letters that take two bytes each, beside a short one. Muse
 *  Code drops a hook's whole output over 16,384 bytes. */
export async function wideRuleSession(a) {
  const p = await caseProject(a, 'wide')
  const word = marker('rule')
  const text = `Wide rule ${word} starts.${'\u00e9'.repeat(9000)}`
  const id = await saveMemory(state.client, p, 'rule', text, {
    metadata: { pinned: true }
  })
  const look = () => a.look(p, p.plain)
  const s = await runSession(
    a,
    p,
    [look, look, { say: 'Done.' }],
    false,
    '-wide'
  )
  return Object.assign(s, { project: p, wide: { word, text, id } })
}

/** One answer reports more tokens than any model holds, so the agent compacts
 *  before it goes on. Before that a rule shown at the start is corrected and
 *  another retired. */
export async function fullSession(a) {
  const p = await caseProject(a, 'full')
  // Hermes keeps a conversation that its summary would not make shorter.
  const long = 'src/long.rs'
  const line = 'fn long() {} // one of many lines\n'
  fs.writeFileSync(path.join(p.dir, long), line.repeat(500))
  const early = marker('rule')
  // The project's own rule stays as it is: `full-rules` asks for it.
  const other = {
    ...p,
    ruleId: await saveMemory(state.client, p, 'rule', ruleText(early), {
      metadata: { pinned: true }
    })
  }
  await addRetiring(p)
  const note = await waitingNote(a, p)
  const look = () => a.look(p, long)
  const s = await runSession(
    a,
    p,
    [
      async () => {
        await correctRule(other, marker('liverule'), 'before a compaction')
        await retire(p)
        return look()
      },
      look,
      () => ({ ...look(), tokens: 5_000_000 }),
      look,
      look,
      { say: 'Done.' }
    ],
    false,
    '-full'
  )
  const old = [ruleText(early), steadyText(p.retiring.word)]
  return Object.assign(s, { project: p, old, note })
}

/** How Pi, Antigravity, Muse Code and Hermes head the summary that takes the
 *  place of the conversation. */
const COMPACTED =
  /compacted into the following summary|<CONTEXT_SUMMARY>|continuing after context compaction|CONTEXT COMPACTION/

/** The first request with the compacted conversation. */
function compactedAt(s) {
  const at = s.model.work.findIndex((r) =>
    COMPACTED.test(JSON.stringify(r.body.messages ?? r.body.input))
  )
  judge(s, at > 0, 'the session did not compact')
  judge(s, s.model.work[at + 1], 'the session ended too soon after it')
  return at
}

/** Fails when a request of `s` from `from` on holds one of `texts` more than
 *  `kept` times: the copies the agent itself keeps in the conversation. The
 *  session `shown` must have started with each. */
export function notAgain(s, shown, texts, from, kept) {
  judge(s, s.model.work.length > from, 'the session ended too soon')
  for (const text of texts) {
    judge(
      shown,
      shown.model.added(0, text) === 1,
      `the session did not start with "${text}"`
    )
    s.model.work.forEach((_, i) => {
      const n = s.model.added(i, text)
      judge(
        s,
        i < from || n <= kept,
        `request ${i} held "${text}" ${n} times, though it was replaced or retired; the conversation keeps ${kept}`
      )
    })
  }
}

/** The waiting note came with the first request of `shown`, whole. Each
 *  request of `s` from `from` on holds one of `right` copies, all of them whole. */
export function noteCopies(s, shown, from, right) {
  judge(s, s.note, 'no handoff note was waiting')
  const [head, whole] = [noteHead(s.note), s.note.text.trim()]
  judge(
    shown,
    shown.model.added(0, head) === 1 && shown.model.addedTogether(0, whole),
    'the session did not start with the whole waiting handoff note, once'
  )
  judge(s, s.model.work.length > from, 'the session ended too soon')
  s.model.work.forEach((_, i) => {
    if (i < from) return
    const n = s.model.added(i, head)
    judge(
      s,
      right.includes(n),
      `request ${i} held the note ${n} times, not ${right.join(' or ')}`
    )
    judge(
      s,
      s.model.added(i, whole) === n,
      `request ${i} held only a part of the note`
    )
  })
}

/** How often `text` stands in the last request of a session, the replies
 *  of NeuroStrata's own tools included. */
const atEnd = (s, text) =>
  JSON.stringify(
    s.model.requests.findLast((r) => r.kind !== 'other').body
  ).split(text).length - 1

export const moreChecks = {
  /** Another program goes on with the session. Rules saved in between come
   *  over several prompts: at the end each is there whole, once. */
  'many-resumed'(s) {
    judge(s, s.model.work.length > MANY.length, 'the session ended too soon')
    const asked = JSON.stringify(s.model.work[0].body).split('Please start.')
    judge(s, asked.length > 2, 'the agent did not go on with the session')
    const { before = [], after = [] } = s.programs
    judge(
      s,
      before.length > 0 && after.length > 0,
      'no background program was seen'
    )
    judge(
      s,
      !after.some((pid) => before.includes(pid)),
      `the same background program went on: ${after}`
    )
    for (const { word, text } of s.rules) {
      const n = atEnd(s, text)
      judge(
        s,
        n === 1,
        `at the end the rule with ${word} stood whole ${n} times`
      )
    }
    clean(s)
  },
  'session-end'(s) {
    clean(s)
    judge(s, s.last.holder || s.closed, 'the task was not claimed')
    judge(s, s.closed, 'no note and ended claim within 30s of the end')
  },
  /** The short rule is whole; the wide one is whole too, or named by its id.
   *  No request holds only a part of it. */
  'wide-rule'(s, a, p) {
    const last = s.model.work.length - 1
    judge(s, last === 2, `it made ${last + 1} requests`)
    judge(
      s,
      s.model.added(last, ruleText(p.rule)) > 0,
      'the short rule beside a wide one reached no request'
    )
    const { word, text, id } = s.wide
    s.model.work.forEach((_, i) =>
      judge(
        s,
        s.model.added(i, `Wide rule ${word} starts.`) ===
          s.model.added(i, text),
        `request ${i} held only a part of the wide rule`
      )
    )
    judge(
      s,
      s.model.added(last, text) > 0 || s.model.added(last, id) > 0,
      'the wide rule was neither shown nor named'
    )
    clean(s)
  },
  'full-session': clean,
  /** The hook after the compaction brings the rule back when the summary took
   *  it away. Where a hook runs at each prompt, that is the first request with
   *  the summary; else the request after the next tool call. */
  'full-rules'(s, a, p) {
    const at = compactedAt(s)
    s.model.work.forEach((_, i) => {
      if (i === at && !a.workPerPrompt) return
      const n = s.model.added(i, ruleText(p.rule))
      judge(
        s,
        i < at || a.wholeList ? n === 1 : n > 0,
        `request ${i} held the rule ${n} times; the compaction was before request ${at}`
      )
    })
  },
  /** The compacted conversation may keep the start text, which holds both. */
  'full-old-rules'(s, a) {
    notAgain(s, s, s.old, compactedAt(s), a.startStays ? 1 : 0)
  },
  'full-note-once': (s) => noteCopies(s, s, compactedAt(s), [0, 1]),
  'subagent-start'(s, a, p) {
    judge(s, s.child.length > 0, 'no subagent asked the model')
    const n = s.model.added(s.child[0], ruleText(p.rule))
    judge(s, n === 1, `the subagent's first request held the rule ${n} times`)
    clean(s)
  },
  'many-session': clean,
  /** The claim's reply may have brought them all: this tells that no hook
   *  brings one twice or cut, not that a hook brings any. */
  'many-rules-claimed': (s) => moreChecks['many-rules'](s),
  /** The session's own id holds the claim to the last prompt, with no note of
   *  an end before it, and where the agent reports its end, that ends it. */
  'many-claim'(s, a) {
    judge(s, s.held, 'the session did not reach its last call')
    judge(
      s,
      s.held.live && [s.id, sessionToken(s.id)].includes(s.held.holder),
      `at the last call ${s.held.live ? `${s.held.holder} held the claim, not ${s.id}` : 'the claim was not live'}`
    )
    judge(s, s.held.handoffs.length === 0, 'an end was reported too early')
    if (a.reportsEnd)
      judge(s, s.closed, 'no note and ended claim within 30s of the end')
  },
  /** Rules that do not fit one hook come with the next ones: at the end each
   *  is there whole and once, and no request ever holds a part of one. */
  'many-rules'(s) {
    const last = s.model.work.length - 1
    judge(s, last + 1 === s.requests, `it made ${last + 1} requests`)
    for (const { word, text } of s.rules) {
      s.model.work.forEach((_, i) => {
        const whole = s.model.added(i, text)
        const begun = s.model.added(i, `Long rule ${word} starts.`)
        judge(
          s,
          begun === whole,
          `request ${i} held only a part of the rule with ${word}`
        )
      })
      // A claim's reply may bring a rule too: then no hook has to.
      const n = s.model.added(last, text)
      const all = JSON.stringify(s.model.work[last].body).split(text).length - 1
      judge(
        s,
        n === 1 || (s.claims && n === 0 && all > 0),
        `the last request held the rule with ${word} ${n} times from hooks, ${all} in all`
      )
    }
  }
}
