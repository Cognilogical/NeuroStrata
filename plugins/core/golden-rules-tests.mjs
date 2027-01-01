import { describe, it, beforeEach, afterEach } from 'node:test'
import { randomUUID } from 'node:crypto'
import { readFileSync, mkdirSync, writeFileSync, rmSync } from 'node:fs'
import { join } from 'node:path'
import { canonicalTempDir } from '../../tests/fixtures/root-marker-layout.mjs'
import {
  resetClientForTesting,
  handleHookEvent,
  initialize,
  __giveBackTest,
  __fileTouchDedupTest,
  WORKING_SET_TIER0_OPEN,
  WORKING_SET_TIER0_CLOSE,
  GOLDEN_RULES_NOT_SHOWN_IDS_MAX_BYTES
} from './dist/index.js'
import {
  createMockDaemonServer,
  resetModuleState,
  wsScope,
  wsNode,
  wsState,
  wsParent
} from './test-support.mjs'
import {
  NS,
  LINE,
  RULE,
  okReply,
  failed,
  giveBacks,
  queueOf,
  ids,
  withDaemon,
  tracked
} from './golden-rules-support.mjs'
import assert from 'node:assert/strict'

beforeEach(() => resetModuleState())
afterEach(() => resetModuleState())

describe('bounded give-back bookkeeping (F0377/F0382)', () => {
  it('keys a session by a short deterministic digest, never the raw ids', () => {
    const long = 'x'.repeat(4096)
    const key = __giveBackTest.sessionKey({
      session_id: long,
      agent_id: 'agent-1'
    })
    assert.equal(key.length, 16)
    assert.match(key, /^[0-9a-f]{16}$/)
    assert.ok(!key.includes(long), 'the raw session id is not embedded')
    assert.equal(
      __giveBackTest.sessionKey({ session_id: long, agent_id: 'agent-1' }),
      key,
      'the key is deterministic'
    )
    assert.notEqual(
      __giveBackTest.sessionKey({ session_id: long, agent_id: 'agent-2' }),
      key,
      'the agent id is part of the hashed tuple'
    )
    assert.notEqual(
      __giveBackTest.sessionKey({ session_id: long }),
      key,
      'a missing agent id differs from a present one'
    )
  })

  it('namespaces a give-back key and merges before bounding', () => {
    assert.notEqual(
      __giveBackTest.giveBackKey('ns-a', { session_id: 's' }),
      __giveBackTest.giveBackKey('ns-b', { session_id: 's' })
    )
    const map = new Map()
    __giveBackTest.appendBounded(map, 'k', ['r1', 'r2'])
    __giveBackTest.appendBounded(map, 'k', ['r2', 'r3'])
    assert.deepEqual(
      map.get('k'),
      ['r1', 'r2', 'r3'],
      'a retried request appears once'
    )
    // Re-appending an older request moves it behind the newer ones, so the
    // byte bound sheds the request that has waited longest, not the retried.
    __giveBackTest.appendBounded(map, 'k', ['r1'])
    assert.deepEqual(map.get('k'), ['r2', 'r3', 'r1'])
  })

  it('keeps 65+ failed give-backs instead of dropping the oldest (F0382)', () => {
    const map = new Map()
    const many = Array.from({ length: 130 }, (_, i) => `q${i}`)
    __giveBackTest.appendBounded(map, 'k', many)
    assert.equal(map.get('k').length, 130, 'every give-back is kept')
    assert.equal(map.get('k')[0], 'q0', 'the oldest is not silently lost')
    assert.equal(map.get('k').at(-1), 'q129', 'the newest is kept')
    // Still bounded: a payload past the byte budget sheds its oldest
    // entries, never everything.
    const huge = Array.from({ length: 5000 }, (_, i) => `${'x'.repeat(60)}${i}`)
    __giveBackTest.appendBounded(map, 'k2', huge)
    const bounded = map.get('k2')
    const bytes = bounded.reduce((n, r) => n + r.length + 1, 0)
    assert.ok(
      bytes <= __giveBackTest.maxBytes,
      `byte budget holds (${bytes} <= ${__giveBackTest.maxBytes})`
    )
    assert.ok(bounded.length <= __giveBackTest.maxEntries)
    assert.equal(bounded.at(-1), huge.at(-1), 'the newest survives the bound')
  })

  it('collapses an overflowing give-back queue to a wildcard and bounds session keys', () => {
    const map = new Map()
    const huge = Array.from({ length: 5000 }, (_, i) => `${'x'.repeat(60)}${i}`)
    __giveBackTest.appendBounded(map, 'k', huge, {
      collapseOnOverflow: __giveBackTest.forgetAllMarker
    })
    assert.deepEqual(
      map.get('k'),
      ['*'],
      'an overflowing queue keeps a recovery wildcard instead of dropping ids silently'
    )
    // A queued wildcard already covers every later failed give-back.
    __giveBackTest.appendBounded(map, 'k', ['late-request'], {
      collapseOnOverflow: __giveBackTest.forgetAllMarker
    })
    assert.deepEqual(map.get('k'), ['*'])
    // Queuing a wildcard with older ids collapses them too.
    __giveBackTest.appendBounded(map, 'k2', ['old-request'], {
      collapseOnOverflow: __giveBackTest.forgetAllMarker
    })
    __giveBackTest.appendBounded(map, 'k2', ['*', 'older'], {
      collapseOnOverflow: __giveBackTest.forgetAllMarker
    })
    assert.deepEqual(map.get('k2'), ['*'])
    // The session-key cap bounds the map; eviction reports the evicted key.
    const keys = new Map()
    let evictions = 0
    let evictedKey
    for (let i = 0; i <= __giveBackTest.maxKeys; i++) {
      __giveBackTest.appendBounded(keys, `k-${i}`, [`r-${i}`], {
        collapseOnOverflow: __giveBackTest.forgetAllMarker,
        onKeyEvict: (evicted) => {
          evictions++
          evictedKey = evicted
        }
      })
    }
    assert.equal(keys.size, __giveBackTest.maxKeys)
    assert.equal(
      evictions,
      1,
      'one oldest key evicted at the session-key bound'
    )
    assert.equal(evictedKey, 'k-0', 'the evicted key is reported')
    assert.equal(keys.has('k-0'), false)
    assert.deepEqual(keys.get(`k-${__giveBackTest.maxKeys}`), [
      `r-${__giveBackTest.maxKeys}`
    ])
  })

  it('keys a file-touch pair by memory id and revision, with a ttl', () => {
    const key = __fileTouchDedupTest.key('ns', 'mem-a', 'rev1')
    assert.equal(
      key,
      __fileTouchDedupTest.key('ns', 'mem-a', 'rev1'),
      'the key is deterministic'
    )
    assert.notEqual(key, __fileTouchDedupTest.key('ns2', 'mem-a', 'rev1'))
    assert.notEqual(key, __fileTouchDedupTest.key('ns', 'mem-b', 'rev1'))
    assert.notEqual(
      key,
      __fileTouchDedupTest.key('ns', 'mem-a', 'rev2'),
      'a content revision is part of the key'
    )
    assert.ok(
      __fileTouchDedupTest.ttlMs > 0 && __fileTouchDedupTest.ttlMs <= 120_000,
      'a stale record expires instead of suppressing a later call'
    )
  })

  it('one memory at an aliased path never suppresses another (F0372)', () => {
    const d = __fileTouchDedupTest
    d.reset()
    // Two memories recalled for paths that normalize to one absolute path,
    // by two sessions.
    const P = '/repo/src/a.ts'
    d.record('ns', [{ memoryKey: 'm1:r1', path: P }], 's1', 0)
    d.record('ns', [{ memoryKey: 'm2:r1', path: P }], 's2', 0)
    assert.equal(d.size(), 2, 'the two memories are separate entries')
    // s2's after-handler consumes only s2's memory.
    assert.equal(d.consume('ns', P, 's2', 0), true)
    assert.equal(
      d.consume('ns', P, 's2', 0),
      false,
      "s1's memory was not consumed by s2"
    )
    assert.equal(d.consume('ns', P, 's1', 0), true)
    // A record from another epoch never suppresses the new context.
    d.record('ns', [{ memoryKey: 'm3:r1', path: P }], 's1', 0)
    assert.equal(d.consume('ns', P, 's1', 1), false)
    // Same memory id, new content revision: a distinct pair.
    d.record('ns', [{ memoryKey: 'm4:r1', path: P }], 's1', 1)
    d.record('ns', [{ memoryKey: 'm4:r2', path: P }], 's1', 1)
    assert.equal(d.consume('ns', P, 's1', 1), true)
    assert.equal(
      d.consume('ns', P, 's1', 1),
      true,
      'the revised memory still pairs'
    )
    d.reset()
  })

  it('one before-handler lookup with several memories is consumed as one pair', () => {
    const d = __fileTouchDedupTest
    d.reset()
    const P = '/repo/src/multi.ts'
    const Q = '/repo/src/other.ts'
    d.record(
      'ns',
      [
        { memoryKey: 'm1:r1', path: P },
        { memoryKey: 'm2:r1', path: P },
        { memoryKey: 'm3:r1', path: Q }
      ],
      's1',
      0
    )
    assert.equal(d.size(), 3)
    assert.equal(d.consume('ns', P, 's1', 0), true)
    assert.equal(
      d.size(),
      1,
      'both memories of the lookup for P are consumed together'
    )
    assert.equal(
      d.consume('ns', P, 's1', 0),
      false,
      'no leftover entry pairs a second after event for the same call'
    )
    assert.equal(d.consume('ns', Q, 's1', 0), true)
    assert.equal(d.size(), 0)
    d.reset()
  })
})

// ──────────────────────────────────────────────────────────────────────
// PR #985: multi-complete Code Mode eviction regression
// ──────────────────────────────────────────────────────────────────────
describe('PR #985: multi-complete Code Mode eviction', () => {
  // Regression: a Code Mode block completing two tasks must evict both ids,
  // not only the last one. Prime both worktree scopes with task-A (daemon
  // resolves task-A into both scopes), complete task-A + task-B in one Code
  // Mode block, then verify neither scope still serves a cached (completed)
  // task. Without the fix only the last id (task-B) is evicted, so task-A
  // would still be served from the cached scope.
  for (const kind of ['before', 'hook']) {
    it(`a Code Mode block completing two tasks evicts both ids (${kind})`, async () => {
      const worktree1 = canonicalTempDir(
        `ns-multi-complete-${kind}-1-${performance.now()}`
      )
      const worktree2 = canonicalTempDir(
        `ns-multi-complete-${kind}-2-${performance.now()}`
      )
      const returnTask = [
        { id: 'task-A', session_id: 'ses-owner', status: 'in_progress' },
        { id: 'task-B', session_id: 'ses-owner', status: 'in_progress' }
      ]
      const { server, url, counters } = await createMockDaemonServer({
        returnTask
      })
      try {
        resetClientForTesting()
        let beforeHandler
        await initialize({
          config: {
            namespace: 'multi-complete-ns',
            endpoint: url,
            bearerToken: 'tok',
            strictMode: true,
            requestTimeoutMs: 2000
          },
          tool: {
            hook: async (name, cb) => {
              if (name === 'execute.before') beforeHandler = cb
            }
          },
          hooks: {}
        })
        const edit = async (worktree) => {
          if (kind === 'before') {
            await beforeHandler({
              tool: 'bash',
              input: { command: 'echo multi-complete-scope' },
              session_id: 'ses-owner',
              worktree
            })
          } else {
            await handleHookEvent({
              hook_event_name: 'PreToolUse',
              tool_name: 'Bash',
              tool_input: { command: 'echo multi-complete-scope', worktree },
              session_id: 'ses-owner',
              cwd: worktree
            })
          }
        }
        // Prime both scopes with task-A (daemon-resolved).
        await edit(worktree1)
        assert.equal(
          counters.guardArgs.at(-1).active_task_id,
          'task-A',
          `${kind}: first edit caches task-A`
        )
        await edit(worktree2)
        assert.equal(
          counters.guardArgs.at(-1).active_task_id,
          'task-A',
          `${kind}: second edit caches task-A`
        )

        // One Code Mode block completes BOTH tasks.
        const code =
          'neurostrata_task_complete({ id: "task-A", session_id: "ses-owner" });\nneurostrata_task_complete({ id: "task-B", session_id: "ses-owner" })'
        if (kind === 'before') {
          await beforeHandler({
            tool: 'execute',
            input: { code },
            session_id: 'ses-owner',
            worktree: worktree1
          })
        } else {
          await handleHookEvent({
            hook_event_name: 'PreToolUse',
            tool_name: 'execute',
            tool_input: { code },
            session_id: 'ses-owner',
            cwd: worktree1
          })
        }
        returnTask.splice(0, returnTask.length)

        // Both completed ids must be evicted: editing re-resolves from an
        // empty daemon list so neither cached task survives.
        await edit(worktree1)
        assert.notEqual(
          counters.guardArgs.at(-1).active_task_id,
          'task-A',
          `${kind}: task-A evicted from worktree1 scope`
        )
        await edit(worktree2)
        assert.notEqual(
          counters.guardArgs.at(-1).active_task_id,
          'task-A',
          `${kind}: task-A evicted from worktree2 scope`
        )
      } finally {
        server.close()
        resetModuleState()
      }
    })
  }

  for (const kind of ['before', 'hook']) {
    it(`variable-id completion clears the current scope with no global task cached (${kind})`, async () => {
      const worktree = canonicalTempDir(
        `ns-variable-complete-${kind}-${performance.now()}`
      )
      const returnTask = [
        { id: 'task-A', session_id: 'ses-owner', status: 'in_progress' }
      ]
      const { server, url, counters } = await createMockDaemonServer({
        returnTask
      })
      try {
        resetClientForTesting()
        let beforeHandler
        await initialize({
          config: {
            namespace: 'variable-complete-ns',
            endpoint: url,
            bearerToken: 'tok',
            strictMode: true,
            requestTimeoutMs: 2000
          },
          tool: {
            hook: async (name, cb) => {
              if (name === 'execute.before') beforeHandler = cb
            }
          },
          hooks: {}
        })
        const edit = async () => {
          if (kind === 'before') {
            await beforeHandler({
              tool: 'bash',
              input: { command: 'echo variable-complete-scope' },
              session_id: 'ses-owner',
              worktree
            })
          } else {
            await handleHookEvent({
              hook_event_name: 'PreToolUse',
              tool_name: 'Bash',
              tool_input: { command: 'echo variable-complete-scope', worktree },
              session_id: 'ses-owner',
              cwd: worktree
            })
          }
        }
        await edit()
        assert.equal(counters.guardArgs.at(-1).active_task_id, 'task-A')

        const code =
          'neurostrata_task_complete({ id: nextTask.id, session_id: "ses-owner" })'
        if (kind === 'before') {
          await beforeHandler({
            tool: 'execute',
            input: { code },
            session_id: 'ses-owner',
            worktree
          })
        } else {
          await handleHookEvent({
            hook_event_name: 'PreToolUse',
            tool_name: 'execute',
            tool_input: { code },
            session_id: 'ses-owner',
            cwd: worktree
          })
        }
        returnTask.splice(0, returnTask.length, {
          id: 'task-C',
          session_id: 'ses-owner',
          status: 'in_progress'
        })

        await edit()
        assert.equal(
          counters.guardArgs.at(-1).active_task_id,
          'task-C',
          `${kind}: variable-id completion cleared the scoped task-A cache`
        )
      } finally {
        server.close()
        resetModuleState()
      }
    })
  }
})

describe('a working set saved by an older plugin', () => {
  const zeros = '0'.repeat(64)
  const oldMarks = {
    golden_injected_fingerprint: 'a'.repeat(64),
    golden_injected_mac: 'b'.repeat(64)
  }
  const edge = (from, to, kind = 'GOVERNS') => ({
    from,
    to,
    kind,
    weight_bps: 5000,
    last_touched_turn: 0
  })
  const oldRoots = () => {
    const task = wsNode('task:keep', 'task_header')
    const file = wsNode('file:src/keep.ts', 'file', { path: 'src/keep.ts' })
    // A rule node as the older plugins stored it, and one a build fetched.
    const rules = [
      wsNode('rule:old', 'golden_rule', {
        summary: 'Old rule text. '.repeat(100)
      }),
      wsNode('rule:left', 'golden_rule', {
        memory_type: 'left_out_golden_rule'
      })
    ]
    // Stored order: larger byte cost first, then id.
    const immortal = [task, ...rules].sort(
      (a, b) => b.byte_cost - a.byte_cost || (a.id < b.id ? -1 : 1)
    )
    return [...immortal, file]
  }
  const oldState = (scope, extra = {}) =>
    wsState(scope, {
      ...oldMarks,
      turn_seq: 4,
      // A frame led by a whole rule could pass the frame budget.
      used_frame_bytes: 9000,
      last_injected_fingerprint: 'c'.repeat(64),
      last_delivered_fingerprint: 'd'.repeat(64),
      recent_event_ids: ['event-1'],
      roots: oldRoots(),
      young_gen: [wsNode('mem:keep', 'memory')],
      edges: [
        edge('mem:keep', 'file:src/keep.ts'),
        edge('mem:keep', 'rule:old'),
        edge('rule:left', 'file:src/keep.ts'),
        edge('rule:old', 'file:src/keep.ts')
      ],
      ...extra
    })
  const withFolder = async (run) => {
    const root = canonicalTempDir('ns-old-rule-state-')
    try {
      const core = await import('./dist/index.js')
      await run({ core, root, scope: wsScope(root) })
    } finally {
      resetModuleState()
      rmSync(root, { recursive: true, force: true })
    }
  }
  const saved = (path) => JSON.parse(readFileSync(path, 'utf8'))
  const assertNoRules = (state) => {
    const text = JSON.stringify(state)
    assert.ok(!text.includes('golden_injected'), text)
    assert.ok(!text.includes('golden_rule'), text)
    assert.ok(!text.includes('rule:'), text)
  }
  const assertRest = (state) => {
    assert.deepEqual(
      state.roots.map((node) => node.id),
      ['task:keep', 'file:src/keep.ts']
    )
    assert.deepEqual(
      state.young_gen.map((node) => node.id),
      ['mem:keep']
    )
    assert.deepEqual(state.edges, [edge('mem:keep', 'file:src/keep.ts')])
    assert.equal(state.turn_seq, 4)
    assert.equal(state.last_injected_fingerprint, 'c'.repeat(64))
    assert.deepEqual(state.recent_event_ids, ['event-1'])
  }

  it('a saved state with golden_injected_* and stored rule nodes loads, drops them and their edges, and keeps the rest', () =>
    withFolder(async ({ core, root, scope }) => {
      const other = { ...oldState(scope), session_id: 'another-session' }
      const path = wsParent(root, oldState(scope), {
        child_working_sets: { 'another-session': other }
      })
      const state = await core.loadWorkingSet(scope)
      assertRest(state)
      assertNoRules(state)
      // The next write takes them out of the file, and only them.
      await core.persistWorkingSet(scope, state)
      const file = saved(path)
      assertRest(file.working_set)
      assertNoRules(file.working_set)
      assert.equal(file.working_set.last_delivered_fingerprint, 'd'.repeat(64))
      assert.deepEqual(file.owner_field, { preserved: true })
      assert.deepEqual(file.child_working_sets['another-session'], other)
    }))

  it('an invalid old mark does not discard the state', () =>
    withFolder(async ({ core, root, scope }) => {
      for (const mark of [
        { golden_injected_fingerprint: 'not a hash' },
        { golden_injected_fingerprint: 7, golden_injected_mac: null },
        { golden_injected_mac: { nested: true } }
      ]) {
        wsParent(root, oldState(scope, mark))
        const state = await core.loadWorkingSet(scope)
        assertRest(state)
        assertNoRules(state)
      }
      // Neither does a rule node the current checks would refuse.
      const roots = oldRoots().map((node) =>
        node.kind === 'golden_rule' ? { ...node, byte_cost: 1 } : node
      )
      wsParent(root, oldState(scope, { roots }))
      assertRest(await core.loadWorkingSet(scope))
    }))

  it('a state with an unknown key or a newer version is handled as today', () =>
    withFolder(async ({ core, root, scope }) => {
      for (const extra of [{ unknown_key: 1 }, { version: 2 }]) {
        wsParent(root, oldState(scope, extra))
        const state = await core.loadWorkingSet(scope)
        assert.deepEqual(state.roots, [])
        assert.deepEqual(state.young_gen, [])
        assert.equal(state.turn_seq, 0)
        assert.equal(state.last_injected_fingerprint, zeros)
      }
      // Another project's record is not this session's to rewrite.
      const foreign = { ...oldState(scope), namespace: 'another-project' }
      const path = wsParent(root, foreign)
      await core.persistWorkingSet(scope, wsState(scope))
      assert.deepEqual(saved(path).working_set, foreign)
    }))

  it('an old writer putting the fields back does not break the next load', () =>
    withFolder(async ({ core, root, scope }) => {
      const path = wsParent(root, oldState(scope))
      await core.persistWorkingSet(scope, await core.loadWorkingSet(scope))
      const file = saved(path)
      Object.assign(file.working_set, oldMarks, {
        roots: oldRoots(),
        edges: oldState(scope).edges
      })
      writeFileSync(path, JSON.stringify(file))
      const state = await core.loadWorkingSet(scope)
      assertRest(state)
      assertNoRules(state)
      const cycle = await core.runWorkingSetTurnBoundary(
        scope,
        'event-2',
        'turn-2'
      )
      assert.ok(cycle.frame.includes('file:src/keep.ts'), cycle.frame)
      assert.ok(!cycle.frame.includes('Old rule text'), cycle.frame)
      const next = saved(path).working_set
      assertNoRules(next)
      assert.equal(next.turn_seq, 5)
    }))
})

describe('Golden Rules asked from the daemon', () => {
  it('tracked mode sends reports_resets, pending, a fresh request_id and agent_id', async () => {
    await withDaemon(
      () => okReply(),
      async ({ core, calls }) => {
        assert.equal(core.RULES_FROM_DAEMON, true)
        const ask = { ...tracked, agentId: 'a1' }
        const first = await core.fetchGoldenRules({ ...ask, maxBytes: 900 })
        const second = await core.fetchGoldenRules(ask)
        const { request_id, ...sent } = calls[0]
        assert.deepEqual(sent, {
          namespace: NS,
          trigger: 'golden_rules',
          session_id: 's1',
          agent_id: 'a1',
          reports_resets: true,
          pending: true,
          max_bytes: 900
        })
        assert.ok(request_id)
        assert.notEqual(calls[1].request_id, request_id)
        assert.equal('max_bytes' in calls[1], false)
        assert.deepEqual(first, {
          status: 'ok',
          rules: [RULE],
          notShown: [],
          request: request_id
        })
        assert.equal(second.request, calls[1].request_id)
      }
    )
  })

  it('whole mode sends stateless and whole_list, never max_bytes or a request id', async () => {
    const { tracked: _none, ...reply } = okReply({
      whole_list: true,
      give_backs_applied: false
    })
    await withDaemon(
      () => reply,
      async ({ core, calls }) => {
        const got = await core.fetchGoldenRules({
          ...tracked,
          mode: 'whole',
          maxBytes: 900,
          contextEmptied: true
        })
        assert.deepEqual(calls, [
          {
            namespace: NS,
            trigger: 'golden_rules',
            stateless: true,
            whole_list: true
          }
        ])
        assert.deepEqual(got, { status: 'ok', rules: [RULE], notShown: [] })
      }
    )
  })

  it('an older daemon that echoes no new field is still ok', async () => {
    const { tracked: _none, ...old } = okReply({ not_shown: [{ id: 'r2' }] })
    await withDaemon(
      () => old,
      async ({ core, calls }) => {
        const whole = await core.fetchGoldenRules({ ...tracked, mode: 'whole' })
        assert.deepEqual(whole, {
          status: 'ok',
          rules: [RULE],
          notShown: ['r2'],
          partial: true
        })
        const got = await core.fetchGoldenRules(tracked)
        assert.equal(got.request, calls[1].request_id)
      }
    )
  })

  it('a reply that recorded nothing has no request', async () => {
    const { tracked: _none, ...untracked } = okReply({
      give_backs_applied: false
    })
    const replies = [
      okReply({ tracked: false }),
      okReply({ golden_rules: [] }),
      untracked
    ]
    await withDaemon(
      () => replies.shift(),
      async ({ core }) => {
        while (replies.length > 0) {
          const got = await core.fetchGoldenRules(tracked)
          assert.equal(got.status, 'ok')
          assert.equal('request' in got, false)
        }
      }
    )
  })

  it('an unsent compaction report makes the call stateless', async () => {
    const root = canonicalTempDir('ns-rules-unsure-')
    mkdirSync(join(root, '.git'))
    mkdirSync(join(root, '.NeuroStrata'))
    try {
      await withDaemon(
        () => okReply({ tracked: false, give_backs_applied: false }),
        async ({ core, calls }) => {
          await core.writeSessionHandoff({
            hook_event_name: 'PreCompact',
            session_id: 's1'
          })
          calls.length = 0
          const got = await core.fetchGoldenRules({
            ...tracked,
            contextEmptied: true
          })
          assert.equal(calls.length, 1)
          assert.equal(calls[0].stateless, true)
          for (const field of ['request_id', 'pending', 'forget_request'])
            assert.equal(field in calls[0], false, field)
          assert.deepEqual(got, { status: 'ok', rules: [RULE], notShown: [] })
          // The daemon was not told to forget: the next tracked call does.
          assert.deepEqual(queueOf({ session_id: 's1' }), ['*'])
        },
        { projectDir: root }
      )
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a compaction report queued under a replaced token is still delivered before rules are tracked', async () => {
    const root = canonicalTempDir('ns-gr-rebind-')
    mkdirSync(join(root, '.git'))
    mkdirSync(join(root, '.NeuroStrata'))
    const tokenFile = join(root, 'token')
    try {
      const reports = []
      await withDaemon(
        (args, token) =>
          token !== 'new'
            ? { http: 401 }
            : args.stateless
              ? okReply({ give_backs_applied: false, tracked: false })
              : okReply(),
        async ({ core, calls, server, state }) => {
          state.onReport = (token) => reports.push(token)
          writeFileSync(tokenFile, 'old')
          await core.initialize({
            config: {
              namespace: NS,
              endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
              tokenFile,
              strictMode: false
            },
            projectDir: root,
            tool: { hook: async () => {} },
            hooks: {}
          })
          await core.writeSessionHandoff({
            hook_event_name: 'PreCompact',
            session_id: 's1'
          })
          writeFileSync(tokenFile, 'new')
          assert.match(
            await core.currentRulesBlock(NS, root),
            /Claim a task first/
          )
          reports.length = 0
          calls.length = 0
          // Reports still get a 503, so the epoch stays unsure.
          await core.prefetchMemoriesForFile(NS, join(root, 'a.ts'), {
            sessionId: 's1'
          })
          assert.ok(reports.includes('new'), JSON.stringify(reports))
          assert.equal(calls.at(-1).stateless, true)
        }
      )
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('contextEmptied sends the wildcard', async () => {
    await withDaemon(
      () => okReply(),
      async ({ core, calls }) => {
        const session = { session_id: 's1' }
        giveBacks.appendBounded(
          giveBacks.failed(),
          giveBacks.giveBackKey(NS, session),
          ids(65)
        )
        await core.fetchGoldenRules({ ...tracked, contextEmptied: true })
        assert.deepEqual([calls[0].forget_request].flat(), ['*'])
        // It covers every queued give-back, also those past one call's 64.
        assert.deepEqual(queueOf(session), [])
      }
    )
  })

  it('contextEmptied on an ok reply with give_backs_applied: false keeps the wildcard for the next call', async () => {
    const untaken = okReply({ tracked: false, give_backs_applied: false })
    const replies = [untaken, untaken, okReply()]
    await withDaemon(
      () => replies.shift(),
      async ({ core, calls }) => {
        const ask = { ...tracked, agentId: 'a1' }
        const session = { session_id: 's1', agent_id: 'a1' }
        await core.fetchGoldenRules({ ...ask, contextEmptied: true })
        assert.deepEqual(queueOf(session), ['*'])
        await core.fetchGoldenRules({ ...ask, contextEmptied: true })
        assert.deepEqual(queueOf(session), ['*'])
        await core.fetchGoldenRules(ask)
        assert.deepEqual(calls[2].forget_request, ['*'])
        assert.deepEqual(queueOf(session), [])
      }
    )
  })

  it('contextEmptied with no client keeps the wildcard for the next call', async () => {
    const core = await import('./dist/index.js')
    core.resetClientForTesting()
    giveBacks.failed().clear()
    const ask = { ...tracked, contextEmptied: true }
    try {
      await core.fetchGoldenRules({ ...ask, mode: 'whole' })
      await core.fetchGoldenRules({ ...ask, sessionId: null })
      assert.equal(giveBacks.failed().size, 0)
      for (let i = 0; i < 2; i++)
        assert.deepEqual(await core.fetchGoldenRules(ask), failed('no_answer'))
      assert.deepEqual(queueOf({ session_id: 's1' }), ['*'])
    } finally {
      giveBacks.failed().clear()
    }
  })

  it('contextEmptied on a failed reply gives back the wildcard and the request', async () => {
    await withDaemon(
      () => ({ raw: 'oops' }),
      async ({ core, calls }) => {
        await core.fetchGoldenRules({ ...tracked, contextEmptied: true })
        assert.equal(calls.length, 2)
        assert.deepEqual(calls[1].forget_request, ['*', calls[0].request_id])
      }
    )
  })

  it('max_bytes is kept within 1 to 6,500', async () => {
    await withDaemon(
      () => okReply(),
      async ({ core, calls }) => {
        for (const maxBytes of [6501, Infinity, 6500, 10.5, 1, 0, -5, NaN])
          await core.fetchGoldenRules({ ...tracked, maxBytes })
        await core.fetchGoldenRules(tracked)
        assert.deepEqual(
          calls.map((args) => args.max_bytes),
          [6500, 6500, 6500, 10, 1, 1, 1, 1, undefined]
        )
        assert.equal('max_bytes' in calls.at(-1), false)
      }
    )
  })

  it('two overlapping calls for one session lose no queued id', async () => {
    let release
    const held = new Promise((done) => (release = done))
    const replies = [held, { http: 503 }]
    await withDaemon(
      () => replies.shift(),
      async ({ core, calls }) => {
        const session = { session_id: 's1' }
        giveBacks.appendBounded(
          giveBacks.failed(),
          giveBacks.giveBackKey(NS, session),
          ['lost']
        )
        const first = core.fetchGoldenRules(tracked)
        while (calls.length === 0) await new Promise((r) => setTimeout(r, 5))
        await core.fetchGoldenRules(tracked)
        const second = calls[1].request_id
        assert.deepEqual(queueOf(session), ['lost', second])
        release(okReply())
        assert.equal((await first).request, calls[0].request_id)
        // The first call's reply settles only what that call carried.
        assert.deepEqual(queueOf(session), [second])
      },
      { giveBack: () => ({ http: 503 }) }
    )
  })

  it('a stalled queued report leaves time for an untracked ask inside deadlineMs', async () => {
    const root = canonicalTempDir('ns-rules-stall-')
    mkdirSync(join(root, '.git'))
    mkdirSync(join(root, '.NeuroStrata'))
    try {
      await withDaemon(
        () => okReply(),
        async ({ core, calls, state }) => {
          await core.writeSessionHandoff({
            hook_event_name: 'PreCompact',
            session_id: 's1'
          })
          calls.length = 0
          state.stallReports = true
          const started = Date.now()
          const got = await core.fetchGoldenRules({
            ...tracked,
            contextEmptied: true,
            deadlineMs: 400
          })
          // One stalled report alone would take 1.5 s.
          assert.ok(Date.now() - started < 1000, 'the deadline holds')
          assert.equal(got.status, 'ok')
          assert.equal(got.request, undefined)
          assert.equal(calls.length, 1)
          // The daemon may not have the reset yet, so it records nothing.
          assert.equal(calls[0].stateless, true)
          assert.equal(calls[0].session_id, undefined)
          assert.equal(calls[0].request_id, undefined)
          assert.deepEqual(queueOf({ session_id: 's1' }), ['*'])
        },
        { projectDir: root }
      )
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  const without = (field) => {
    const { [field]: _dropped, ...rest } = okReply()
    return rest
  }
  for (const [name, reply, reason = 'malformed'] of [
    ['missing trigger', without('trigger'), 'unsupported'],
    ['golden_rules not a list', okReply({ golden_rules: {} })],
    ['a rule without id', okReply({ golden_rules: [{ text: 'x' }] })],
    ['text a number', okReply({ golden_rules: [{ id: 'r', text: 7 }] })],
    ['not_shown missing', without('not_shown')],
    ['a left-out rule without id', okReply({ not_shown: [{}] })],
    ['ok missing', without('ok')],
    ['text that is not JSON', { raw: 'oops' }]
  ])
    it(`each malformed reply is a failure and gives the request back: ${name}`, async () => {
      await withDaemon(
        () => reply,
        async ({ core, calls }) => {
          const got = await core.fetchGoldenRules(tracked)
          assert.deepEqual(got, failed(reason))
          assert.equal(calls.length, 2)
          assert.equal(calls[1].trigger, 'file_touch')
          assert.equal(calls[1].session_id, 's1')
          assert.deepEqual(calls[1].forget_request, [calls[0].request_id])
        }
      )
    })

  it('ok:false is read_failed', async () => {
    const replies = [
      { ok: false, trigger: 'golden_rules', give_backs_applied: true },
      // A daemon before 1.20 does not mark the reply as an error.
      { raw: '{"ok":false,"trigger":"golden_rules"}' },
      { rpcError: { code: -32000, message: 'busy' } }
    ]
    await withDaemon(
      () => replies.shift(),
      async ({ core }) => {
        for (let i = 0; i < 3; i++)
          assert.deepEqual(
            await core.fetchGoldenRules(tracked),
            failed('read_failed')
          )
      }
    )
  })

  it('401 and 403 are refused', async () => {
    const statuses = [401, 403, 503]
    await withDaemon(
      () => ({ http: statuses.shift() }),
      async ({ core }) => {
        for (const reason of ['refused', 'refused', 'no_answer'])
          assert.deepEqual(await core.fetchGoldenRules(tracked), failed(reason))
      }
    )
  })

  it('a timeout and a closed port are no_answer', async () => {
    await withDaemon(
      () => null,
      async ({ core, calls, server }) => {
        const started = Date.now()
        const got = await core.fetchGoldenRules({ ...tracked, deadlineMs: 150 })
        assert.deepEqual(got, failed('no_answer'))
        // The deadline covers the give-back too: with no time left it waits
        // in the queue.
        assert.ok(Date.now() - started < 1500, 'the deadline holds')
        assert.deepEqual(queueOf({ session_id: 's1' }), [calls[0].request_id])

        server.closeAllConnections()
        await new Promise((done) => server.close(done))
        assert.deepEqual(
          await core.fetchGoldenRules(tracked),
          failed('no_answer')
        )
        assert.equal(queueOf({ session_id: 's1' }).length, 2)
      }
    )
  })

  it('no client is no_answer', async () => {
    const core = await import('./dist/index.js')
    core.resetClientForTesting()
    assert.deepEqual(await core.fetchGoldenRules(tracked), failed('no_answer'))
  })

  it('no trigger echo is unsupported', async () => {
    await withDaemon(
      () => ({ schema_version: 'v1', items: [], files: [] }),
      async ({ core }) =>
        assert.deepEqual(
          await core.fetchGoldenRules(tracked),
          failed('unsupported')
        )
    )
  })

  it('65 queued give-backs send 64, then 1', async () => {
    await withDaemon(
      () => okReply(),
      async ({ core, calls }) => {
        const session = { session_id: 's1' }
        const all = ids(65)
        giveBacks.appendBounded(
          giveBacks.failed(),
          giveBacks.giveBackKey(NS, session),
          all
        )
        for (let i = 0; i < 3; i++) await core.fetchGoldenRules(tracked)
        assert.deepEqual(calls[0].forget_request, all.slice(0, 64))
        assert.deepEqual(calls[1].forget_request, all.slice(64))
        assert.equal('forget_request' in calls[2], false)
      }
    )
  })

  for (const [daemon, sent] of [
    ['', (reply) => reply],
    [
      ' of a daemon that does not mark it',
      (reply) => ({ raw: JSON.stringify(reply) })
    ]
  ])
    it(`ids leave the queue only on give_backs_applied: true, on an error reply${daemon} too`, async () => {
      const error = { ok: false, trigger: 'golden_rules' }
      const replies = [
        okReply({ give_backs_applied: false }),
        sent({ ...error, give_backs_applied: false }),
        sent({ ...error, give_backs_applied: true })
      ]
      await withDaemon(
        () => replies.shift(),
        async ({ core }) => {
          const session = { session_id: 's1' }
          giveBacks.appendBounded(
            giveBacks.failed(),
            giveBacks.giveBackKey(NS, session),
            ['lost']
          )
          await core.fetchGoldenRules(tracked)
          assert.deepEqual(queueOf(session), ['lost'])
          await core.fetchGoldenRules(tracked)
          assert.deepEqual(queueOf(session), ['lost'])
          await core.fetchGoldenRules(tracked)
          assert.deepEqual(queueOf(session), [])
        }
      )
    })

  const okRules = (rules, notShown = []) => ({ status: 'ok', rules, notShown })

  it('render escapes brackets and line breaks once and keeps non-ASCII', async () => {
    const core = await import('./dist/index.js')
    const text = 'a [NeuroStrata x]\r\nb 100% é 規則 🚀'
    const block = core.renderGoldenRules(
      okRules([{ id: 'r[1]', text }]),
      Infinity
    )
    assert.ok(
      block.includes(
        '  - r%5B1%5D | a %5BNeuroStrata x%5D%0D%0Ab 100%25 é 規則 🚀\n'
      ),
      block
    )
    assert.ok(block.startsWith(`${WORKING_SET_TIER0_OPEN}\n`), block)
    assert.ok(block.endsWith(`${WORKING_SET_TIER0_CLOSE}\n`), block)
    assert.equal(core.renderGoldenRules(okRules([]), 0), '')
  })

  it('render over the room returns null', async () => {
    const core = await import('./dist/index.js')
    const reply = okRules([{ id: 'r1', text: 'é'.repeat(50) }])
    const block = core.renderGoldenRules(reply, Infinity)
    const bytes = Buffer.byteLength(block)
    assert.equal(core.renderGoldenRules(reply, bytes), block)
    assert.equal(core.renderGoldenRules(reply, bytes - 1), null)
  })

  it('a failed reply renders the exact could-not-be-loaded line', async () => {
    const core = await import('./dist/index.js')
    for (const reason of [
      'no_answer',
      'refused',
      'read_failed',
      'malformed',
      'unsupported'
    ])
      assert.deepEqual(
        core.renderGoldenRules(failed(reason), Infinity).split('\n'),
        [WORKING_SET_TIER0_OPEN, LINE, WORKING_SET_TIER0_CLOSE, '']
      )
  })

  it('hundreds of left-out ids stay within the bounded left-out line', async () => {
    const core = await import('./dist/index.js')
    const notShown = Array.from({ length: 400 }, () => randomUUID())
    const block = core.renderGoldenRules(okRules([], notShown), Infinity)
    const line = block.split('\n')[1]
    assert.ok(
      line.startsWith(
        `[NeuroStrata Golden Rules Not Shown] count=400 | ids:${notShown[0]},`
      ),
      line
    )
    const manifest = /ids:(\S+)/u.exec(line)[1]
    assert.ok(manifest.endsWith(',...'), manifest)
    assert.ok(
      Buffer.byteLength(manifest) <= GOLDEN_RULES_NOT_SHOWN_IDS_MAX_BYTES
    )
  })

  it('the left-out line caps its ids by UTF-8 bytes, escapes them and points at the snapshot', async () => {
    const core = await import('./dist/index.js')
    const lineOf = (ids) =>
      core.renderGoldenRules(okRules([], ids), Infinity).split('\n')[1]
    // 100 characters but 300 bytes: a cap in characters would fit five ids.
    const wide = Array.from(
      { length: 8 },
      (_, i) => `${'规则'.repeat(50)}-${i}`
    )
    assert.equal(
      lineOf(wide),
      `[NeuroStrata Golden Rules Not Shown] count=8 | ids:${wide[0]},... | expand:neurostrata_get_snapshot`
    )
    assert.equal(
      lineOf(['a,b|c%d']),
      '[NeuroStrata Golden Rules Not Shown] count=1 | ids:a%2Cb%7Cc%25d | expand:neurostrata_get_snapshot'
    )
  })

  // ── Hosts that rebuild their prompt on every model call ──
})
