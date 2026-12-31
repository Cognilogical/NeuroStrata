// Replaces the older program by the one under test, also during a session.
import fs from 'node:fs'
import path from 'node:path'
import {
  MINUTE,
  NEW,
  OLD,
  makeHome,
  marker,
  need,
  options,
  program,
  state,
  steadyText
} from './context.mjs'
import { claude, judge, runSession } from './agents.mjs'
import {
  Mcp,
  daemon,
  makeProject,
  readTask,
  records,
  saveMemory,
  sessionToken
} from './daemon.mjs'
import { clean, correctRule, firstAt, lateBy, noOldText } from './first.mjs'
import { changedField, stillLive, survived } from './program.mjs'
import { claimTurn } from './shared.mjs'

/** v1.19.1 writes storage_hygiene.buffer_pool_mb into every new config, and
 *  newer programs refuse that megabyte key on purpose. A user moves it to
 *  store.buffer_pool_bytes by hand when upgrading, so the test does the same. */
function migratePoolSetting(home) {
  const file = path.join(home, '.config/neurostrata/config.json')
  if (!fs.existsSync(file)) return
  const config = JSON.parse(fs.readFileSync(file, 'utf8'))
  const mb = config.storage_hygiene?.buffer_pool_mb
  if (mb === undefined) return
  delete config.storage_hygiene.buffer_pool_mb
  if (Number.isInteger(mb))
    config.store = { ...config.store, buffer_pool_bytes: mb * 1024 * 1024 }
  fs.writeFileSync(file, JSON.stringify(config, null, 2))
}

let upgraded

/** A project's hook and plugin files, with its own folder written as
 *  <project>, so two projects can be compared. */
function harnessFiles(projectDir, ns) {
  const found = {}
  const walk = (at) => {
    for (const e of fs.readdirSync(at, { withFileTypes: true })) {
      const full = path.join(at, e.name)
      if (e.isDirectory()) walk(full)
      else
        found[path.relative(projectDir, full)] = fs
          .readFileSync(full, 'utf8')
          .replaceAll(projectDir, '<project>')
          .replaceAll(ns, '<namespace>')
    }
  }
  for (const sub of ['.NeuroStrata/plugins', '.claude'])
    if (fs.existsSync(path.join(projectDir, sub)))
      walk(path.join(projectDir, sub))
  return found
}

/** The first line where `a` and `b` differ, shortened. */
function firstDifference(a, b) {
  const [x, y] = [a.split('\n'), b.split('\n')]
  const i = x.findIndex((line, k) => line !== y[k])
  const at = i < 0 ? x.length : i
  return `line ${at + 1}: ${JSON.stringify((x[at] ?? '').slice(0, 120))} vs ${JSON.stringify((y[at] ?? '').slice(0, 120))}`
}

/** After the new program first works in the project, its hook and plugin
 *  files are the ones it installs into a new project. */
export async function upgradeHooks() {
  need(upgraded, 'the upgrade project was not made')
  const { home, p } = upgraded
  const mcp = await Mcp.open(home, NEW)
  try {
    await mcp.call('neurostrata_get_snapshot', {
      namespace: p.ns,
      project_root: p.dir
    })
    const fresh = await makeProject(mcp, 'fresh', { harness: 'claude' })
    const [now, want] = [
      harnessFiles(p.dir, p.ns),
      harnessFiles(fresh.dir, fresh.ns)
    ]
    need(Object.keys(want).length > 0, 'the new program installed no hooks')
    for (const file of new Set([...Object.keys(now), ...Object.keys(want)]))
      need(
        now[file] === want[file],
        `${file} ${
          now[file] === undefined
            ? 'is missing'
            : want[file] === undefined
              ? 'is left from the older release'
              : `differs from a new install: ${firstDifference(now[file], want[file])}`
        }`
      )
  } finally {
    await mcp.close()
  }
}

/** A real Claude Code session in the upgraded project: its claim is held by
 *  its own session, which only working hooks can tell NeuroStrata. */
export async function upgradeSession() {
  need(upgraded, 'the upgrade project was not made')
  const { home, p } = upgraded
  const s = {}
  const mcp = await Mcp.open(home, NEW)
  const saved = state.HOME
  state.HOME = home
  try {
    const turns = [
      claimTurn(claude, p),
      async () => {
        s.claimed = await readTask(mcp, home, p)
        return { say: 'Done.' }
      }
    ]
    const session = await runSession(claude, p, turns, false, '-upgraded', {
      late: true
    })
    clean(session)
    need(s.claimed?.live, 'the task was not claimed')
    need(
      s.claimed.holder === sessionToken(session.id),
      "the claim is not held by the session's own id"
    )
  } finally {
    state.HOME = saved
    await mcp.close()
  }
}

/** Whether a plugin bundle is one that the program under test installs: it
 *  carries them as they are. A bundle that is gone or empty is none. */
const isNewBundle = (bundle) =>
  bundle.trim() !== '' &&
  fs.readFileSync(options.binary.source).includes(bundle)

/** The program and the rules a project's plugin files and session file hold. */
function installedState(p, harness) {
  const read = (file) => {
    try {
      return fs.readFileSync(path.join(p.dir, '.NeuroStrata', file), 'utf8')
    } catch {
      return ''
    }
  }
  return {
    gone: p.gone ?? [],
    bundle: read(`plugins/${harness}/dist/index.js`),
    file: read('active_session.json')
  }
}

/** Puts the program under test at `bin`, the way an installer does. */
function replaceProgram(bin) {
  const next = `${bin}.new`
  fs.copyFileSync(options.binary.source, next)
  fs.chmodSync(next, 0o755)
  fs.renameSync(next, bin)
}

/** The program is replaced by a newer one while an agent session is open, as
 *  an installer does it: same path, new file, daemon restarted. A second
 *  session then starts beside the older release's plugin files, and for an
 *  agent that may keep its plugin loaded a third one after the refresh. */
export async function upgradeWhileOpen(a) {
  const trouble = await a.installed.promise
  need(!trouble, trouble)
  const home = makeHome(`upgrade-open-${a.name}`)
  const bin = program(`installed-${a.name}`, options.old)
  const saved = {
    HOME: state.HOME,
    client: state.client,
    agentBin: state.agentBin,
    diagnose: state.diagnose
  }
  state.HOME = home
  state.agentBin = bin
  state.diagnose = { home, bin }
  state.client = await Mcp.open(home, bin)
  const late = { late: true }
  try {
    await daemon.adopt(home, bin)
    const [open, fresh] = [
      await makeProject(state.client, `${a.name}-open`, { harness: a.name }),
      await makeProject(state.client, `${a.name}-fresh`, { harness: a.name })
    ]
    // An agent's session start: the older release writes the rules to the
    // session file only when one asks for the snapshot.
    for (const p of [open, fresh]) await addRetiring(p)
    for (const p of [open, fresh])
      await state.client.call('neurostrata_get_snapshot', {
        namespace: p.ns,
        project_root: p.dir
      })
    /** Corrects the rule and looks, while the model is asked: a hook or
     *  plugin must bring the new text with the next request. */
    const correct = async (p, s, index) => {
      const word = marker('liverule')
      await retire(p)
      await correctRule(p, word, 'corrected after an upgrade')
      s.fixes.push({ at: index, word })
      return a.look(p, p.plain)
    }
    const claimAndCorrect = (p, s) => [
      claimTurn(a, p),
      async (index) => {
        s.at.claimed = index
        s.claimed = await readTask(state.client, home, p)
        s.afterClaim = installedState(p, a.name)
        return correct(p, s, index)
      },
      async () => {
        s.afterWrite = installedState(p, a.name)
        return a.look(p, p.plain)
      },
      { say: 'Done.' }
    ]
    const session = async (p, label, turns, s) =>
      Object.assign(await runSession(a, p, turns, false, label, late), s, {
        project: p
      })
    const one = { at: {}, rule: open.rule, fixes: [] }
    const opened = await session(
      open,
      '-upgrade-open',
      [
        () => a.look(open, open.plain),
        async (index) => {
          one.before = installedState(open, a.name)
          await state.client.close()
          await daemon.shutdown()
          replaceProgram(bin)
          migratePoolSetting(home)
          state.client = await Mcp.open(home, bin, MINUTE)
          await daemon.adopt(home, bin)
          one.upgraded = true
          return correct(open, one, index)
        },
        ...claimAndCorrect(open, one)
      ],
      one
    )
    need(one.upgraded, opened.trouble ?? 'no upgrade was made')
    const two = { at: {}, rule: fresh.rule, fixes: [] }
    two.before = installedState(fresh, a.name)
    const started = await session(
      fresh,
      '-upgrade-new',
      [
        () => a.look(fresh, fresh.plain),
        (index) => correct(fresh, two, index),
        ...claimAndCorrect(fresh, two)
      ],
      two
    )
    let restarted
    if (a.wholeList) {
      const words = [one.rule, ...one.fixes.map((f) => f.word)]
      restarted = await session(
        open,
        '-upgrade-restart',
        [() => a.look(open, open.plain), { say: 'Done.' }],
        { at: {}, rule: words.pop(), oldRules: words }
      )
    }
    return { opened, started, restarted }
  } finally {
    await state.client.close().catch(() => {})
    await daemon.shutdown().catch(() => {})
    ;({
      HOME: state.HOME,
      client: state.client,
      agentBin: state.agentBin,
      diagnose: state.diagnose
    } = saved)
  }
}

/** The claim replaced the older release's plugin files, and from then on a
 *  hook brings a corrected rule. */
function pluginReplaced(s, a) {
  judge(s, s.model.work.length > 0, 'the model was never asked')
  judge(s, s.claimed?.live, 'the task was not claimed')
  judge(s, s.before.bundle, 'the older release installed no plugin')
  judge(
    s,
    s.before.file.includes(s.rule),
    'the older release wrote no rule to the session file'
  )
  judge(
    s,
    s.afterClaim.bundle !== s.before.bundle,
    "the claim left the older release's plugin in place"
  )
  judge(
    s,
    isNewBundle(s.afterClaim.bundle),
    "after the claim the plugin is not the new program's"
  )
  judge(s, s.fixes.length === 2, 'the session ended before both corrections')
  // A running OpenCode need not load the new files; its restart does.
  if (!a.wholeList) broughtFix(s, a, s.fixes.at(-1))
  clean(s)
}

/** The request after a correction holds the new text, which none did
 *  before: an older copy in the conversation cannot stand in for it. */
function broughtFix(s, a, { at, word }) {
  judge(s, s.model.work[at + 1], 'no request followed a correction')
  judge(s, firstAt(s, word) === at + 1, lateBy(s, word, at + 1))
}

/** No request went without the rules, with the older plugin, across the
 *  change of program and with the new plugin. */
function neverWithoutRules(s, a) {
  judge(
    s,
    s.model.added(0, s.rule) > 0,
    'the first request, with the older plugin, held no rule'
  )
  judge(s, s.fixes.length === 2, 'the session ended before both corrections')
  for (const fix of s.fixes) broughtFix(s, a, fix)
  const words = [s.rule, ...s.fixes.map((f) => f.word)]
  s.model.work.forEach((_, i) => {
    const current = s.fixes.filter((f) => f.at < i).length
    const n = words.map((word) => s.model.added(i, word))
    // Where hook text stays in the conversation, an earlier copy counts and
    // the older texts stay too.
    judge(
      s,
      a.wholeList
        ? n.every((k, w) => k === (w === current ? 1 : 0))
        : n[current] > 0,
      `request ${i} held the rule and its corrections ${n.join(', ')} times`
    )
  })
}

/** A second pinned rule, for `retire`. */
export async function addRetiring(p) {
  const word = marker('rule')
  const id = await saveMemory(state.client, p, 'rule', steadyText(word), {
    metadata: { pinned: true }
  })
  p.retiring = { id, word }
}

/** Archives that rule: no write may leave it in the session file. */
export async function retire(p) {
  if (p.gone) return
  await state.client.call('neurostrata_archive_memory', {
    namespace: p.ns,
    id: p.retiring.id
  })
  p.gone = [p.retiring.word]
}

/** Judges the session file of an upgraded project after a write. It holds the
 *  current rules for a start without the daemon and for an older plugin that
 *  still runs: the current rule, the last of `words`, once, and none that is
 *  replaced or retired. The write also drops an older daemon's list of which
 *  rule each line was. */
function rightLines({ file, gone }, words, when) {
  need(file, `${when} the session file is empty or gone`)
  const active = JSON.parse(file)
  const { golden_rules: lines } = active
  need(
    Array.isArray(lines) && lines.every((line) => typeof line === 'string'),
    `${when} the session file has no list of rule lines an older plugin can read`
  )
  const current = lines.filter((line) => line.includes(words.at(-1)))
  need(
    current.length === 1 && current[0].startsWith('[rule] '),
    `${when} the session file's list holds the current rule ${current.length} times, or not as a rule`
  )
  need(
    !words.slice(0, -1).some((word) => file.includes(word)),
    `${when} the session file still holds a replaced rule`
  )
  need(
    !gone.some((word) => file.includes(word)),
    `${when} the session file still holds a retired rule`
  )
  need(
    !('golden_rule_sources' in active),
    `${when} the session file still holds the list of sources`
  )
}

export const upgradeChecks = {
  'upgrade-open': ({ opened }, a) => pluginReplaced(opened, a),
  'upgrade-open-rules': ({ opened }, a) => neverWithoutRules(opened, a),
  'upgrade-new': ({ started }, a) => pluginReplaced(started, a),
  'upgrade-new-rules': ({ started }, a) => neverWithoutRules(started, a),
  'upgrade-lines'({ opened, started }) {
    for (const s of [opened, started]) {
      const both = [s.rule, s.project.retiring.word]
      judge(
        s,
        both.every((word) => s.before.file.includes(word)),
        'it did not hold both rules to begin with'
      )
      judge(s, s.afterWrite, 'the session ended too soon')
      const words = [s.rule, ...s.fixes.map((f) => f.word)]
      rightLines(s.afterClaim, words.slice(0, -1), 'after the claim')
      rightLines(s.afterWrite, words, 'after the next write')
    }
  },
  'upgrade-restart'({ restarted: s }) {
    judge(s, s.model.work.length > 0, 'the model was never asked')
    s.model.work.forEach((_, i) => {
      const n = s.model.added(i, s.rule)
      judge(s, n === 1, `request ${i} held the current rule ${n} times`)
    })
    for (const word of s.oldRules) noOldText(s, 0, word)
    clean(s)
  }
}

/** The first snapshot puts the new plugin where Hermes looks for one, and
 *  takes away what the older release installed for Hermes. */
async function newHermesPlugin(p) {
  await state.client.call('neurostrata_get_snapshot', {
    namespace: p.ns,
    project_root: p.dir
  })
  const at = (...parts) => path.join(p.dir, ...parts)
  const plugin = (file) => at('.hermes/plugins/neurostrata', file)
  for (const file of ['plugin.yaml', '__init__.py', 'dist/bridge.mjs'])
    need(fs.existsSync(plugin(file)), `the snapshot installed no ${file}`)
  need(
    isNewBundle(fs.readFileSync(plugin('dist/bridge.mjs'), 'utf8')),
    "the Hermes plugin is not the new program's"
  )
  for (const old of [
    '.hermes/plugins/neurostrata.json',
    '.NeuroStrata/plugins/hermes/dist/index.js'
  ])
    need(!fs.existsSync(at(old)), `the older release's ${old} is still there`)
}

/** The session file after an upgrade, for the plugins no session here runs:
 *  only the program under test reads and writes the files. */
export async function upgradeFiles() {
  const home = makeHome('upgrade-files')
  const bin = program('installed-files', options.old)
  const saved = {
    HOME: state.HOME,
    client: state.client,
    diagnose: state.diagnose
  }
  state.HOME = home
  state.diagnose = { home, bin }
  state.client = await Mcp.open(home, bin)
  try {
    await daemon.adopt(home, bin)
    const projects = []
    for (const harness of ['hermes', 'openclaw']) {
      const p = await makeProject(state.client, `${harness}-files`, { harness })
      await addRetiring(p)
      await state.client.call('neurostrata_get_snapshot', {
        namespace: p.ns,
        project_root: p.dir
      })
      const before = installedState(p, harness)
      need(before.bundle, `the older release installed no ${harness} plugin`)
      need(
        before.file.includes(p.rule) && before.file.includes(p.retiring.word),
        `the older release wrote no rule for ${harness}`
      )
      projects.push({ p, harness, before })
    }
    await state.client.close()
    await daemon.shutdown()
    replaceProgram(bin)
    migratePoolSetting(home)
    state.client = await Mcp.open(home, bin, MINUTE)
    await daemon.adopt(home, bin)
    for (const { p, harness, before } of projects) {
      const word = marker('liverule')
      const words = [p.rule, word]
      // Archiving is the first write. Judged before the correction, which
      // would hide a refresh that only a new text brings.
      await retire(p)
      const now = installedState(p, harness)
      if (harness === 'hermes') {
        // The older plugin is no longer shipped, so no write refreshes it.
        rightLines(now, [p.rule], `${harness}: after the first write`)
        await correctRule(p, word, 'corrected after an upgrade')
        await newHermesPlugin(p)
        const last = installedState(p, harness)
        rightLines(last, words, `${harness}: after the snapshot`)
        continue
      }
      need(
        now.bundle !== before.bundle,
        `the first write left the older ${harness} plugin in place`
      )
      need(
        isNewBundle(now.bundle),
        `after the first write the ${harness} plugin is not the new program's`
      )
      rightLines(now, [p.rule], `${harness}: after the first write`)
      await correctRule(p, word, 'corrected after an upgrade')
      const later = installedState(p, harness)
      need(
        isNewBundle(later.bundle),
        `after the next write the ${harness} plugin is not the new program's`
      )
      rightLines(later, words, `${harness}: after the next write`)
    }
  } finally {
    await state.client.close().catch(() => {})
    await daemon.shutdown().catch(() => {})
    ;({
      HOME: state.HOME,
      client: state.client,
      diagnose: state.diagnose
    } = saved)
  }
}

export async function upgrade() {
  need(
    state.oldVersion.ok,
    `the older release's --version: ${state.oldVersion.text}`
  )
  // Without both versions the release order is not known.
  need(state.newVersion.ok, `--version: ${state.newVersion.text}`)
  const home = makeHome('upgrade-home')
  let mcp = await Mcp.open(home, OLD)
  await daemon.adopt(home, OLD)
  state.diagnose = { home, bin: OLD }
  // The older release installs its Claude Code hooks into this project.
  const p = await makeProject(mcp, 'upgrade', { harness: 'claude' })
  upgraded = { home, p }
  p.note = marker('note')
  await mcp.call('neurostrata_task_update', {
    id: p.taskId,
    namespace: p.ns,
    note: `Smoke note ${p.note}`
  })
  const was = await records(home, p)
  await mcp.close()
  await daemon.shutdown()
  migratePoolSetting(home)
  state.diagnose = { home, bin: NEW }
  mcp = await Mcp.open(home, NEW)
  await daemon.adopt(home, NEW)
  // Read the rows before the tool reads below, which count as accesses.
  const now = await records(home, p)
  for (const what of Object.keys(was))
    need(
      survived(was[what], now[what]),
      `the ${what} changed: ${changedField(was[what], now[what])}`
    )
  await stillLive(mcp, p)
  await mcp.call(
    'neurostrata_get_memory',
    { id: p.ruleId, namespace: p.ns },
    p.rule
  )
  await mcp.call(
    'neurostrata_get_memory',
    { id: p.factId, namespace: p.ns },
    p.fact
  )
  await mcp.close()
}
