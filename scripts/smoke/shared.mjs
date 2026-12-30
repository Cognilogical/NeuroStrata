// The cases about claims, handoff notes, compaction, worktrees and subagents.
import fs from 'node:fs'
import path from 'node:path'
import {
  lastLines,
  marker,
  need,
  poll,
  ruleText,
  run,
  sleep,
  state
} from './context.mjs'
import { judge, runSession } from './agents.mjs'
import { SMALL_WINDOW, addClaudeHooks } from './copilot.mjs'
import { makeProject, readTask, sessionToken } from './daemon.mjs'
import {
  CLAIMED,
  UPDATED,
  answered,
  clean,
  correctRule,
  holdsRule,
  noOldText
} from './first.mjs'
import { ownProject } from './program.mjs'

/** Claude Code only: claim the task, /clear, go on. The new session takes
 *  the claim over and is shown the task's handoff. Codex can clear only in
 *  an interactive terminal session, which this script does not drive. */
export async function clearSession(a) {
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
      s.before = await readTask(state.client, state.HOME, p)
      return { say: 'Claimed.' }
    },
    async (index) => {
      s.at.afterClear = index
      s.after = await readTask(state.client, state.HOME, p)
      return { say: 'Going on.' }
    }
  ]
  const more = { then: ['/clear', 'Please go on.'] }
  return Object.assign(await runSession(a, p, turns, false, '-clear', more), s)
}

export const clearChecks = {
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
  'after-clear'(s, a, p) {
    holdsRule(s, s.at.afterClear, p, '/clear')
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
export async function caseProject(a, what) {
  need(a.project, 'its project was not set up')
  need(!state.movedOn, 'the run moved on')
  const p = await makeProject(state.client, `${a.name}-${what}`, {
    harness: a.harness ?? (a.sameInstallAs ?? a).name
  })
  a.caseProjects = [...(a.caseProjects ?? []), p]
  return p
}

export const claimTurn = (a, p) => () =>
  a.memory('task_claim', {
    id: p.taskId,
    namespace: p.ns,
    assignee: 'smoke',
    session_id: 'made-up-id'
  })

/** OpenCode only: session A claims the task, a new session B runs on the
 *  same server, then A goes on. B must neither take nor see A's task. */
export async function twoSessions(a) {
  const p = await caseProject(a, 'two')
  const s = { at: {}, project: p }
  const turns = [
    (index) => {
      s.at.claim = index
      return claimTurn(a, p)()
    },
    async () => {
      s.afterA = await readTask(state.client, state.HOME, p)
      return { say: 'Claimed.' }
    },
    async (index) => {
      s.at.b = index
      s.duringB = await readTask(state.client, state.HOME, p)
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
      s.afterResume = await readTask(state.client, state.HOME, p)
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
export async function autoCompactSession(a) {
  const p = await caseProject(a, 'auto')
  const s = { at: {}, project: p }
  const turns = [
    (index) => {
      s.at.claim = index
      return claimTurn(a, p)()
    },
    async () => {
      s.beforeCompact = await readTask(state.client, state.HOME, p)
      return { say: 'First part done.', reportsFull: true }
    },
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
export async function gateSession(a) {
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

/** Whose request it is shows in its first user message: the parent's is the
 *  prompt, the subagent's is what the parent asked it. The subagent starts
 *  without the parent's history. */
function fromChild(a, p, model, index) {
  const body = model?.work[index]?.body ?? {}
  const said = (body.messages ?? body.input ?? [])
    .filter((m) => m.role === 'user')
    .map((m) => JSON.stringify(m.content ?? ''))
  // Codex sends the subagent its task encrypted, so only the parent's
  // prompt tells them apart there.
  return (
    !said.some((t) => t.includes('Please start.')) &&
    (a.encryptsTasks ||
      said.some((t) => t.includes(`Please look at ${p.plain}.`)))
  )
}

/** The agent's own subagent: it must be told its parent's task and no
 *  other, and the parent's claim must outlive it. */
export async function subagentSession(a, beside = false) {
  const p = await caseProject(a, beside ? 'child-both' : 'child')
  if (beside) await addClaudeHooks(p)
  const s = { at: {}, project: p }
  // The parent waits for its subagent in Claude Code and goes on in OpenCode;
  // the order is read from each request, not assumed.
  const next = async (index) => {
    if (fromChild(a, p, s.model, index)) {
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
    s.afterChild = await readTask(state.client, state.HOME, p)
    for (let t = 0; t < 10 && held(s.afterChild); t++) {
      await sleep(1000)
      s.afterChild = await readTask(state.client, state.HOME, p)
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
      s.claimed = await readTask(state.client, state.HOME, p)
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

/** Copilot CLI and Codex: a subagent compacts on its own, then calls one more
 *  tool, whose hook can bring back the rules its brief held. */
export async function compactedSubagent(a) {
  const p = await caseProject(a, 'child-compacted')
  const s = { project: p, child: [] }
  let model, spawned, waited
  const next = (index) => {
    model.turns.unshift(next)
    if (fromChild(a, p, model, index)) {
      const nth = s.child.push(index)
      if (nth > 3) return { say: 'Looked.' }
      return { ...a.look(p, p.plain), reportsFull: nth === 2 }
    }
    if (!spawned) {
      spawned = true
      return a.spawn(p)
    }
    if (a.waitChild && !waited) {
      waited = true
      return a.waitChild
    }
    return { say: 'Done.' }
  }
  const more = { env: SMALL_WINDOW, onModel: (m) => (model = m) }
  // Codex's gate refuses the shell call the parent waits with unless it has a
  // claimed task.
  const turns = a.waitChild ? [claimTurn(a, p), next] : [next]
  const label = '-child-compacted'
  return Object.assign(await runSession(a, p, turns, false, label, more), s)
}

/** The daemon answers everything at once but the task lookup, from the moment
 *  the subagent is launched. The subagent calls no tool, so its first request
 *  is the only one that can bring it the rules. */
export async function slowLookup(a) {
  const p = await caseProject(a, 'child-slow')
  const s = { project: p }
  const flag = path.join(state.HOME, `${a.name}-slow-lookup`)
  let model, spawned, waited
  const next = (index) => {
    model.turns.unshift(next)
    if (fromChild(a, p, model, index)) {
      s.child ??= index
      return { say: 'Looked.' }
    }
    if (!spawned) {
      spawned = true
      fs.writeFileSync(flag, '')
      return a.spawn(p)
    }
    if (a.waitChild && !waited) {
      waited = true
      return a.waitChild
    }
    return { say: 'Done.' }
  }
  const turns = a.waitChild ? [claimTurn(a, p), next] : [next]
  const preload = path.join(import.meta.dirname, 'slow-lookup-preload.mjs')
  state.extraEnv = {
    NODE_OPTIONS: `--import=${preload}`,
    SMOKE_SLOW_LOOKUP: flag
  }
  try {
    const more = { onModel: (m) => (model = m) }
    const session = await runSession(a, p, turns, false, '-child-slow', more)
    s.held = fs.existsSync(flag) && fs.readFileSync(flag, 'utf8') !== ''
    return Object.assign(session, s)
  } finally {
    delete state.extraEnv
    fs.rmSync(flag, { force: true })
  }
}

/** Claude Code and OpenCode: the session runs in a second git worktree
 *  of the project and claims the task for the first one. Its compaction
 *  and its end must still reach the claim. */
export async function worktreeSession(a) {
  const p = await caseProject(a, 'worktree')
  const git = (...args) =>
    run(
      'git',
      ['-c', 'user.name=smoke', '-c', 'user.email=smoke@invalid', ...args],
      {
        home: state.HOME,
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
      s.claimed = s.beforeCompact = await readTask(state.client, state.HOME, p)
      return { say: 'First part done.' }
    },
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
    const t = await readTask(state.client, state.HOME, p)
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

export const sharedChecks = {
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
      ...state.agents.flatMap((b) => [b.project, ...(b.caseProjects ?? [])])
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
  // Claude Code's hooks run beside ours, so the subagent gets two launch briefs,
  // each with the rules: the first rule stands there twice, a known effect. No
  // rules block may repeat a rule, and nothing of the briefs comes again.
  'subagent-rule-both'(s, a) {
    sharedChecks['subagent-rule'](s, a)
    const { child, childAgain } = s.at
    const [old, now] = [ruleText(s.oldRule), ruleText(s.childRule)]
    judge(
      s,
      s.model.added(child, old) > 0,
      'its first request held no whole rule'
    )
    const blocks = s.model.added(child, ` | ${old}`)
    const briefs = s.model.added(child, old) - blocks
    judge(
      s,
      blocks === 0 || (blocks === 1 && briefs === 0),
      `its rules blocks held the first rule ${blocks} times, its briefs ${briefs} times`
    )
    for (const part of [old, '### Golden Rules']) {
      const n = [child, childAgain].map((i) => s.model.added(i, part))
      judge(
        s,
        n[0] === n[1],
        `"${part}" came again: ${n.join(', then ')} times`
      )
    }
    const n = s.model.added(childAgain, now)
    judge(s, n === 1, `the subagent held the corrected rule ${n} times`)
  },
  'subagent-compacted'(s, a, p) {
    const [first, before, after, later] = s.child
    judge(s, later !== undefined, `the subagent asked ${s.child.length} times`)
    const size = (i) => {
      const { messages, input } = s.model.work[i].body
      return (messages ?? input).length
    }
    judge(s, size(after) < size(before), 'the subagent did not compact')
    const text = ruleText(p.rule)
    judge(s, s.model.added(first, text) > 0, 'it started without the rule')
    judge(
      s,
      s.model.added(later, text) > 0,
      "the subagent's request after its first tool call since the compaction did not hold the whole rule"
    )
  },
  'subagent-slow-lookup'(s, a, p) {
    judge(s, s.held, 'no task lookup was held back')
    judge(s, s.child !== undefined, 'no subagent asked the model')
    judge(
      s,
      s.model.added(s.child, ruleText(p.rule)) > 0,
      "the subagent's first request did not hold the whole rule after a task lookup that timed out"
    )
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
