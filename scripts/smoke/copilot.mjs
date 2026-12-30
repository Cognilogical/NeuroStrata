// Copilot CLI's own cases: long rules, resumes, and Claude Code's hooks beside ours.
import fs from 'node:fs'
import path from 'node:path'
import { marker, need, ruleText, state } from './context.mjs'
import { claude, judge, runSession } from './agents.mjs'
import { readTask, saveMemory } from './daemon.mjs'
import { clean, noteHead } from './first.mjs'
import { caseProject, claimTurn } from './shared.mjs'

/** Sets the project up for Claude Code too, whose hooks Copilot CLI also
 *  runs. */
export async function addClaudeHooks(p) {
  // The folder tells NeuroStrata that Claude Code is used here.
  fs.mkdirSync(path.join(p.dir, '.claude'), { recursive: true })
  await state.client.call('neurostrata_get_snapshot', {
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
export async function besideClaudeSession(a) {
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

export const bothChecks = {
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
export const longRule = (word, size = 12_000) => {
  const pieces = Array.from({ length: size / 8 }, (_, i) =>
    String(i).padStart(7, '0')
  )
  return `Long rule ${word} starts.${pieces.join(' ')} Long rule ${word} ends.`
}

/** Copilot CLI only: a long rule that is there when the session starts, and
 *  one that comes during a session, which is then resumed. */
export async function longRuleSessions(a, beside) {
  const label = beside ? 'long-both' : 'long'
  const pin = async (p) => {
    const word = marker('rule')
    const id = await saveMemory(state.client, p, 'rule', longRule(word), {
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

/** Copilot CLI's context window for a session that shall compact: the size a
 *  `reportsFull` turn reports is over both thresholds, the real one is not. */
export const SMALL_WINDOW = {
  COPILOT_PROVIDER_MAX_PROMPT_TOKENS: '80000',
  // At the second one it waits for the summary before it goes on.
  COPILOT_BACKGROUND_COMPACTION_THRESHOLD: '0.7',
  COPILOT_BUFFER_EXHAUSTION_THRESHOLD: '0.72'
}

/** Copilot CLI only: a small context window, so it compacts on its own after
 *  the second call, in a session that claims no task. Then one more tool
 *  call, whose hook can bring back what the compaction dropped. */
export async function compactedSession(a) {
  const p = await caseProject(a, 'compacted')
  const look = () => a.look(p, p.plain)
  const s = await runSession(
    a,
    p,
    [look, () => ({ ...look(), reportsFull: true }), look, { say: 'Done.' }],
    false,
    '-compacted',
    { env: SMALL_WINDOW }
  )
  return Object.assign(s, { project: p })
}

export const compactedChecks = {
  'compacted-rule'(s, a, p) {
    const text = ruleText(p.rule)
    judge(s, s.model.added(0, text) > 0, 'the session started without the rule')
    const kinds = s.model.requests
      .map((r) => r.kind)
      .filter((kind) => kind !== 'other')
    judge(
      s,
      kinds.join() === 'work,work,summary,work,work',
      `its requests were ${kinds.join()}, not one compaction after the second`
    )
    judge(
      s,
      s.model.added(3, text) > 0,
      'the request after the first tool call since the compaction did not hold the whole rule'
    )
  }
}

/** With Claude Code's hooks beside ours, a start may show a rule twice. */
const heldRight = (n, beside) => (beside ? n > 0 : n === 1)

/** Copilot CLI only: more rule text at a session start than any one rule. */
export async function manyLongRules(a, label, sizes, beside) {
  const p = await caseProject(a, label)
  if (beside) await addClaudeHooks(p)
  const texts = []
  for (const size of sizes) {
    texts.push(longRule(marker('rule'), size))
    await saveMemory(state.client, p, 'rule', texts.at(-1), {
      metadata: { pinned: true }
    })
  }
  const turns = [() => a.look(p, p.plain), { say: 'Done.' }]
  const s = await runSession(a, p, turns, false, `-${label}`)
  return Object.assign(s, { project: p, texts, beside })
}

export const manyChecks = {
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

/** Fails when request `i` holds a long rule's opening sentence but not all of
 *  the rule. A cut inside that sentence is not seen. */
function neverCut(s, i, { word }) {
  const [starts, whole] = [`Long rule ${word} starts.`, longRule(word)]
  const [n, all] = [s.model.added(i, starts), s.model.added(i, whole)]
  judge(s, n === all, `request ${i} held a cut copy of the long rule`)
  return all
}

export const longChecks = {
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
export async function resumedWithNote(a, beside) {
  const label = beside ? 'again-both' : 'again'
  const p = await caseProject(a, label)
  await addClaudeHooks(p)
  const wrote = await runSession(
    ...[claude, p, [claimTurn(claude, p), { say: 'Done.' }], false],
    `-${label}-note`
  )
  clean(wrote)
  const note = (await readTask(state.client, state.HOME, p)).handoffs.at(-1)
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

export const againChecks = {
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
