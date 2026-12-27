import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync, rmSync, mkdirSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { canonicalTempDir } from '../../tests/fixtures/root-marker-layout.mjs'
import plugin, { NeuroStrataMCPClient } from './dist/index.js'
import {
  handoffDaemon,
  openStreamSession,
  resetModuleState,
  settle
} from './test-support.mjs'

test('an opencode session sees its new handoff in the first call after a compaction', async () => {
  const daemon = await handoffDaemon({ delay: 100 })
  const root = canonicalTempDir('ns-opencode-compact-handoff-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const here = { directory: root }
    const sessionHooks = new Map()
    let compact
    const asked = new Promise((r) => (compact = r))
    let read
    const compacted = new Promise((r) => (read = r))
    let close
    const open = new Promise((r) => (close = r))
    await plugin.setup({
      directory: root,
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: {
        subscribe: () => ({
          async *[Symbol.asyncIterator]() {
            yield {
              type: 'session.created',
              data: { sessionID: 'ses_h', location: here }
            }
            await asked
            yield {
              type: 'session.compaction.ended',
              data: { sessionID: 'ses_h', reason: 'auto', location: here }
            }
            read()
            await open
          }
        })
      }
    })
    const context = async (sessionID) => {
      const event = { sessionID, system: [], messages: [] }
      await sessionHooks.get('context')(event)
      return JSON.stringify(event.system)
    }
    let system = ''
    for (let i = 0; i < 100 && !system.includes('BEFORE'); i++) {
      system = await context('ses_h')
      await new Promise((r) => setTimeout(r, 20))
    }
    assert.match(system, /BEFORE/)
    compact()
    await compacted
    // The very first call after the compaction, while the daemon is still
    // answering, and every later one.
    for (let i = 0; i < 2; i++) {
      system = await context('ses_h')
      assert.match(system, /\[NeuroStrata Handoffs\]/)
      assert.match(system, /AFTER/)
      assert.doesNotMatch(system, /BEFORE/)
    }
    assert.doesNotMatch(await context('ses_o'), /AFTER/)
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id, r.reason, r.folder]),
      [
        ['start', 'ses_h', undefined, root],
        ['compact', 'ses_h', 'auto', root],
        ['start', 'ses_h', 'compact', root]
      ]
    )
    close()
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode without an event stream shows the handoff after a compaction', async () => {
  const daemon = await handoffDaemon()
  const root = canonicalTempDir('ns-opencode-compact-hook-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const sessionHooks = new Map()
    await plugin.setup({
      directory: root,
      session: {
        hook: (name, fn) => sessionHooks.set(name, fn),
        get: async ({ sessionID }) => {
          if (sessionID === 'ses_unknown') throw new Error('lookup failed')
          return {
            id: sessionID,
            ...(sessionID === 'ses_child' ? { parentID: 'ses_h' } : {})
          }
        }
      },
      tool: { hook() {} },
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      }
    })
    await sessionHooks.get('compaction')({ sessionID: 'ses_h' })
    const event = { sessionID: 'ses_h', system: [], messages: [] }
    await sessionHooks.get('context')(event)
    assert.match(JSON.stringify(event.system), /AFTER/)
    // A subagent, or a session the host cannot place, starts nothing.
    await sessionHooks.get('compaction')({ sessionID: 'ses_child' })
    await sessionHooks.get('compaction')({ sessionID: 'ses_unknown' })
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id, r.reason]),
      [
        ['compact', 'ses_h', undefined],
        ['start', 'ses_h', 'compact'],
        ['compact', 'ses_child', undefined],
        ['compact', 'ses_unknown', undefined]
      ]
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a first call that beats the compaction event waits for it', async () => {
  const state = { delay: 0 }
  const daemon = await handoffDaemon({ state })
  const root = canonicalTempDir('ns-opencode-compact-race-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  let oc
  try {
    oc = await openStreamSession(daemon, root)
    const { send, compacting, context } = oc
    send('session.created', { sessionID: 'ses_h' })
    let system = ''
    for (let i = 0; i < 100 && !system.includes('BEFORE'); i++) {
      system = await context('ses_h')
      await new Promise((r) => setTimeout(r, 20))
    }
    // OpenCode runs the hook, publishes the end and asks for the next call's
    // context without waiting for the plugin to read the event.
    await compacting('ses_h')
    const first = context('ses_h')
    await new Promise((r) => setTimeout(r, 100))
    send('session.compaction.ended', { sessionID: 'ses_h', reason: 'auto' })
    system = await first
    assert.match(system, /AFTER/)
    assert.doesNotMatch(system, /BEFORE/)

    // A failed compaction wrote no note: the wait ends and the last stays.
    await compacting('ses_h')
    let asked = Date.now()
    const failed = context('ses_h')
    send('session.compaction.failed', { sessionID: 'ses_h', reason: 'auto' })
    assert.match(await failed, /AFTER/)
    assert.ok(Date.now() - asked < 1000, `${Date.now() - asked} ms`)

    // An event that is late holds the call up for 3 s. No call shows the
    // handoff that may be old until the event comes and brings the new one.
    await compacting('ses_h')
    asked = Date.now()
    system = await context('ses_h')
    const held = Date.now() - asked
    assert.ok(held > 2500 && held < 4500, `${held} ms`)
    assert.doesNotMatch(system, /AFTER/)
    assert.doesNotMatch(await context('ses_h'), /AFTER/)
    send('session.compaction.ended', { sessionID: 'ses_h', reason: 'auto' })
    await settle(daemon.reports, 5)
    // The daemon has the start; its answer may still be on the way.
    for (let i = 0; i < 100; i++) {
      system = await context('ses_h')
      if (system.includes('AFTER')) break
      await new Promise((r) => setTimeout(r, 20))
    }
    assert.match(system, /AFTER 2/)
    assert.doesNotMatch(system, /AFTER 1/)

    // A daemon that does not answer holds the call up for 3 s at most.
    state.hang = true
    await compacting('ses_h')
    send('session.compaction.ended', { sessionID: 'ses_h', reason: 'auto' })
    asked = Date.now()
    system = await context('ses_h')
    const waited = Date.now() - asked
    assert.ok(waited < 4500, `${waited} ms`)
    assert.doesNotMatch(system, /BEFORE|AFTER/)
  } finally {
    daemon.close()
    await oc?.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode with a stream starts nothing for a session the host cannot place', async () => {
  const daemon = await handoffDaemon()
  const root = canonicalTempDir('ns-opencode-compact-unplaced-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  let oc
  try {
    oc = await openStreamSession(daemon, root, {
      get: async ({ sessionID }) => {
        if (sessionID === 'ses_lost') throw new Error('lookup failed')
        return { id: sessionID }
      }
    })
    for (const sessionID of ['ses_lost', 'ses_h']) {
      await oc.compacting(sessionID)
      oc.send('session.compaction.ended', { sessionID })
    }
    await settle(daemon.reports, 3)
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id]),
      [
        ['compact', 'ses_lost'],
        ['compact', 'ses_h'],
        ['start', 'ses_h']
      ]
    )
  } finally {
    daemon.close()
    await oc?.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a stream that breaks before the compaction event still brings the handoff', async () => {
  const daemon = await handoffDaemon()
  const root = canonicalTempDir('ns-opencode-compact-broken-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const oc = await openStreamSession(daemon, root)
    oc.send('session.created', { sessionID: 'ses_h' })
    await settle(daemon.reports, 1)
    await oc.compacting('ses_h')
    await oc.close()
    const system = await oc.context('ses_h')
    assert.match(system, /AFTER/)
    assert.doesNotMatch(system, /BEFORE/)
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a stream that closes during the compaction hook reports once, and only its own folder', async () => {
  const daemon = await handoffDaemon()
  const root = canonicalTempDir('ns-opencode-compact-once-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    let answer
    const placed = new Promise((r) => (answer = r))
    let lookups = 0
    const oc = await openStreamSession(daemon, root, {
      get: async ({ sessionID }) => {
        if (sessionID === 'ses_h') {
          lookups++
          await placed
        }
        return { id: sessionID }
      }
    })
    oc.send('session.created', {
      sessionID: 'ses_x',
      location: { directory: tmpdir() }
    })
    await oc.compacting('ses_x')
    const hook = oc.compacting('ses_h')
    await oc.close()
    answer()
    await hook
    await settle(daemon.reports, 2)
    await new Promise((r) => setTimeout(r, 200))
    assert.equal(lookups, 1)
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id]),
      [
        ['compact', 'ses_h'],
        ['start', 'ses_h']
      ]
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a slow first start does not bring the old handoff back', async () => {
  const daemon = await handoffDaemon({ delay: 1100 })
  const root = canonicalTempDir('ns-opencode-compact-slow-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  let oc
  try {
    oc = await openStreamSession(daemon, root)
    for (const sessionID of ['ses_h', 'ses_a', 'ses_b'])
      oc.send('session.created', { sessionID })
    oc.send('session.compaction.ended', { sessionID: 'ses_h' })
    await new Promise((r) => setTimeout(r, 50))
    // The first start is answered during this wait, which then runs out.
    assert.doesNotMatch(await oc.context('ses_h'), /BEFORE/)
    let system = ''
    for (let i = 0; i < 60 && !system.includes('AFTER'); i++) {
      await new Promise((r) => setTimeout(r, 100))
      system = await oc.context('ses_h')
      assert.doesNotMatch(system, /BEFORE/)
    }
    assert.match(system, /AFTER/)
  } finally {
    daemon.close()
    await oc?.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a compaction while the closed stream still sends is reported by the hook', async () => {
  const daemon = await handoffDaemon({ delay: 300 })
  const root = canonicalTempDir('ns-opencode-compact-closed-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const oc = await openStreamSession(daemon, root)
    oc.send('session.created', { sessionID: 'ses_h' })
    await settle(daemon.reports, 1)
    await oc.close()
    await oc.compacting('ses_h')
    assert.match(await oc.context('ses_h'), /AFTER/)
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: an old stream that ends late leaves a newer one in charge', async () => {
  const daemon = await handoffDaemon({ delay: 300 })
  const root = canonicalTempDir('ns-opencode-compact-newer-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  let newer
  try {
    const older = await openStreamSession(daemon, root)
    older.send('session.created', { sessionID: 'ses_h' })
    await settle(daemon.reports, 1)
    newer = await openStreamSession(daemon, root)
    await older.close()
    await new Promise((r) => setTimeout(r, 500))
    const hook = newer.compacting('ses_h')
    newer.send('session.compaction.ended', { sessionID: 'ses_h' })
    await hook
    await newer.context('ses_h')
    await new Promise((r) => setTimeout(r, 700))
    assert.equal(daemon.reports.filter((r) => r.kind === 'compact').length, 1)
  } finally {
    daemon.close()
    await newer?.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

for (const outcome of ['ended', 'failed'])
  test(`opencode: an old stream that ends during a compaction leaves it to the newer one (${outcome})`, async () => {
    const daemon = await handoffDaemon()
    const root = canonicalTempDir('ns-opencode-compact-takeover-')
    mkdirSync(join(root, '.git'))
    mkdirSync(join(root, '.NeuroStrata'))
    let newer
    try {
      const older = await openStreamSession(daemon, root)
      older.send('session.created', {
        sessionID: 'ses_kid',
        parentID: 'ses_other',
        location: { directory: tmpdir() }
      })
      await new Promise((r) => setTimeout(r, 50))
      newer = await openStreamSession(daemon, root)
      await newer.compacting('ses_h')
      await older.close()
      await new Promise((r) => setTimeout(r, 200))
      assert.deepEqual(daemon.reports, [])
      newer.send(`session.compaction.${outcome}`, { sessionID: 'ses_h' })
      // A subagent only the old stream saw start, moved here.
      newer.send('session.compaction.ended', { sessionID: 'ses_kid' })
      newer.send('session.deleted', { sessionID: 'ses_kid' })
      await settle(daemon.reports, outcome === 'ended' ? 3 : 1)
      await new Promise((r) => setTimeout(r, 200))
      assert.deepEqual(
        daemon.reports.map((r) => [r.kind, r.session_id, r.recall_only]),
        [
          ...(outcome === 'ended'
            ? [
                ['compact', 'ses_h', undefined],
                ['start', 'ses_h', undefined]
              ]
            : []),
          ['compact', 'ses_kid', true]
        ]
      )
    } finally {
      daemon.close()
      await newer?.close()
      resetModuleState()
      rmSync(root, { recursive: true, force: true })
    }
  })

/** The kinds of the reports queued in `root`, and a wait for a condition. */
function queueWatch(daemon, root) {
  const file = join(root, '.NeuroStrata', 'active_session.json')
  const queued = () => {
    try {
      const { pending_events } = JSON.parse(readFileSync(file, 'utf8'))
      return (pending_events ?? []).map((e) => e.body.kind)
    } catch {
      // Not an empty queue: the file is missing or can't be read.
      return undefined
    }
  }
  const until = async (done) => {
    for (let i = 0; i < 200 && !done(); i++)
      await new Promise((r) => setTimeout(r, 20))
    assert.ok(done(), JSON.stringify([queued(), daemon.reports]))
  }
  return { queued, until }
}

test('opencode: a start queued before a compaction does not bring the old handoff back', async () => {
  const state = { delay: 0, refuses: () => true }
  const daemon = await handoffDaemon({ state })
  const root = canonicalTempDir('ns-opencode-compact-queued-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  const { queued, until } = queueWatch(daemon, root)
  let oc
  try {
    oc = await openStreamSession(daemon, root)
    oc.send('session.created', { sessionID: 'ses_h' })
    await until(() => queued()?.length === 1)
    await oc.compacting('ses_h')
    oc.send('session.compaction.ended', { sessionID: 'ses_h' })
    await until(() => queued()?.length === 3)
    assert.deepEqual(queued(), ['start', 'compact', 'start'])
    // The daemon is back, but does not take the compaction yet.
    state.refuses = (report) => report.kind === 'compact'
    oc.send('session.created', { sessionID: 'ses_o' })
    await until(() => daemon.reports.length === 1 && queued()?.length === 3)
    assert.doesNotMatch(await oc.context('ses_h'), /BEFORE/)
    state.refuses = undefined
    oc.send('session.created', { sessionID: 'ses_p' })
    await until(() => queued()?.length === 0)
    assert.match(await oc.context('ses_h'), /AFTER 1/)
  } finally {
    daemon.close()
    await oc?.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a flush begun before a compaction does not bring the old handoff back', async () => {
  let refused = 0
  const state = { delay: 0, refuses: () => ++refused }
  const daemon = await handoffDaemon({ state })
  const root = canonicalTempDir('ns-opencode-compact-flush-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  const { queued, until } = queueWatch(daemon, root)
  let oc
  try {
    oc = await openStreamSession(daemon, root)
    oc.send('session.created', { sessionID: 'ses_x' })
    oc.send('session.created', { sessionID: 'ses_h' })
    // The second report stops at the first, which is refused again.
    await until(() => queued()?.length === 2 && refused === 2)
    await new Promise((r) => setTimeout(r, 50))
    // Another call's flush read the queue and waits on ses_x.
    let release
    const held = new Promise((r) => (release = r))
    state.refuses = undefined
    state.holds = () => held
    const flush = new NeuroStrataMCPClient({
      endpoint: daemon.endpoint,
      token: 't'
    }).flushSessionEvents(root)
    await until(() => daemon.reports.length === 1)
    state.refuses = () => true
    await oc.compacting('ses_h')
    oc.send('session.compaction.ended', { sessionID: 'ses_h' })
    // The compaction's own sends stop at ses_x, refused as before.
    let seen = 0
    state.refuses = () => ++seen
    await until(() => queued()?.length === 4 && seen === 2)
    state.refuses = (report) => report.kind === 'compact'
    state.holds = undefined
    release()
    assert.equal(await flush, true)
    assert.deepEqual(
      daemon.reports.map((r) => r.session_id),
      ['ses_x', 'ses_h']
    )
    assert.doesNotMatch(await oc.context('ses_h'), /BEFORE/)
  } finally {
    daemon.close()
    await oc?.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: overlapping flushes of one compaction keep its new handoff', async () => {
  let refused = 0
  const state = { delay: 0, refuses: () => ++refused }
  const daemon = await handoffDaemon({ state })
  const root = canonicalTempDir('ns-opencode-compact-overlap-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  const { queued, until } = queueWatch(daemon, root)
  const flush = () =>
    new NeuroStrataMCPClient({
      endpoint: daemon.endpoint,
      token: 't'
    }).flushSessionEvents(root)
  let oc
  try {
    oc = await openStreamSession(daemon, root)
    await oc.compacting('ses_h')
    oc.send('session.compaction.ended', { sessionID: 'ses_h' })
    await until(() => queued()?.length === 2 && refused === 2)
    await new Promise((r) => setTimeout(r, 50))
    // Both flushes send the compaction; the second one's answer comes last.
    let release
    const held = new Promise((r) => (release = r))
    state.refuses = (report) => report.kind === 'start'
    state.holds = () => (daemon.reports.length === 2 ? held : undefined)
    const flushes = [flush(), flush()]
    await until(() => daemon.reports.length === 2)
    // The first one's start is refused, the second one's is taken.
    assert.equal(await Promise.race(flushes), false)
    state.refuses = undefined
    release()
    assert.deepEqual((await Promise.all(flushes)).sort(), [false, true])
    assert.deepEqual(queued(), [])
    assert.match(await oc.context('ses_h'), /AFTER/)
  } finally {
    daemon.close()
    await oc?.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: calls that wait for the same compaction share one time limit', async () => {
  const state = { delay: 0 }
  const daemon = await handoffDaemon({ state })
  const root = canonicalTempDir('ns-opencode-compact-shared-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  let oc
  try {
    oc = await openStreamSession(daemon, root)
    await oc.compacting('ses_h')
    const began = Date.now()
    const first = oc.context('ses_h')
    await new Promise((r) => setTimeout(r, 1500))
    const second = oc.context('ses_h')
    const waited = await Promise.all(
      [first, second].map((call) => call.then(() => Date.now() - began))
    )
    for (const took of waited)
      assert.ok(took >= 2900 && took < 4000, `waited ${took} ms`)
  } finally {
    daemon.close()
    await oc?.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: an event that comes during the wait does not hold up a second call', async () => {
  const daemon = await handoffDaemon({ state: { hang: true } })
  const root = canonicalTempDir('ns-opencode-compact-onewait-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  let oc
  try {
    oc = await openStreamSession(daemon, root)
    await oc.compacting('ses_h')
    const first = oc.context('ses_h')
    await new Promise((r) => setTimeout(r, 1000))
    oc.send('session.compaction.ended', { sessionID: 'ses_h' })
    await first
    const asked = Date.now()
    await oc.context('ses_h')
    assert.ok(Date.now() - asked < 500, `${Date.now() - asked} ms`)
  } finally {
    daemon.close()
    await oc?.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a start still unanswered when the stream closes does not replace the new handoff', async () => {
  const state = { delay: 800 }
  const daemon = await handoffDaemon({ state })
  const root = canonicalTempDir('ns-opencode-compact-order-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const oc = await openStreamSession(daemon, root)
    oc.send('session.created', { sessionID: 'ses_h' })
    await settle(daemon.reports, 1)
    state.delay = 0
    await oc.close()
    await oc.compacting('ses_h')
    assert.match(await oc.context('ses_h'), /AFTER/)
    await new Promise((r) => setTimeout(r, 1000))
    const system = await oc.context('ses_h')
    assert.match(system, /AFTER/)
    assert.doesNotMatch(system, /BEFORE/)
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: one failed parent lookup does not cost later compactions their handoff', async () => {
  const daemon = await handoffDaemon()
  const root = canonicalTempDir('ns-opencode-compact-retry-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  let oc
  try {
    let lookups = 0
    oc = await openStreamSession(daemon, root, {
      get: async ({ sessionID }) => {
        if (++lookups === 1) throw new Error('lookup failed')
        return { id: sessionID }
      }
    })
    for (let i = 0; i < 2; i++) {
      await oc.compacting('ses_h')
      oc.send('session.compaction.ended', { sessionID: 'ses_h' })
      await settle(daemon.reports, i + 1)
    }
    await settle(daemon.reports, 3)
    assert.deepEqual(
      daemon.reports.map((r) => r.kind),
      ['compact', 'compact', 'start']
    )
    assert.match(await oc.context('ses_h'), /AFTER 2/)
  } finally {
    daemon.close()
    await oc?.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})
