// The first session of an agent, the one after it, and one beside another.
import fs from 'node:fs'
import path from 'node:path'
import {
  MINUTE,
  NEW,
  marker,
  need,
  options,
  poll,
  ruleText,
  sleep,
  state,
  steadyText
} from './context.mjs'
import { judge, runSession } from './agents.mjs'
import {
  Mcp,
  daemon,
  daemonsOf,
  makeProject,
  readTask,
  saveFact,
  saveMemory,
  sessionToken
} from './daemon.mjs'
import { waitingNote } from './more-cases.mjs'
import { STALE_LINE } from './outage.mjs'
import { ownProject } from './program.mjs'

/** First session: read, touch the linked file twice, claim, look a file up,
 *  compact, look another one up, end. The store is read while the program
 *  waits for the model's answer, so nothing else moves meanwhile. */
export async function firstSession(a) {
  const trouble = await a.installed.promise
  need(!trouble, trouble)
  need(!state.movedOn, 'the run moved on')
  a.prepare?.()
  const p = (a.project = await makeProject(state.client, a.name, {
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
    if (a.edits && nth === 1) p.factId = await saveFact(state.client, p)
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
    if (a.edits) p.factId = await saveFact(state.client, p)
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
      s.claimed = await readTask(state.client, state.HOME, p)
      s.madeUp = await state.client.raw('neurostrata_task_claim', {
        id: p.taskId,
        namespace: p.ns,
        assignee: 'someone-else',
        session_id: 'made-up-id'
      })
      s.afterRefusal = s.beforeCompact = await readTask(
        state.client,
        state.HOME,
        p
      )
      return { ...lookUp(p.first), fillsContext: a.edits }
    },
    // The notes as they stand just before the compaction, so the compaction
    // note must be a new one. Codex compacts right after the lookup, with no
    // turn between, so its notes are read just before the lookup.
    ...(a.edits
      ? []
      : [
          async () => {
            s.beforeCompact = await readTask(state.client, state.HOME, p)
            return { say: 'First part done.' }
          }
        ]),
    async (index) => {
      s.at.afterCompact = index
      const was = s.beforeCompact.handoffs
      s.compacted = await poll(async () => {
        const t = await readTask(state.client, state.HOME, p)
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
    const t = await readTask(state.client, state.HOME, p)
    const latest = t.handoffs.at(-1)
    return t.ended && latest && latest.text !== compactNote && t
  }, 30_000)
  // A second end note may land after the first one: read again a little later.
  if (session.closed) await sleep(3000)
  session.last = await readTask(state.client, state.HOME, p)
  return session
}

/** The agent program ran the whole session and ended without an error.
 *  Each other check judges only its own part, so this one reports what
 *  went wrong with the program itself. */
export function clean(s) {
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

export const firstChecks = {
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
    holdsRule(s, s.at.afterCompact, p, 'the compaction')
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
export async function correctRule(p, word, reason) {
  const content = ruleText(word)
  const text = await state.client.call('neurostrata_supersede_memory', {
    namespace: p.ns,
    id: p.ruleId,
    content,
    reason
  })
  // The new row is found in the store by its random word, not read from the
  // reply's wording: search result headers carry each row's id.
  const found = await state.client.call('neurostrata_search_memory', {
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

export async function nextSession(a) {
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
export const firstAt = (s, word) =>
  s.model.work.findIndex((_, i) => s.model.added(i, word) > 0)

/** Why `what` was not in the first request: missing, or late. */
const late = (s, word, what) => {
  const at = firstAt(s, word)
  return at < 0
    ? `${what} reached no request`
    : `${what} came only with request ${at}, not before the first decision`
}

/** Why `word` did not first come with work request `at`. */
export const lateBy = (s, word, at) => {
  const first = firstAt(s, word)
  return first < 0
    ? 'the corrected rule reached no request'
    : `the corrected rule came first with request ${first}, not ${at}`
}

/** Fails when a hook or plugin still puts `word` in any request from work
 *  request `from` on. */
export function noOldText(s, from, word) {
  const at = s.model.work.findIndex(
    (_, i) => i >= from && s.model.added(i, word) > 0
  )
  judge(s, at < 0, `request ${at} still held the old rule`)
}

/** The first request after a reset must hold the pinned rule whole. */
export function holdsRule(s, at, p, reset) {
  judge(s, at !== undefined, `the session did not go on after ${reset}`)
  judge(
    s,
    s.model.added(at, ruleText(p.liveRule ?? p.rule)) > 0,
    `the first request after ${reset} did not hold the whole pinned rule`
  )
}

/** "handoff (<reason>, <time>)": only the note carries it. */
export const noteHead = (note) =>
  note.text.slice(0, note.text.indexOf('): ') + 1)

export const nextChecks = {
  'next-session': clean,
  async next(s, a, p) {
    const notes = (await readTask(state.client, state.HOME, p)).handoffs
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
export async function liveSession(a) {
  const p = a.project
  need(p?.ruleId, 'its project was not set up')
  need(!state.movedOn, 'the run moved on')
  // A second rule that stays as it is, to see each rule sent, not only the
  // corrected one.
  const steady = marker('rule')
  await saveMemory(state.client, p, 'rule', steadyText(steady), {
    metadata: { pinned: true }
  })
  await waitingNote(a, p)
  const waiting = (await readTask(state.client, state.HOME, p)).handoffs.at(-1)
  await state.client.close()
  // A program that outlives its sessions keeps its MCP program, which starts
  // a daemon only when it starts itself: as after a reboot, neither runs.
  await a.quit?.(p)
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
      state.client = await Mcp.open(state.HOME, NEW, MINUTE)
      await daemon.adopt(state.HOME, NEW)
      p.liveRule = marker('liverule')
      await correctRule(p, p.liveRule, 'corrected during a session')
      s.at.ruleChanged = index
      return a.look(p, p.plain)
    },
    async (index) => {
      s.at.restart = index
      await state.client.close()
      await daemon.shutdown()
      // A clean restart: a new daemon is up before the agent calls again. The
      // MCP program starts a daemon only when it starts itself, so the
      // agent's own one must reach the new daemon.
      state.client = await Mcp.open(state.HOME, NEW, MINUTE)
      await state.client.call('neurostrata_list_namespaces', {}, ownProject.ns)
      await daemon.adopt(state.HOME, NEW)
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
    state.client = await Mcp.open(state.HOME, NEW, MINUTE)
    await state.client.call('neurostrata_list_namespaces', {}, ownProject.ns)
    await daemon.adopt(state.HOME, NEW)
  }
}

/** The tool answer to the call made at work request `at`, without error. */
// What a successful reply holds, for each kind of call the cases make. The
// reply is JSON inside the agent's JSON, so its quotes may be escaped. Pi and
// Hermes wrap it once more; they are asked only for the list.
export const CLAIMED = /\\?"claimed\\?"\s*:\s*true/
const LISTED = /\\*"tasks\\*"\s*:\s*\[/
export const UPDATED = /\\?"appended\\?"\s*:\s*\{/

export const answered = (s, at, what, p, ok = /./) => {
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

export const liveChecks = {
  /** The first request can come from the saved session file, so an old rule
   *  there would show. */
  'cold-start'(s, a, p) {
    for (const text of [ruleText(p.rule), steadyText(s.steady)])
      judge(
        s,
        s.model.added(0, text) === 1,
        `the first request held "${text}" ${s.model.added(0, text)} times`
      )
    if (p.oldRule) noOldText(s, 0, p.oldRule)
    answered(s, s.at.first, 'its first NeuroStrata call', p, LISTED)
    judge(
      s,
      s.daemons === 1,
      `${s.daemons} daemons ran after the agent started one`
    )
    // The daemon answered the first call, so it can answer every later model
    // call. In the hook agents the line stays in the conversation.
    if (a.wholeList) {
      const still = s.model.work.findIndex(
        (_, i) => i > 0 && s.model.added(i, STALE_LINE) > 0
      )
      judge(
        s,
        still < 0,
        `request ${still} still said that NeuroStrata is not answering`
      )
    }
  },
  /** A start with saved rules does not wait for the daemon, so the handoff
   *  note comes with the first hook or model call the daemon answers, once. A
   *  start the daemon answered has it already. The agent's first session left
   *  the note. */
  'cold-start-note'(s, a) {
    judge(s, s.model.work.length > 0, 'the model was never asked')
    judge(s, s.waiting, 'no handoff note was waiting')
    // The daemon is up once the agent's first call is answered. Claude Code
    // runs no hook at that call, so its next one brings the note.
    const later = a.wholeList || a.hookOnList ? 1 : 2
    const by = s.model.added(0, STALE_LINE) > 0 ? later : 0
    judge(s, s.model.work[by], 'the session ended too soon')
    const head = noteHead(s.waiting)
    const came = firstAt(s, head)
    judge(
      s,
      came >= 0 && came <= by,
      came < 0
        ? 'the waiting handoff note reached no request'
        : `the waiting handoff note came with request ${came}, not by request ${by}`
    )
    for (let i = came; i < s.model.work.length; i++)
      judge(
        s,
        s.model.added(i, head) === 1 &&
          s.model.addedTogether(i, s.waiting.text.trim()),
        `request ${i} held the waiting handoff note ${s.model.added(i, head)} times, or not whole`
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
    // A start with saved rules shows them before the daemon is up; the daemon's
    // own copy follows. The corrected text was not saved yet.
    const saved = !a.wholeList && s.model.added(0, STALE_LINE) > 0 ? 1 : 0
    for (const word of [p.liveRule, s.steady]) {
      // Whole requests are counted: Copilot CLI puts a hook's text into the
      // tool's reply, and no reply in this session names a rule itself.
      const n = [0, 1, 2, 3].map(
        (i) => JSON.stringify(s.model.work[at + i].body).split(word).length - 1
      )
      // The hooks' texts stay in the conversation, so one more copy stands
      // there once a hook ran. The call right after the restart runs none in
      // Claude Code, whose hooks leave out neurostrata_task_list.
      const want = (
        a.wholeList ? [1, 1, 1, 1] : a.hookOnList ? [1, 2, 2, 2] : [1, 1, 2, 2]
      ).map((n) => n + (word === s.steady ? saved : 0))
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
