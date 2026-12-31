#!/usr/bin/env node
// Smoke test of a built neurostrata-mcp: starts it the way an agent does and
// runs real sessions of the coding agents against a scripted model.
// Runs only in a throwaway container or on a GitHub-hosted runner.
// How to run it and what it checks: docs/features-api/ops/smoke-test.md
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  MINUTE,
  NEW,
  OLD,
  WORK,
  barred,
  began,
  check,
  children,
  finish,
  killGroup,
  lastLines,
  logs,
  manifest,
  need,
  options,
  ownProcesses,
  refuse,
  results,
  root,
  run,
  sleep,
  state,
  stopAll
} from './smoke/context.mjs'
import { harnessRecord, scenarioKey } from './smoke-manifest.mjs'
import {
  claude,
  codex,
  copilot,
  install,
  opencode,
  opencodeCode
} from './smoke/agents.mjs'
import { agentChecks, once } from './smoke/checks.mjs'
import { antigravity, hermes, muse, pi } from './smoke/more-agents.mjs'
import {
  besideClaudeSession,
  compactedSession,
  longRuleSessions,
  manyLongRules,
  resumedWithNote
} from './smoke/copilot.mjs'
import { daemon } from './smoke/daemon.mjs'
import { firstSession, liveSession, nextSession } from './smoke/first.mjs'
import {
  frozenSession,
  outageSession,
  resumedSession
} from './smoke/outage.mjs'
import { blockedRuleSession } from './smoke/long-rules.mjs'
import {
  endedSession,
  fullSession,
  manyRulesSession,
  resumedMany,
  startedSubagent,
  wideRuleSession
} from './smoke/more-cases.mjs'
import { kept, restart, start } from './smoke/program.mjs'
import {
  autoCompactSession,
  clearSession,
  compactedSubagent,
  gateSession,
  subagentSession,
  twoSessions,
  worktreeSession
} from './smoke/shared.mjs'
import { slowLookup, startReportHangs } from './smoke/held-call.mjs'
import {
  upgrade,
  upgradeChecks,
  upgradeFiles,
  upgradeHooks,
  upgradeSession,
  upgradeWhileOpen
} from './smoke/upgrade.mjs'

const MORE = [pi, hermes, antigravity, muse]
state.agents = [
  ...[claude, codex, opencode, opencodeCode, copilot],
  ...MORE
].filter(
  (a) => !options.skip.has(a.name) && !options.skip.has(a.sameInstallAs?.name)
)
for (const a of state.agents)
  a.installed = a.sameInstallAs?.installed ?? Promise.withResolvers()

async function versionOf(bin) {
  const { code, tail } = await run(bin, ['--version'], {
    home: state.HOME,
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

state.newVersion = await versionOf(NEW)
state.oldVersion = await versionOf(OLD)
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
const [nv, ov] = [semver(state.newVersion), semver(state.oldVersion)]
if (
  state.newVersion.ok &&
  state.oldVersion.ok &&
  (!nv || !ov) &&
  !options.skip.has('upgrade')
) {
  fs.rmSync(root, { recursive: true, force: true })
  refuse(
    `cannot tell which release is older: "${state.newVersion.text}", "${state.oldVersion.text}"`
  )
}
if (
  state.newVersion.ok &&
  state.oldVersion.ok &&
  nv &&
  ov &&
  !options.skip.has('upgrade')
) {
  if (compareVersions(ov, nv) > 0) {
    fs.rmSync(root, { recursive: true, force: true })
    refuse(
      `--old-binary (${state.oldVersion.text}) is newer than --binary (${state.newVersion.text})`
    )
  }
}
console.log(
  `testing  ${state.newVersion.text}  sha256 ${options.binary.digest}`
)
console.log(`older    ${state.oldVersion.text}  sha256 ${options.old.digest}`)
if (state.agents.length)
  console.log(`agents   ${state.agents.map((a) => a.pkg).join('  ')}`)

// The scenarios the main flow below runs, for the manifest: each is one
// runSession label per harness and mode.
const HANDOFF_SCENARIOS = [
  'clear',
  'worktree',
  'child',
  'child-both',
  'child-compacted',
  'compacted',
  'gate',
  'two',
  'auto',
  'many-claimed',
  'end',
  'many-resume',
  'many-resumed',
  'full'
]
const OLDER = [claude, codex, opencode, opencodeCode, copilot]
const ALL = [...OLDER, ...MORE]
const planned = [
  ['first', ALL],
  ['next', ALL],
  ['live', ALL],
  ['down', ALL],
  ['frozen', ALL],
  ['start-hangs', [claude, codex, copilot]],
  ['clear', [claude]],
  ['worktree', [claude, opencode]],
  ['child', [claude, codex, opencode, copilot, antigravity, muse]],
  ['child-start', [hermes]],
  ['child-both', [copilot]],
  ['child-compacted', [codex, copilot]],
  ['child-slow', [claude, codex, copilot]],
  ['resume', [claude, codex, copilot, ...MORE]],
  ['resumed', [claude, codex, copilot, ...MORE]],
  ['both', [copilot]],
  ['compacted', [copilot]],
  ['blocked', [claude, codex, copilot, hermes, muse]],
  ['many', MORE],
  ['many-claimed', MORE],
  ['wide', MORE],
  ['end', [hermes]],
  ['many-resume', [hermes]],
  ['many-resumed', [hermes]],
  ['full', MORE],
  ['blocked-both', [copilot]],
  ...['long-many', 'long-two', 'long-many-both', 'long-two-both'].map(
    (name) => [name, [copilot]]
  ),
  ...['long', 'long-both'].flatMap((name) => [
    [name, [copilot]],
    [`${name}-later`, [copilot]],
    [`${name}-resumed`, [copilot]]
  ]),
  ...(state.agents.includes(claude) ? ['again', 'again-both'] : []).flatMap(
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
        state.agents.includes(a) &&
        !barred(a, scenario) &&
        !(
          options.skip.has('handoff') &&
          (HANDOFF_SCENARIOS.includes(scenario) ||
            // Claude Code writes the note these sessions read.
            scenario.startsWith('again') ||
            // The sessions before and after an upgrade claim a task.
            scenario.startsWith('upgrade') ||
            // The parent claims a task where it waits for the subagent.
            (scenario === 'child-slow' && a.waitChild))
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
  newVersion: state.newVersion,
  oldVersion: state.oldVersion,
  harnesses: state.agents.map((a) =>
    options.skipTrustPrompts
      ? harnessRecord(a, [], a.withoutTrust?.skippedBy)
      : harnessRecord(a, a.withoutTrust?.notTested)
  ),
  planned,
  privateNames: [userName(), path.basename(os.homedir()), path.basename(root)],
  options: {
    skip: [...options.skip].sort(),
    skip_trust_prompts: options.skipTrustPrompts
  }
})

const installing = install(state.agents)

// The cases that several agents share.
function startsAndEnds(a) {
  a.first = once(() => firstSession(a))
  return agentChecks(a, a.first, [
    ['rules', ['start']],
    ['session', ['start']]
  ])
}
const corrected = (a) =>
  agentChecks(
    a,
    once(() => nextSession(a)),
    [
      ['corrected-rule', ['kept']],
      ['next-session', ['kept']]
    ]
  )
const live = (a) =>
  agentChecks(
    a,
    once(() => liveSession(a)),
    [
      ['cold-start', ['kept']],
      ...(a.noHandoff && !a.bringsNote ? [] : [['cold-start-note', ['kept']]]),
      ['mid-rule', ['kept']],
      ['restart-once', ['kept']],
      ['across-restart', ['kept']],
      ['live-session', ['kept']]
    ],
    barred(a, 'live')
  )
const outage = (a) =>
  agentChecks(
    a,
    once(() => outageSession(a)),
    [
      ['daemon-down', ['kept']],
      ['down-session', ['kept']]
    ]
  )
const frozen = (a) =>
  agentChecks(
    a,
    once(() => frozenSession(a)),
    [
      ['daemon-frozen', ['kept']],
      ['frozen-session', ['kept']]
    ]
  )
const resumed = (a) =>
  agentChecks(
    a,
    once(() => resumedSession(a)),
    [
      ['resume-rules', ['kept']],
      ['resume-old-rules', ['kept']],
      ...(a.bringsNote ? [['resume-note-copies', ['kept']]] : []),
      ['resumed-session', ['kept']]
    ]
  )
const blocked = (a) =>
  agentChecks(
    a,
    once(() => blockedRuleSession(a)),
    [['long-rule-ahead', ['kept']]]
  )
const subagent = (a) =>
  agentChecks(
    a,
    once(() => subagentSession(a)),
    [
      ...(a.noHandoff ? [] : [['subagent', ['kept']]]),
      ['subagent-rule', ['kept']],
      ...(a.noHandoff ? [] : [['parent-claim', ['kept']]]),
      ['subagent-session', ['kept']]
    ],
    barred(a, 'child')
  )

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
await startsAndEnds(copilot)
await check('restart', ['start'], 7 * MINUTE, restart)
await check('kept', ['restart'], MINUTE, kept)
await corrected(copilot)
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
for (const a of OLDER) await live(a)
for (const a of OLDER) await outage(a)
for (const a of OLDER) await frozen(a)
for (const a of [claude, codex, copilot])
  await agentChecks(
    a,
    once(() => startReportHangs(a)),
    [['start-report-hangs', ['kept']]]
  )
for (const a of [claude, codex, copilot]) await resumed(a)
await agentChecks(
  copilot,
  once(() => besideClaudeSession(copilot)),
  [
    ['beside-claude', ['kept']],
    ['both-session', ['kept']]
  ]
)
await agentChecks(
  copilot,
  once(() => compactedSession(copilot)),
  [['compacted-rule', ['kept']]]
)
for (const a of [claude, codex, copilot]) await blocked(a)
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
  if (beside)
    await agentChecks(
      copilot,
      once(() => blockedRuleSession(copilot, true)),
      [['long-rule-ahead-both', ['kept']]]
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
  if (state.agents.includes(claude))
    await agentChecks(
      copilot,
      once(() => resumedWithNote(copilot, beside)),
      [[`resume-note${end}`, ['kept']]]
    )
}
if (state.agents.includes(claude))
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
for (const a of [claude, codex, opencode, copilot]) await subagent(a)
await agentChecks(
  copilot,
  once(() => subagentSession(copilot, true)),
  [['subagent-rule-both', ['kept']]]
)
for (const a of [codex, copilot])
  await agentChecks(
    a,
    once(() => compactedSubagent(a)),
    [['subagent-compacted', ['kept']]]
  )
for (const a of [claude, codex, copilot])
  await agentChecks(
    a,
    once(() => slowLookup(a)),
    [['subagent-slow-lookup', ['kept']]]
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

// The other four agents come last, so that they take no time from the checks
// above, and so does the wait for their installers.
for (const a of MORE) {
  await startsAndEnds(a)
  await corrected(a)
  await live(a)
  await outage(a)
  await frozen(a)
  await resumed(a)
  if (a === hermes || a === muse) await blocked(a)
  if (a === hermes)
    await agentChecks(
      a,
      once(() => startedSubagent(a)),
      [['subagent-start', ['kept']]]
    )
  if (a === antigravity || a === muse) await subagent(a)
  await agentChecks(
    a,
    once(() => manyRulesSession(a)),
    [
      ['many-rules', ['kept']],
      ['many-session', ['kept']]
    ]
  )
  await agentChecks(
    a,
    once(() => manyRulesSession(a, true)),
    [
      ['many-rules-claimed', ['kept']],
      ['many-claim', ['kept']]
    ],
    barred(a, 'many-claimed')
  )
  if (a === hermes) {
    await agentChecks(
      a,
      once(() => endedSession(a)),
      [['session-end', ['kept']]]
    )
    await agentChecks(
      a,
      once(() => resumedMany(a)),
      [['many-resumed', ['kept']]]
    )
  }
  await agentChecks(
    a,
    once(() => wideRuleSession(a)),
    [['wide-rule', ['kept']]]
  )
  await agentChecks(
    a,
    once(() => fullSession(a)),
    [
      ['full-rules', ['kept']],
      ['full-old-rules', ['kept']],
      ['full-note-once', ['kept']],
      ['full-session', ['kept']]
    ]
  )
}

// `upgrade` stands alone: it runs whatever happened before, on its own clock.
if (daemon.expected) {
  state.client?.process.stdin.end()
  await daemon.shutdown().catch(() => {})
}
daemon.expected = null
state.movedOn = true
// A check that ran out of time may have left an agent running; nothing it
// starts may reach the fixed port while `upgrade` runs.
await stopAll()
await check('upgrade', [], 10 * MINUTE, upgrade, { ownClock: true })
await check('upgrade-hooks', ['upgrade'], 2 * MINUTE, upgradeHooks, {
  ownClock: true
})
if (state.agents.includes(claude))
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
    ? `${state.oldVersion.text} shows agents no Golden Rules; give one from 1.20.0 on`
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
// The pages reader refuses a run with a session that is not in the plan.
await check('plan', [], MINUTE, () => {
  const keys = planned.map((p) => p.key)
  const others = Object.keys(manifest.data.outcomes).filter(
    (key) => !keys.includes(key)
  )
  need(!others.length, `sessions not in the plan: ${others.join(', ')}`)
})
// A planned session that never started (a check it needs failed) is skipped.
for (const { key } of planned)
  if (!manifest.data.outcomes[key]) manifest.ran(key, 'skipped')
finish(
  'complete',
  [...results].filter(([, r]) => r === 'FAIL').map(([name]) => name)
)
const count = (r) => [...results.values()].filter((x) => x === r).length
console.log(
  `${count('PASS')} passed, ${count('FAIL')} failed, ${count('SKIP')} skipped in ${Math.round((Date.now() - began) / 1000)}s`
)
if (count('FAIL') > 0 || options.keep) console.log(`logs are in ${saveLogs()}`)
else fs.rmSync(root, { recursive: true, force: true })
process.exit(count('FAIL') > 0 ? 1 : 0)
