import { describe, it, beforeEach, afterEach, mock } from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import { randomUUID } from 'node:crypto'
import {
  readFileSync,
  mkdirSync,
  writeFileSync,
  rmSync,
  mkdtempSync,
  existsSync,
  copyFileSync,
  symlinkSync,
  lstatSync,
  renameSync,
  statSync,
  utimesSync,
  readdirSync,
  realpathSync
} from 'node:fs'
import { tmpdir, homedir } from 'node:os'
import { join, isAbsolute, relative, resolve, dirname, sep } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import {
  execFileSync as execFileSyncTop,
  spawn,
  spawnSync
} from 'node:child_process'

import {
  buildLayout,
  canonicalTempDir,
  fixtureMismatches,
  insideGit,
  under,
  writeMarker
} from '../../tests/fixtures/root-marker-layout.mjs'
import {
  refusedGet,
  trackedRules
} from '../../tests/fixtures/golden-rules-daemon.mjs'
import {
  sessionReportCall,
  sessionReportReply
} from '../../tests/fixtures/hook-runner-daemon.mjs'
import {
  resolveConfig,
  findRootMarker,
  readHarnessConfig,
  resolveHookProjectDir,
  resolveProjectRoot,
  findProjectRoot,
  discoverProjectNamespace,
  inspectCodeModeExecution,
  prefetchMemoriesForFile,
  confirmPrefetchDelivery,
  restorePrefetchDelivery,
  formatFileTouchRecallBlock,
  getTrackingState,
  resetClientForTesting,
  handleHookEvent,
  hookReplyWritten,
  deferHookReplyConfirmation,
  handleClaudeHookEvent,
  buildSubagentContextHeader,
  injectSubagentPrompt,
  extractRepoFilePaths,
  resolveActiveTaskFromDaemon,
  createHarnessPlugin,
  initialize,
  TOOL_CLASSIFICATION,
  isFileTouchTool,
  isMutatingTool,
  isSubagentTool,
  isSubagentEvent,
  isCodeExecTool,
  adapterStatus,
  pendingRecallBlocks,
  pendingRecallByCall,
  prefetchMemoriesForFiles,
  formatFileTouchRecallBlocks,
  pendingPrefetchCountForTesting,
  pendingPrefetchCountForSessionForTesting,
  pendingPrefetchRefusalCountForTesting,
  pendingPrefetchLimitsForTesting,
  seedOversizePendingPrefetchForTesting,
  extractFilePaths,
  PREFETCH_MAX_CHARS,
  sessionContextHandler,
  persistInjectionMarks,
  recordSessionParent,
  sessionOwnParent,
  readActiveTaskId,
  sessionCompactionHandler,
  extractToolName,
  currentSessionEpoch,
  incrementSessionEpoch,
  resetSessionEpoch,
  extractTurnCandidates,
  postTurnCandidates,
  extractConceptualBridges,
  persistConceptualBridges,
  mutateSessionFileLocked,
  __sessionFileLockTest,
  __giveBackTest,
  __fileTouchDedupTest,
  DAEMON_MEMORY_ADVICE_MARKER,
  resetAdvisoryStateForTesting,
  extractDaemonMemoryAdvisory,
  daemonTokenPath,
  addSessionWorktree,
  isSessionScopedTool,
  stampHarnessSessionId,
  WORKING_SET_MAX_FRAME_BYTES,
  WORKING_SET_MAX_IDLE_TURNS,
  WORKING_SET_STUB_MAX_BYTES,
  WORKING_SET_MAX_ROOTS,
  WORKING_SET_MAX_YOUNG_GEN,
  WORKING_SET_MAX_STUBS,
  WORKING_SET_MAX_TOOL_STUBS,
  WORKING_SET_MAX_TOOL_DIGESTS,
  WORKING_SET_MAX_EVENT_IDS,
  WORKING_SET_MAX_INJECTION_KEYS,
  WORKING_SET_MAX_ACTIVE_SESSION_BYTES,
  TOOL_GC_STUB_MAX_BYTES,
  STARTUP_CAPABILITY_TIMEOUT_MS,
  WORKING_SET_SUMMARY_MAX_BYTES,
  WORKING_SET_TIER0_OPEN,
  WORKING_SET_TIER0_CLOSE,
  GOLDEN_RULES_NOT_SHOWN_IDS_MAX_BYTES,
  WORKING_SET_FRAME_OPEN,
  WORKING_SET_FRAME_CLOSE,
  WORKING_SET_STRIDE_MARKER,
  loadWorkingSet,
  persistWorkingSet,
  advanceWorkingSetTurn,
  sweepWorkingSet,
  evaluateWorkingSetEviction,
  recordReadOutput,
  renderWorkingSetFrame,
  renderWorkingSetDeltaFrame,
  renderWorkingSetCompactionSummary,
  upsertWorkingSetFrame,
  projectWorkingSetMessages,
  runWorkingSetToolCycle,
  runWorkingSetContextCycle,
  runWorkingSetTurnBoundary,
  workingSetInjection,
  markWorkingSetTouches,
  wsSyncBridges,
  wsRecallMemoryIds,
  canonicalToolName
} from './dist/index.js'
import {
  createMockDaemonServer,
  resetModuleState,
  wsHash,
  wsCanonicalRoot,
  wsScope,
  wsNode,
  wsState,
  wsParent
} from './test-support.mjs'

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..')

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
  const NS = 'rules-ns'
  const LINE =
    'Golden Rules could not be loaded; they will be sent when NeuroStrata answers.'
  const RULE = { id: 'rule-1', text: 'Claim a task first.' }
  const ruleRow = (rule) => ({
    ...rule,
    memory_type: 'rule',
    delivery_key: `${rule.id}#abc`
  })
  const okReply = (extra = {}) => ({
    ok: true,
    trigger: 'golden_rules',
    golden_rules: [ruleRow(RULE)],
    not_shown: [],
    give_backs_applied: true,
    tracked: true,
    ...extra
  })
  const isRulesCall = (args) => args.trigger === 'golden_rules'
  const failed = (reason) => ({ status: 'failed', reason })
  const giveBacks = __giveBackTest
  const queueOf = (session) =>
    giveBacks.failed().get(giveBacks.giveBackKey(NS, session)) ?? []
  const ids = (count) => Array.from({ length: count }, (_, i) => `req-${i}`)

  /** A stub daemon. `answer(args, token)` returns the tool's reply object, or
   *  `{ http }` for a bare status, `{ raw }` for the exact tool text,
   *  `{ rpcError }` for a JSON-RPC error, or null to never answer.
   *  `giveBack` answers the other context_plan calls the same way. Lifecycle
   *  reports get a 503, or no answer while `state.stallReports` is set. */
  async function withDaemon(
    answer,
    run,
    { projectDir, giveBack = () => ({ files: [] }) } = {}
  ) {
    const calls = []
    const state = { stallReports: false }
    const server = http.createServer((req, res) => {
      if (refusedGet(req, res)) return
      let raw = ''
      req.on('data', (chunk) => (raw += chunk))
      req.on('end', async () => {
        if (sessionReportCall(raw)) {
          state.onReport?.(req.headers.authorization?.replace('Bearer ', ''))
          if (state.stallReports) return
          res.writeHead(503)
          res.end()
          return
        }
        const payload = JSON.parse(raw)
        if (payload.params?.name !== 'neurostrata_context_plan') {
          res.writeHead(200, { 'Content-Type': 'application/json' })
          res.end(
            JSON.stringify({
              jsonrpc: '2.0',
              id: payload.id,
              result: { tools: [] }
            })
          )
          return
        }
        const args = payload.params.arguments
        calls.push(args)
        const token = req.headers.authorization?.replace('Bearer ', '')
        const reply = await (isRulesCall(args) ? answer : giveBack)(args, token)
        if (reply === null) return
        if (reply.http) {
          res.writeHead(reply.http)
          res.end()
          return
        }
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(
          JSON.stringify({
            jsonrpc: '2.0',
            id: payload.id,
            ...(reply.rpcError
              ? { error: reply.rpcError }
              : {
                  result: {
                    content: [
                      { type: 'text', text: reply.raw ?? JSON.stringify(reply) }
                    ]
                  }
                })
          })
        )
      })
    })
    await new Promise((done) => server.listen(0, '127.0.0.1', done))
    giveBacks.failed().clear()
    giveBacks.resetEvicted()
    const core = await import('./dist/index.js')
    try {
      core.resetClientForTesting()
      await core.initialize({
        config: {
          namespace: NS,
          endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
          bearerToken: 'tok',
          strictMode: false,
          requestTimeoutMs: 2000
        },
        ...(projectDir ? { projectDir } : {}),
        tool: { hook: async () => {} },
        hooks: {}
      })
      await run({ core, calls, server, state })
    } finally {
      server.closeAllConnections()
      server.close()
      giveBacks.failed().clear()
      giveBacks.resetEvicted()
      resetModuleState()
    }
  }

  const tracked = { namespace: NS, sessionId: 's1', mode: 'tracked' }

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

  describe('rules for one hook', () => {
    const HOOK = { namespace: NS, sessionId: 's1' }
    const rule = (id, size, char = 'x') => ({ id, text: char.repeat(size) })
    /** One hook process at a time: `written` is the good stdout write. */
    const withHook = (rules, run) => {
      const daemon = trackedRules(rules)
      return withDaemon(
        daemon.answer,
        async ({ core }) => {
          core.deferHookReplyConfirmation()
          try {
            await run({ core, daemon, written: () => core.hookReplyWritten() })
          } finally {
            core.deferHookReplyConfirmation(false)
          }
        },
        { giveBack: daemon.answer }
      )
    }
    /** Every request that recorded rules was settled or given back, once. */
    const assertAllAnswered = (daemon) =>
      assert.deepEqual(
        [...daemon.settled, ...daemon.givenBack].sort(),
        [...daemon.recorded].sort()
      )

    it('hookRoom uses the limit of each harness, and 0 where no text is read', async () => {
      const { hookRoom } = await import('./dist/index.js')
      assert.equal(hookRoom('claude', 'SessionStart'), 10000)
      assert.equal(hookRoom('codex', 'PostToolUse'), 7500)
      assert.equal(hookRoom('github-cli', 'postToolUse'), 10240)
      assert.equal(hookRoom('github-cli', 'sessionStart'), Infinity)
      assert.equal(hookRoom('opencode', 'SessionStart'), 6500)
      assert.equal(hookRoom('github-cli', 'preToolUse'), 0)
      for (const name of ['Stop', 'SubagentStop', 'SessionEnd', 'PreCompact'])
        assert.equal(hookRoom('claude', name), 0, name)
    })

    it('a 4,000-byte plain rule arrives in a hook with 9,000 bytes free', () =>
      withHook([rule('r1', 4000)], async ({ core, daemon, written }) => {
        const text = await core.rulesForHook({ ...HOOK, room: 9000 })
        assert.ok(text.includes('x'.repeat(4000)))
        assert.equal(daemon.calls.length, 1)
        assert.equal(daemon.calls[0].max_bytes, 6500)
        await written()
        assertAllAnswered(daemon)
      }))

    it('an escape-heavy rule takes the one retry and never a second', () =>
      withHook(
        [rule('r1', 2500, '['), rule('r2', 900, '[')],
        async ({ core, daemon, written }) => {
          const text = await core.rulesForHook({ ...HOOK, room: 6000 })
          assert.deepEqual(
            daemon.calls.map((call) => call.max_bytes),
            [6000, 2000]
          )
          assert.ok(text.includes('r2 | %5B'), text.slice(0, 200))
          assert.ok(Buffer.byteLength(text) <= 6000)
          await written()
          assert.deepEqual(daemon.settled, [daemon.calls[1].request_id])
          assertAllAnswered(daemon)
        }
      ))

    it('a hook that dies before writing never settles', () =>
      withHook([RULE], async ({ core, daemon }) => {
        assert.match(await core.rulesForHook({ ...HOOK, room: 9000 }), /Claim/)
        assert.deepEqual(daemon.settled, [])
      }))

    it('no room makes no call', () =>
      withHook([RULE], async ({ core, daemon, written }) => {
        for (const room of [0, -5, NaN])
          assert.equal(await core.rulesForHook({ ...HOOK, room }), '')
        const reply = {
          hookSpecificOutput: { additionalContext: 'h'.repeat(10000) }
        }
        const event = { session_id: 's1' }
        await core.addHookRules('claude', 'PostToolUse', event, reply)
        assert.equal(
          reply.hookSpecificOutput.additionalContext,
          'h'.repeat(10000)
        )
        await written()
        assert.deepEqual(daemon.calls, [])
      }))

    it('text added after rendering (handoffs) is counted before rules are asked for', () =>
      withHook([RULE], async ({ core, daemon }) => {
        const handoffs = 'h'.repeat(9000)
        const reply = { hookSpecificOutput: { additionalContext: handoffs } }
        const event = { session_id: 's1', source: 'startup' }
        await core.addHookRules('claude', 'SessionStart', event, reply)
        assert.equal(daemon.calls[0].max_bytes, 1000)
        const text = reply.hookSpecificOutput.additionalContext
        assert.match(text, /Claim a task first/)
        assert.ok(text.endsWith(handoffs))
        assert.ok(text.length <= 10000)
      }))

    it('session start reports, then asks, inside one deadline', () =>
      withHook([RULE], async ({ core, daemon }) => {
        const reply = {}
        const event = { session_id: 's1', source: 'startup' }
        const started = performance.now() - 1500
        await core.addHookRules('codex', 'SessionStart', event, reply, started)
        assert.equal(reply.additionalContext, blockOf(LINE))
        assert.deepEqual(daemon.calls, [])
      }))

    it('a subagent start without an agent id leaves the rules to the parent', () =>
      withHook([RULE], async ({ core, daemon }) => {
        const reply = { additionalContext: 'brief' }
        const event = { sessionId: 's1' }
        await core.addHookRules('github-cli', 'subagentStart', event, reply)
        assert.deepEqual(reply, { additionalContext: 'brief' })
        assert.deepEqual(daemon.calls, [])
      }))

    it('a placeholder session id is not tracked', () =>
      withHook([RULE], async ({ core, daemon }) => {
        const event = { session_id: 'unknown' }
        await core.addHookRules('claude', 'PostToolUse', event, {})
        assert.deepEqual(daemon.calls, [])
        await core.addHookRules('claude', 'SessionStart', event, {})
        assert.equal(daemon.calls[0].stateless, true)
      }))

    it('a rule over the free room comes whole on the call without max_bytes', () =>
      withHook([rule('r1', 7000)], async ({ core, daemon, written }) => {
        const text = await core.rulesForHook({ ...HOOK, room: 9000 })
        assert.ok(text.includes('x'.repeat(7000)))
        assert.deepEqual(
          daemon.calls.map((call) => call.max_bytes),
          [6500, undefined]
        )
        await written()
        assert.deepEqual(daemon.settled, [daemon.calls[1].request_id])
        assertAllAnswered(daemon)
      }))

    it('several rules that do not fit together: the first is sent alone', () =>
      withHook(
        [rule('r1', 3000), rule('r2', 3000)],
        async ({ core, daemon, written }) => {
          const text = await core.rulesForHook({
            ...HOOK,
            room: 2000,
            hardRoom: 4000
          })
          assert.ok(text.includes('r1 | xxx') && !text.includes('r2 | xxx'))
          assert.deepEqual(
            daemon.calls.map((call) => call.max_bytes),
            [2000, undefined, 3010]
          )
          await written()
          assertAllAnswered(daemon)
          // What was dropped is still owed.
          const next = await core.rulesForHook({ ...HOOK, room: 4000 })
          assert.ok(next.includes('r2 | xxx') && !next.includes('r1 | xxx'))
        }
      ))

    it('a rule over the harness limit is given back and named on every hook', () =>
      withHook([rule('r1', 12000)], async ({ core, daemon, written }) => {
        for (let hook = 0; hook < 2; hook++) {
          const text = await core.rulesForHook({ ...HOOK, room: 10000 })
          assert.match(text, /r1\b.*read it with neurostrata_get_memory/)
          assert.ok(!text.includes('xxx'))
          await written()
        }
        assert.deepEqual(daemon.settled, [])
        assertAllAnswered(daemon)
      }))

    it('the stub daemon counts as the daemon does at 6,500 bytes', () => {
      const rules = [rule('r1', 3000), rule('r2', 3500)]
      const ask = (extra) => {
        const reply = trackedRules(rules).answer({
          trigger: 'golden_rules',
          session_id: 's1',
          request_id: 'q1',
          pending: true,
          ...extra
        })
        return reply.ok && reply.golden_rules.map(({ id }) => id)
      }
      // Without a limit the text alone counts; with one the id and 8 bytes too.
      assert.deepEqual(ask({}), ['r1', 'r2'])
      assert.deepEqual(ask({ max_bytes: 6500 }), ['r1'])
      assert.equal(ask({ max_bytes: 6501 }), false)
      assert.deepEqual(ask({ skip: ['r1'] }), ['r2'])
    })

    for (const [harness, size] of [
      ['claude', 9850],
      ['codex', 7390],
      ['github-cli', 10100]
    ])
      it(`two rules that each fill a hook arrive one by one: ${harness}`, () =>
        withHook(
          [rule('r1', size), rule('r2', size, 'y')],
          async ({ core, daemon }) => {
            const texts = []
            for (let hook = 0; hook < 3; hook++) {
              const reply = {}
              const event = { session_id: 's1' }
              await core.addHookRules(harness, 'PostToolUse', event, reply)
              await core.hookReplyWritten()
              core.deferHookReplyConfirmation()
              texts.push(reply.additionalContext ?? '')
            }
            assert.ok(
              texts[0].includes('x'.repeat(size)),
              texts[0].slice(0, 300)
            )
            assert.ok(texts[1].includes('y'.repeat(size)))
            assert.equal(texts[2], '')
            assertAllAnswered(daemon)
          }
        ))

    it('a rule that escaping makes too long does not keep the ones behind it back', () =>
      withHook(
        [rule('big', 5000, '['), rule('mid', 4000), rule('last', 4500, 'y')],
        async ({ core, daemon }) => {
          const texts = []
          for (let hook = 0; hook < 3; hook++) {
            const reply = {}
            const event = { session_id: 's1' }
            await core.addHookRules('codex', 'PostToolUse', event, reply)
            await core.hookReplyWritten()
            core.deferHookReplyConfirmation()
            texts.push(reply.additionalContext)
          }
          assert.ok(texts[0].includes('x'.repeat(4000)), texts[0].slice(0, 300))
          assert.ok(texts[1].includes('y'.repeat(4500)), texts[1].slice(0, 300))
          for (const text of texts) assert.match(text, /ids:big\b/)
          assertAllAnswered(daemon)
        }
      ))

    /** The texts of successive hooks, each a process of its own. */
    const hookTexts = async (core, harness, names) => {
      const texts = []
      for (const name of names) {
        const reply = {}
        const event = { session_id: 's1', source: 'resume' }
        await core.addHookRules(harness, name, event, reply)
        await core.hookReplyWritten()
        core.deferHookReplyConfirmation()
        texts.push(reply.additionalContext ?? '')
      }
      return texts
    }
    const TOOLS = Array(3).fill('PostToolUse')

    const escaped = (id, size, brackets) => ({
      id,
      text: '['.repeat(brackets) + 'e'.repeat(size - brackets)
    })
    // `fits` arrive whole, once each; `never` are named on every hook that
    // shows no other rule.
    for (const [name, harness, never, fits] of [
      [
        'codex, one that escaping makes too long',
        'codex',
        [escaped('big', 5500, 1100)],
        [rule('b', 6000, 'y')]
      ],
      [
        'codex, with a short one last',
        'codex',
        [escaped('big', 5500, 1100)],
        [rule('b', 6000, 'y'), rule('c', 1000, 'z')]
      ],
      [
        'codex, two too long',
        'codex',
        [rule('big', 9000), escaped('big2', 5500, 1100)],
        [rule('b', 6000, 'y')]
      ],
      ['codex, long', 'codex', [rule('big', 9000)], [rule('b', 7000, 'y')]],
      [
        'claude, one that escaping makes too long',
        'claude',
        [escaped('big', 5500, 2400)],
        [rule('b', 6000, 'y')]
      ],
      [
        'claude, with a short one last',
        'claude',
        [escaped('big', 5500, 2400)],
        [rule('b', 6000, 'y'), rule('c', 1000, 'z')]
      ],
      ['claude, long', 'claude', [rule('big', 12000)], [rule('b', 8000, 'y')]],
      [
        'claude, non-ASCII',
        'claude',
        [rule('big', 12000)],
        [rule('b', 9000, '\u00e9'), rule('c', 9500, '\u8a9e')]
      ],
      [
        'github-cli, long',
        'github-cli',
        [rule('big', 12000)],
        [rule('b', 9000, 'y')]
      ]
    ]) {
      const rules = [...never, ...fits]
      const count = (texts, { text }) => texts.join('').split(text).length - 1

      it(`every rule that fits arrives behind one that never does: ${name}`, () =>
        withHook(rules, async ({ core, daemon }) => {
          const texts = await hookTexts(core, harness, TOOLS)
          for (const each of fits) assert.equal(count(texts, each), 1, each.id)
          for (const text of texts) assert.ok(!/xxx|%5B/.test(text))
          const names = never.map((each) => each.id).join()
          assert.match(
            texts.at(-1),
            new RegExp(`ids:${names} \\| not shown in`)
          )
          assertAllAnswered(daemon)
        }))

      it(`an older daemon that ignores skip: the rules are named: ${name}`, () =>
        withHook(rules, async ({ core, daemon }) => {
          daemon.knowsSkip = false
          const texts = await hookTexts(core, harness, TOOLS)
          for (const text of texts.slice(1)) assert.match(text, /ids:big,/)
          for (const text of texts) assert.ok(!/xxx|%5B/.test(text))
          assert.ok(daemon.calls.length <= 4 * TOOLS.length)
          assertAllAnswered(daemon)
        }))
    }

    it('many rules that do not fit the little room left take a few asks only', () =>
      withHook(
        Array.from({ length: 40 }, (_, i) => rule(`r${i}`, 600)),
        async ({ core, daemon }) => {
          const reply = { additionalContext: 'h'.repeat(9600) }
          const event = { session_id: 's1' }
          await core.addHookRules('claude', 'PostToolUse', event, reply)
          assert.match(reply.additionalContext, /count=40 \| ids:r0,/)
          assert.ok(daemon.calls.length <= 8, String(daemon.calls.length))
        }
      ))

    it('a rule changed since the brief that a subagent start does not show is named', () =>
      withHook(
        [rule('a', 4000), rule('b', 2000, 'y'), rule('c', 2000, 'z')],
        async ({ core, daemon }) => {
          const line = ({ id, text }) => `  - [rule] \`${id}\`: ${text}`
          const brief = `Rules:\n${daemon.rules.map(line).join('\n')}`
          daemon.rules = [...daemon.rules]
          daemon.rules[2] = rule('c', 2000, 'n')
          const event = { session_id: 's1', agent_id: 'a1' }
          const reply = { additionalContext: brief }
          await core.addHookRules('claude', 'SubagentStart', event, reply)
          assert.match(reply.additionalContext, /count=1 \| ids:c \|/)
          assert.ok(reply.additionalContext.endsWith(brief))
          await core.hookReplyWritten()
          core.deferHookReplyConfirmation()
          const next = {}
          await core.addHookRules('claude', 'PostToolUse', event, next)
          assert.ok(next.additionalContext.includes('n'.repeat(2000)))
          assert.ok(!/xxx|yyy/.test(next.additionalContext))
        }
      ))

    for (const left of [50, 160, 200, 300, 400])
      for (const added of [0, 1, 3, 8])
        for (const knowsSkip of [true, false])
          it(`a brief that leaves ${left} characters: ${added} new, ${knowsSkip ? 'current' : 'older'} daemon`, () => {
            const old = Array.from({ length: 6 }, (_, i) =>
              rule(`r${i}`, 1000, 'xyzuvw'[i])
            )
            const fresh = Array.from({ length: added }, (_, i) =>
              rule(`n${i}-${'0'.repeat(33)}`, 600, 'abcdefgh'[i])
            )
            return withHook([...old, ...fresh], async ({ core, daemon }) => {
              daemon.knowsSkip = knowsSkip
              const line = ({ id, text }) => `  - [rule] \`${id}\`: ${text}`
              const rules = `\n${old.map(line).join('\n')}`
              const brief = 'h'.repeat(10000 - left - rules.length) + rules
              const event = { session_id: 's1', agent_id: 'a1' }
              const reply = { additionalContext: brief }
              await core.addHookRules('claude', 'SubagentStart', event, reply)
              const asked = daemon.calls.length
              assert.ok(asked <= 6, `${asked} calls`)
              const text = reply.additionalContext
              assert.ok(text.endsWith(brief))
              const above = text.slice(0, -brief.length)
              assert.ok(!/r\d/.test(above), above)
              if (left > 200 && added > 0)
                assert.match(above, new RegExp(`count=${added} \\| ids:n0`))
              await core.hookReplyWritten()
              core.deferHookReplyConfirmation()
              assertAllAnswered(daemon)
              if (!knowsSkip && added > 0) return
              const next = {}
              await core.addHookRules('claude', 'PostToolUse', event, next)
              const later = next.additionalContext ?? ''
              for (const { text } of fresh) assert.ok(later.includes(text))
              for (const { text } of old) assert.ok(!later.includes(text))
            })
          })

    for (const [harness, limit] of [
      ['claude', 10_000],
      ['codex', 7500]
    ])
      it(`a brief over the limit records nothing, and the next hook brings the rules: ${harness}`, () =>
        withHook(
          [RULE, rule('big', limit + 2000)],
          async ({ core, daemon }) => {
            const line = ({ id, text }) => `  - [rule] \`${id}\`: ${text}`
            const brief = `Rules:\n${daemon.rules.map(line).join('\n')}`
            const event = { session_id: 's1', agent_id: 'a1' }
            const run = async (name, reply) => {
              await core.addHookRules(harness, name, event, reply)
              await core.hookReplyWritten()
              core.deferHookReplyConfirmation()
              return reply.additionalContext
            }
            const start = { additionalContext: brief }
            assert.equal(await run('SubagentStart', start), brief)
            assert.deepEqual(daemon.recorded, [])
            const first = await run('PostToolUse', {})
            assert.ok(first.includes(`| ${RULE.text}\n`), first)
            const second = await run('PostToolUse', {})
            assert.match(second, /count=1 \| ids:big \|/)
            assert.ok(!second.includes(RULE.text))
          }
        ))

    it("a subagent without an agent id is recorded under its parent's call, never as the parent", () =>
      withHook([RULE], async ({ core, daemon }) => {
        const ask = async (extra) => {
          const reply = {}
          const event = { session_id: 's1', ...extra }
          await core.addHookRules('claude', 'PostToolUse', event, reply)
          return reply.additionalContext ?? ''
        }
        assert.match(await ask({ parent_tool_use_id: 'toolu_1' }), /Claim a/)
        assert.match(
          await ask({ agent_id: ' ', parentToolUseId: 'toolu_2' }),
          /Claim a/
        )
        // Nothing names this one apart from the parent, so it does not ask.
        assert.equal(await ask({ subagent_type: 'explore' }), '')
        // A blank id names no subagent.
        assert.match(await ask({ parent_tool_use_id: ' ' }), /Claim a/)
        assert.deepEqual(
          daemon.calls.map((call) => call.agent_id),
          ['toolu_1', 'toolu_2', undefined]
        )
      }))

    it('a Claude hook has room for 10,000 characters, a Codex hook for 7,500 bytes', () =>
      withHook([rule('wide', 3400, '\u8a9e')], async ({ core, written }) => {
        const run = async (harness, session_id) => {
          const reply = {}
          await core.addHookRules(harness, 'PostToolUse', { session_id }, reply)
          await written()
          return reply.additionalContext
        }
        assert.ok((await run('claude', 's1')).includes('\u8a9e'.repeat(3400)))
        assert.match(await run('codex', 's2'), /count=1 \| ids:wide \|/)
      }))

    describe('Copilot CLI', () => {
      const run = async (core, name, size = 0, extra = {}) => {
        const reply = size ? { additionalContext: 'h'.repeat(size) } : {}
        const event = { sessionId: 's1', ...extra }
        await core.addHookRules('github-cli', name, event, reply)
        await core.hookReplyWritten()
        core.deferHookReplyConfirmation()
        return reply.additionalContext ?? ''
      }

      it('a rule that a tool hook would cut is named and stays owed', () =>
        withHook([rule('big', 12000)], async ({ core, daemon }) => {
          for (let hook = 0; hook < 2; hook++)
            assert.match(
              await run(core, 'postToolUse'),
              /count=1 \| ids:big \| not shown in this hook/
            )
          assert.deepEqual(daemon.settled, [])
          assertAllAnswered(daemon)
        }))

      it('a tool hook counts characters, and the frame with them', () =>
        withHook([rule('wide', 6000, '\u00e9')], async ({ core, daemon }) => {
          const wide = '\u00e9'.repeat(6000)
          const crowded = await run(core, 'postToolUse', 4200)
          assert.match(crowded, /count=1 \| ids:wide \|/)
          assert.ok(crowded.length <= 10240)
          assert.deepEqual(daemon.settled, [])
          const shown = await run(core, 'postToolUse', 4000)
          assert.ok(shown.includes(wide))
          assert.ok(shown.length <= 10240)
          assert.equal(daemon.settled.length, 1)
        }))

      for (const char of ['x', '\u00e9'])
        it(`a session start brings a 12,000-letter rule whole behind a short one: ${char}`, () =>
          withHook(
            [RULE, rule('big', 12000, char)],
            async ({ core, daemon }) => {
              const start = await run(core, 'sessionStart', 4000)
              assert.match(start, /Claim a task first/)
              assert.ok(start.includes(char.repeat(12000)))
              assert.ok(!start.includes('Not Shown'))
              assert.equal(await run(core, 'postToolUse'), '')
              assert.deepEqual(daemon.settled, daemon.recorded)
              assert.deepEqual(daemon.givenBack, ['*'])
            }
          ))

      for (const source of ['new', 'resume', undefined])
        for (const longFirst of [false, true])
          it(`a start brings a short and a long rule whole, once: ${source ?? 'no session id'}, ${longFirst ? 'long' : 'short'} first`, () => {
            const rules = [RULE, rule('big', 12000)]
            if (longFirst) rules.reverse()
            return withHook(rules, async ({ core, daemon }) => {
              const extra = source ? { source } : { sessionId: undefined }
              const start = await run(core, 'sessionStart', 0, extra)
              assert.equal(start.split('Claim a task first').length, 2)
              assert.equal(start.split('x'.repeat(12000)).length, 2)
              assert.ok(!start.includes('Not Shown'), start.slice(-300))
              if (!source) return
              assert.equal(await run(core, 'postToolUse'), '')
              assert.ok(daemon.givenBack.filter((id) => id === '*').length <= 1)
            })
          })

      for (const sizes of [
        [39900, 9000, 9000, 9000, 9000],
        [30000, 15000],
        [12000, 12000, 12000, 12000]
      ])
        for (const source of ['new', 'resume'])
          it(`a start brings every rule whole, once, in order: ${sizes.join(' + ')}, ${source}`, () => {
            const rules = sizes.map((size, i) =>
              rule(`long-${i}`, size, 'abcde'[i])
            )
            return withHook(rules, async ({ core, daemon }) => {
              const start = await run(core, 'sessionStart', 4000, { source })
              const at = rules.map(({ text }) => start.indexOf(text))
              assert.ok(!at.includes(-1), String(at))
              assert.deepEqual(
                at,
                [...at].sort((x, y) => x - y)
              )
              for (const { text } of rules)
                assert.equal(start.split(text).length, 2)
              assert.ok(!start.includes('Not Shown'))
              assert.equal(daemon.settled.length, daemon.recorded.length)
              assert.equal(await run(core, 'postToolUse'), '')
            })
          })

      it('a start takes one ask, and its record ends with a compaction right after it', () =>
        withHook([RULE, rule('big', 12000)], async ({ core, daemon }) => {
          const event = { sessionId: 's1', source: 'new' }
          await core.addHookRules('github-cli', 'sessionStart', event, {})
          assert.equal(daemon.calls.length, 1)
          assert.equal(daemon.calls[0].whole_list, true)
          assert.deepEqual(daemon.calls[0].forget_request, ['*'])
          daemon.reset('s1')
          await core.hookReplyWritten()
          core.deferHookReplyConfirmation()
          assert.match(await run(core, 'postToolUse'), /Claim a task first/)
        }))

      for (const old of ['tracksWholeList', 'knowsWholeList'])
        it(`no rule is lost with a daemon without ${old}`, () => {
          const rules = ['a', 'b'].map((id) => rule(id, 6000, id))
          return withHook(rules, async ({ core, daemon }) => {
            daemon[old] = false
            const event = { source: 'new' }
            const texts = [await run(core, 'sessionStart', 0, event)]
            for (let i = 0; i < 2; i++)
              texts.push(await run(core, 'postToolUse'))
            const shown = (from, { text }) =>
              texts.slice(from).join('').split(text).length - 1
            // What was shown but not recorded comes once more.
            const [from, unrecorded] =
              old === 'tracksWholeList' ? [1, true] : [0, false]
            assert.deepEqual(
              rules.map((each) => shown(from, each)),
              [1, 1]
            )
            assert.equal(texts[0].includes(rules[1].text), unrecorded)
            assert.equal(await run(core, 'postToolUse'), '')
          })
        })

      it('a start whose write fails leaves every rule owed', () =>
        withHook([RULE, rule('big', 12000)], async ({ core, daemon }) => {
          const event = { sessionId: 's1', source: 'new' }
          await core.addHookRules('github-cli', 'sessionStart', event, {})
          assert.deepEqual(daemon.settled, [])
        }))
    })

    for (const source of ['startup', 'resume'])
      it(`an OpenCode start keeps its room and repeats no rule; later hooks bring the rest: ${source}`, () => {
        const long = ['a', 'b'].map((id) => rule(id, 9000, id))
        const rules = [RULE, ...long]
        return withHook(rules, async ({ core, daemon }) => {
          const texts = []
          for (const name of ['SessionStart', 'PostToolUse', 'PostToolUse']) {
            const reply = {}
            const event = { session_id: 's1', source }
            await core.addHookRules('opencode', name, event, reply)
            await core.hookReplyWritten()
            core.deferHookReplyConfirmation()
            texts.push(reply.additionalContext ?? '')
          }
          assert.ok(texts[0].length <= 6500, String(texts[0].length))
          for (const { text } of rules)
            assert.equal(texts.join('').split(text).length, 2)
          assert.ok(!daemon.calls.some((call) => call.whole_list))
        })
      })

    it('a session start without room for rules says when they come, if that fits', () =>
      withHook([RULE], async ({ core, daemon }) => {
        const LATER = 'Golden Rules will be sent on the next hook.\n'
        const run = async (harness, name, size) => {
          const reply = { additionalContext: 'h'.repeat(size) }
          await core.addHookRules(harness, name, { session_id: 's1' }, reply)
          assert.ok(reply.additionalContext.endsWith('h'.repeat(size)))
          return reply.additionalContext.slice(0, -size)
        }
        assert.equal(await run('claude', 'SessionStart', 9950), LATER)
        assert.equal(await run('claude', 'SessionStart', 9990), '')
        assert.equal(await run('claude', 'PostToolUse', 9950), '')
        // No known hard limit: the line always fits.
        assert.equal(await run('opencode', 'SessionStart', 6500), LATER)
        assert.deepEqual(daemon.calls, [])
      }))

    it('a short rule is shown where the failure line would not fit', () =>
      withHook([{ id: 'r1', text: 'Test.' }], async ({ core, daemon }) => {
        const run = async (name) => {
          const reply = { additionalContext: 'h'.repeat(9880) }
          await core.addHookRules('claude', name, { session_id: 's1' }, reply)
          assert.ok(reply.additionalContext.length <= 10_000)
          return reply.additionalContext.slice(0, -9880)
        }
        assert.match(await run('PostToolUse'), / r1 \| Test\.\n/)
        // A rule without an id fails the whole read.
        daemon.rules = [{ id: '', text: 'Test.' }]
        assert.equal(
          await run('SessionStart'),
          'Golden Rules will be sent on the next hook.\n'
        )
      }))

    it('a session start without room to name a rule over the limit says when the rules come', () =>
      withHook(
        [rule('long-rule-id', 12000)],
        async ({ core, daemon, written }) => {
          const run = async (name) => {
            const reply = { additionalContext: 'h'.repeat(9820) }
            const event = { session_id: 's1', source: 'resume' }
            await core.addHookRules('claude', name, event, reply)
            await written()
            assert.ok(Buffer.byteLength(reply.additionalContext) <= 10000)
            return reply.additionalContext.slice(0, -9820)
          }
          assert.equal(
            await run('SessionStart'),
            'Golden Rules will be sent on the next hook.\n'
          )
          assert.equal(await run('PostToolUse'), '')
          assert.ok(daemon.recorded.length > 0)
          assert.deepEqual(daemon.settled, [])
          assertAllAnswered(daemon)
        }
      ))

    it('a brief that already says the rules could not be loaded says it once', () =>
      withDaemon(
        () => ({ http: 503 }),
        async ({ core }) => {
          const brief = `${blockOf(`Some or all ${LINE}`)}the task context`
          const reply = { additionalContext: brief }
          const event = { session_id: 's1', agent_id: 'a1' }
          await core.addHookRules('claude', 'SubagentStart', event, reply)
          assert.equal(reply.additionalContext, brief)
        }
      ))

    it('only a subagent start takes a failed-read block out of the text it finds', () =>
      withHook([RULE], async ({ core }) => {
        const found = `${blockOf(`Some or all ${LINE}`)}quoted by a file memory`
        const reply = { additionalContext: found }
        const event = { session_id: 's1' }
        await core.addHookRules('claude', 'PostToolUse', event, reply)
        assert.match(reply.additionalContext, /Claim a task first/)
        assert.ok(reply.additionalContext.endsWith(found))
      }))

    it("a launch without any rule drops its brief's failed-read line", () =>
      withHook([], async ({ core }) => {
        const block = blockOf(`Some or all ${LINE}`)
        const event = { session_id: 's1', agent_id: 'a1' }
        for (const [text, want] of [
          [
            `${block}the task context`,
            { additionalContext: 'the task context' }
          ],
          [block, {}]
        ]) {
          const reply = { additionalContext: text }
          await core.addHookRules('claude', 'SubagentStart', event, reply)
          assert.deepEqual(reply, want)
        }
      }))

    it("a launch keeps its brief's failed-read line when the hook can only name a rule", () =>
      withHook([rule('big', 12000)], async ({ core }) => {
        const brief = `${blockOf(`Some or all ${LINE}`)}the task context`
        const reply = { additionalContext: brief }
        const event = { session_id: 's1', agent_id: 'a1' }
        await core.addHookRules('claude', 'SubagentStart', event, reply)
        assert.match(reply.additionalContext, /count=1 \| ids:big \|/)
        assert.ok(reply.additionalContext.endsWith(brief))
      }))

    it('a start without room sends the wildcard after the reply, a resume does not', () =>
      withHook([RULE], async ({ core, daemon, written }) => {
        const start = async (source, sessionId = 's1') => {
          const reply = { additionalContext: 'h'.repeat(9950) }
          const event = { session_id: sessionId, source }
          await core.addHookRules('claude', 'SessionStart', event, reply)
          await written()
        }
        await start('resume')
        await start('clear', null)
        assert.deepEqual(daemon.givenBack, [])
        await start('clear')
        await start('compact')
        assert.deepEqual(daemon.givenBack, ['*', '*'])
        assert.deepEqual(daemon.calls, [])
      }))

    it('an exception while asking shows the failed line and keeps the wildcard', () =>
      withHook([RULE], async ({ core, daemon, written }) => {
        const deadlineMs = {
          valueOf() {
            throw new Error('boom')
          }
        }
        const text = await core.rulesForHook({
          ...HOOK,
          room: 9000,
          contextEmptied: true,
          deadlineMs
        })
        assert.match(text, /Golden Rules could not be loaded/)
        await written()
        assert.deepEqual(daemon.givenBack, ['*'])
      }))

    it('when not every id fits, the first one and the count are shown', () =>
      withHook(
        [
          rule('big', 12000),
          rule('m'.repeat(200), 8000),
          rule('n'.repeat(200), 8000)
        ],
        async ({ core, daemon, written }) => {
          const reply = { additionalContext: 'h'.repeat(9650) }
          const event = { session_id: 's1' }
          await core.addHookRules('claude', 'PostToolUse', event, reply)
          assert.match(
            reply.additionalContext,
            /count=3 \| ids:big,\.\.\. \| not shown in this hook; read it with neurostrata_get_memory\n/
          )
          assert.ok(Buffer.byteLength(reply.additionalContext) <= 10000)
          await written()
          assertAllAnswered(daemon)
        }
      ))

    it('no call made after the reply sends a queued start report', async () => {
      const projectDir = canonicalTempDir('ns-after-reply-')
      mkdirSync(join(projectDir, '.git'))
      mkdirSync(join(projectDir, '.NeuroStrata'))
      const daemon = trackedRules([RULE])
      const giveBack = (args) => ({
        ...daemon.answer(args),
        files: (args.files ?? []).map((path) => ({
          path,
          memories: [{ id: 'm1', content: 'a fact', delivery_key: 'm1#1' }]
        }))
      })
      try {
        await withDaemon(
          daemon.answer,
          async ({ core, state }) => {
            let reports = 0
            state.onReport = () => reports++
            core.deferHookReplyConfirmation()
            await core.handleHookEvent({
              hook_event_name: 'PreToolUse',
              tool_name: 'Read',
              tool_input: { file_path: 'src/a.ts' },
              session_id: 's1'
            })
            // The stub answers 503, so the report stays queued.
            await core.lifecycleHookStep('SessionStart', {
              session_id: 's1',
              source: 'startup'
            })
            assert.ok(reports > 0)
            reports = 0
            await core.hookReplyWritten()
            core.deferHookReplyConfirmation(false)
            // The file memory's settle call, which has no time limit of its own.
            assert.equal(daemon.settled.length, 1)
            assert.equal(reports, 0)
            await core.rulesForHook({ ...HOOK, room: 9000 })
            assert.ok(reports > 0, 'the next hook sends it')
          },
          { projectDir, giveBack }
        )
      } finally {
        rmSync(projectDir, { recursive: true, force: true })
      }
    })

    it('a session start with no time left still sends the wildcard after the reply', () =>
      withHook([RULE], async ({ core, daemon, written }) => {
        await core.rulesForHook({
          ...HOOK,
          room: 9000,
          contextEmptied: true,
          deadlineMs: 0
        })
        assert.deepEqual(daemon.givenBack, [])
        await written()
        assert.deepEqual(daemon.givenBack, ['*'])
        assert.deepEqual(daemon.calls, [])
      }))

    it('a settle that gets no answer ends soon', async () => {
      const daemon = trackedRules([RULE])
      await withDaemon(
        daemon.answer,
        async ({ core }) => {
          core.deferHookReplyConfirmation()
          await core.rulesForHook({ ...HOOK, sessionId: 's-slow', room: 9000 })
          const started = performance.now()
          await core.hookReplyWritten()
          core.deferHookReplyConfirmation(false)
          assert.ok(performance.now() - started < 1500)
        },
        { giveBack: () => null }
      )
    })

    it('with no known limit one long rule goes whole, several still share the normal room', () =>
      withHook(
        [rule('r1', 3000), rule('r2', 3000)],
        async ({ core, daemon, written }) => {
          const opts = { ...HOOK, room: 2000, noHardLimit: true }
          const first = await core.rulesForHook(opts)
          assert.ok(first.includes('r1 | xxx') && !first.includes('r2 | xxx'))
          await written()
          assert.match(await core.rulesForHook(opts), /r2 \| xxx/)
          await written()
          assertAllAnswered(daemon)
        }
      ))

    it('a deadline in the middle settles nothing and waits for no give-back', async () => {
      const daemon = trackedRules([rule('r1', 2500, '[')])
      let asks = 0
      const answer = (args) => {
        const reply = daemon.answer(args)
        return ++asks === 2 ? null : reply
      }
      await withDaemon(
        answer,
        async ({ core }) => {
          core.deferHookReplyConfirmation()
          const text = await core.rulesForHook({
            ...HOOK,
            room: 6000,
            deadlineMs: 400
          })
          assert.equal(text, blockOf(LINE))
          await core.hookReplyWritten()
          core.deferHookReplyConfirmation(false)
          assert.deepEqual(daemon.settled, [])
          // Only the unanswered ask carried a give-back; nothing waits for a
          // daemon that stopped answering, and what is unsettled expires there.
          assert.deepEqual(daemon.givenBack, [daemon.calls[0].request_id])
        },
        { giveBack: daemon.answer }
      )
    })

    it('a failure shows the could-not-be-loaded line', () =>
      withDaemon(
        () => ({ http: 503 }),
        async ({ core }) => {
          assert.equal(
            await core.rulesForHook({ ...HOOK, room: 9000 }),
            blockOf(LINE)
          )
        }
      ))

    it('file memory makes room for a rule that only fits without it, and is given back', async () => {
      const daemon = trackedRules([rule('r1', 6000)])
      const touch = (args) => {
        const reply = daemon.answer(args)
        if (!args.files?.length) return reply
        return {
          files: args.files.map((path) => ({
            path,
            memories: [
              {
                id: 'mem-1',
                delivery_key: 'mem-1#a',
                memory_type: 'rule',
                content: 'm'.repeat(5000)
              }
            ]
          }))
        }
      }
      await withDaemon(
        daemon.answer,
        async ({ core, calls }) => {
          core.deferHookReplyConfirmation()
          const event = {
            hook_event_name: 'PreToolUse',
            session_id: 's1',
            tool_name: 'Read',
            tool_input: { file_path: join(tmpdir(), 'a.ts') }
          }
          const reply = await core.handleHookEvent(event)
          const output = reply.hookSpecificOutput
          assert.match(output.additionalContext, /mmm/)
          const touched = calls.find((call) => call.files?.length).request_id
          await core.addHookRules('claude', 'PreToolUse', event, reply)
          assert.ok(output.additionalContext.includes('x'.repeat(6000)))
          assert.ok(!output.additionalContext.includes('mmm'))
          assert.equal(reply.systemMessage, undefined)
          assert.equal(output.permissionDecision, 'allow')
          await core.hookReplyWritten()
          core.deferHookReplyConfirmation(false)
          assert.ok(daemon.givenBack.includes(touched))
          assert.ok(!daemon.settled.includes(touched))
          assert.deepEqual(daemon.settled, [daemon.calls.at(-1).request_id])
        },
        { giveBack: touch }
      )
    })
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

  it('a stalled queued report stays inside deadlineMs', async () => {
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
            deadlineMs: 150
          })
          // One stalled report alone would take 1.5 s.
          assert.ok(Date.now() - started < 1000, 'the deadline holds')
          assert.deepEqual(got, failed('no_answer'))
          assert.equal(calls.length, 0)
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
      { rpcError: { code: -32000, message: 'busy' } }
    ]
    await withDaemon(
      () => replies.shift(),
      async ({ core }) => {
        for (let i = 0; i < 2; i++)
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

  it('ids leave the queue only on give_backs_applied: true, on an error reply too', async () => {
    const error = { ok: false, trigger: 'golden_rules' }
    const replies = [
      okReply({ give_backs_applied: false }),
      { ...error, give_backs_applied: false },
      { ...error, give_backs_applied: true }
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
  const STALE = 'NeuroStrata is not answering; these rules may be out of date.'
  const FIXED = { id: 'rule-1', text: 'Claim a task, then edit.' }
  const whole = (rules, extra = {}) => ({
    ok: true,
    trigger: 'golden_rules',
    whole_list: true,
    golden_rules: rules.map(ruleRow),
    not_shown: [],
    give_backs_applied: false,
    ...extra
  })
  const blockOf = (...lines) =>
    `${WORKING_SET_TIER0_OPEN}\n${lines.map((line) => `${line}\n`).join('')}${WORKING_SET_TIER0_CLOSE}\n`
  const lineOf = (rule) => `  - ${rule.id} | ${rule.text}`
  const ask = (core) => core.currentRulesBlock(NS, '/project')

  it('two unchanged calls give a byte-identical system prefix', async () => {
    const root = canonicalTempDir('ns-gr-prefix-')
    try {
      const rules = Array.from({ length: 12 }, (_, i) => ({
        id: `rule-${i}`,
        text: `rule ${i} ${'w'.repeat(700)} [end] ${i}`
      }))
      await withDaemon(
        () => whole(rules),
        async ({ core }) => {
          const scope = wsScope(root)
          wsParent(root, wsState(scope), { handoff_note: 'pack it' })
          const call = async () => {
            const event = {
              sessionID: scope.sessionId,
              system: [{ type: 'text', text: 'host system' }],
              messages: [
                { role: 'user', content: [{ type: 'text', text: 'hello' }] }
              ]
            }
            await core.sessionContextHandler(event, {
              projectRoot: root,
              namespace: NS
            })
            return event.system
          }
          const first = await call()
          assert.equal(first.length, 2)
          for (const rule of rules)
            assert.ok(
              first[1].text.includes(
                `  - ${rule.id} | ${rule.text.replace('[end]', '%5Bend%5D')}\n`
              )
            )
          assert.ok(!/Turn:|Epoch:/u.test(first[1].text))
          assert.deepEqual(await call(), first)
        }
      )
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a corrected rule is in the next call and the old text is not', async () => {
    const replies = [whole([RULE]), whole([FIXED])]
    await withDaemon(
      () => replies.shift(),
      async ({ core }) => {
        assert.equal(await ask(core), blockOf(lineOf(RULE)))
        assert.equal(await ask(core), blockOf(lineOf(FIXED)))
      }
    )
  })

  it('the daemon down after one good call shows the held rules under the may-be-out-of-date line', async () => {
    const replies = [
      whole([RULE]),
      { http: 503 },
      { ok: false, trigger: 'golden_rules' },
      { raw: 'not json' },
      { schema_version: 'v1', items: [] },
      whole([RULE])
    ]
    await withDaemon(
      () => replies.shift(),
      async ({ core }) => {
        const fresh = await ask(core)
        for (let i = 0; i < 4; i++)
          assert.equal(await ask(core), blockOf(STALE, lineOf(RULE)))
        assert.equal(await ask(core), fresh)
      }
    )
  })

  it('down from the start shows the failure line', async () => {
    await withDaemon(
      () => ({ http: 503 }),
      async ({ core }) => assert.equal(await ask(core), blockOf(LINE))
    )
    const core = await import('./dist/index.js')
    core.resetClientForTesting()
    assert.equal(await ask(core), blockOf(LINE))
  })

  it('a daemon that never answers costs a call at most 1.5 s, also with nothing held', async () => {
    await withDaemon(
      () => null,
      async ({ core }) => {
        const started = performance.now()
        assert.equal(await ask(core), blockOf(LINE))
        const took = performance.now() - started
        assert.ok(took < 1900, `took ${took} ms`)
      }
    )
  })

  it('a stored frame goes once its task is finished; host text stays', async () => {
    const root = canonicalTempDir('ns-gr-finished-')
    try {
      const core = await import('./dist/index.js')
      const scope = wsScope(root)
      const file = wsParent(root, wsState(scope))
      const config = { projectRoot: root, namespace: 'NeuroStrata' }
      const user = (text) => ({
        role: 'user',
        content: [{ type: 'text', text }]
      })
      const v2 = {
        sessionID: scope.sessionId,
        system: [],
        messages: [user('hello')]
      }
      const plain = { sessionID: scope.sessionId, context: ['host'] }
      await core.sessionContextHandler(plain, config)
      await core.sessionContextHandler(v2, config)
      assert.ok(JSON.stringify(v2.messages).includes('task-parent'))
      assert.ok(plain.context.join('').includes('task-parent'))
      const {
        task_id: _task,
        status: _status,
        ...rest
      } = JSON.parse(readFileSync(file, 'utf8'))
      writeFileSync(file, JSON.stringify(rest))
      v2.messages.push(user('next'))
      await core.sessionContextHandler(v2, config)
      await core.sessionContextHandler(plain, config)
      // The working set still names the task as a root, which only the full
      // frame lists: that frame stays, without the active task.
      assert.deepEqual(v2.messages, [user('hello'), user('next')])
      assert.equal(plain.context.length, 3)
      assert.match(plain.context[1], /Active Task: - \[-\]/)
      delete rest.working_set
      writeFileSync(file, JSON.stringify(rest))
      await core.sessionContextHandler(plain, config)
      assert.deepEqual(plain.context, [blockOf(LINE), 'host'])
    } finally {
      rmSync(root, { recursive: true, force: true })
      resetModuleState()
    }
  })

  it('a frozen host list gets nothing, does not throw, and leaves the other delivery alone', async () => {
    const root = canonicalTempDir('ns-gr-frozen-')
    try {
      await withDaemon(
        () => whole([RULE]),
        async ({ core }) => {
          const scope = wsScope(root)
          wsParent(root, wsState(scope))
          const call = async (event) => {
            event.sessionID = scope.sessionId
            await core.sessionContextHandler(event, {
              projectRoot: root,
              namespace: NS
            })
            return JSON.stringify(event)
          }
          const user = { role: 'user', content: [{ type: 'text', text: 'hi' }] }
          const frame = await call({
            system: Object.freeze([]),
            messages: [user]
          })
          assert.ok(frame.includes('Active Task: task-parent'), frame)
          const rules = await call({
            system: [],
            messages: Object.freeze([user])
          })
          assert.ok(rules.includes(RULE.text), rules)
        }
      )
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('the prefix is the same after the task, turn and epoch change', async () => {
    const root = canonicalTempDir('ns-gr-same-prefix-')
    try {
      await withDaemon(
        () => whole([RULE, { id: 'rule-2', text: 'Test it.' }]),
        async ({ core }) => {
          const scope = wsScope(root)
          const call = async () => {
            const event = {
              sessionID: scope.sessionId,
              system: [{ type: 'text', text: 'host system' }],
              messages: [
                { role: 'user', content: [{ type: 'text', text: 'hello' }] }
              ]
            }
            await core.sessionContextHandler(event, {
              projectRoot: root,
              namespace: NS
            })
            return event
          }
          wsParent(root, wsState(scope, { namespace: NS }))
          const first = await call()
          core.incrementSessionEpoch(scope.sessionId)
          wsParent(
            root,
            wsState(scope, { namespace: NS, epoch: 1, turn_seq: 7 }),
            {
              task_id: 'task-next'
            }
          )
          const next = await call()
          const frame = JSON.stringify(next.messages)
          assert.match(frame, /task-next.*Epoch: 1 \| Turn: 7/)
          assert.doesNotMatch(JSON.stringify(first.messages), /task-next/)
          assert.deepEqual(next.system, first.system)
          assert.equal(first.system.length, 2)
        }
      )
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a long multibyte rule arrives whole', async () => {
    const long = { id: 'long', text: `${'規則é🙂'.repeat(3000)} end` }
    await withDaemon(
      () => whole([long, RULE]),
      async ({ core }) =>
        assert.equal(await ask(core), blockOf(lineOf(long), lineOf(RULE)))
    )
  })

  it('a stalled lifecycle report does not make a good answer out of date', async () => {
    const root = canonicalTempDir('ns-gr-stalled-report-')
    mkdirSync(join(root, '.git'))
    mkdirSync(join(root, '.NeuroStrata'))
    try {
      await withDaemon(
        () => whole([RULE]),
        async ({ core, state }) => {
          await core.writeSessionHandoff({
            hook_event_name: 'PreCompact',
            session_id: 's1'
          })
          state.stallReports = true
          const started = performance.now()
          assert.equal(await ask(core), blockOf(lineOf(RULE)))
          assert.ok(performance.now() - started < 1000)
        },
        { projectDir: root }
      )
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a refused token is read again from its file; a configured one is not', async () => {
    const root = canonicalTempDir('ns-gr-token-')
    const tokenFile = join(root, 'token')
    try {
      const tokens = []
      await withDaemon(
        (_args, token) => {
          tokens.push(token)
          return token === 'new' ? whole([RULE]) : { http: 401 }
        },
        async ({ core, server }) => {
          const init = (extra) =>
            core.initialize({
              config: {
                namespace: NS,
                endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
                tokenFile,
                strictMode: false,
                ...extra
              },
              tool: { hook: async () => {} },
              hooks: {}
            })
          writeFileSync(tokenFile, 'old')
          await init({})
          assert.equal(await ask(core), blockOf(LINE))
          assert.deepEqual(tokens.splice(0), ['old'])
          writeFileSync(tokenFile, 'new')
          assert.equal(await ask(core), blockOf(lineOf(RULE)))
          assert.deepEqual(tokens.splice(0), ['old', 'new'])
          assert.equal(await ask(core), blockOf(lineOf(RULE)))
          assert.deepEqual(tokens.splice(0), ['new'])

          await init({ bearerToken: 'mine' })
          assert.equal(await ask(core), blockOf(LINE))
          assert.deepEqual(tokens, ['mine'])
        }
      )
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('an empty list replaces the held copy', async () => {
    const replies = [whole([RULE]), whole([]), { http: 503 }]
    await withDaemon(
      () => replies.shift(),
      async ({ core }) => {
        await ask(core)
        assert.equal(await ask(core), '')
        // The read failed and no rule is held: that is not "no rules".
        assert.equal(await ask(core), blockOf(LINE))
      }
    )
  })

  it('a refused token drops the held copy', async () => {
    const replies = [whole([RULE]), { http: 401 }, { http: 503 }]
    await withDaemon(
      () => replies.shift(),
      async ({ core }) => {
        await ask(core)
        assert.equal(await ask(core), blockOf(LINE))
        assert.equal(await ask(core), blockOf(LINE))
      }
    )
  })

  /** Answers each call when the test releases it, by call number. */
  const gated = () => {
    const release = []
    const answer = () => new Promise((done) => release.push(done))
    const started = async (count) => {
      while (release.length < count) await new Promise((r) => setTimeout(r, 5))
    }
    return { release, answer, started }
  }

  it('an older success after a refusal does not restore it', async () => {
    const gate = gated()
    await withDaemon(gate.answer, async ({ core }) => {
      const older = ask(core)
      await gate.started(1)
      const newer = ask(core)
      await gate.started(2)
      gate.release[1]({ http: 403 })
      assert.equal(await newer, blockOf(LINE))
      gate.release[0](whole([RULE]))
      assert.equal(await older, blockOf(LINE))
      const later = ask(core)
      await gate.started(3)
      gate.release[2]({ http: 503 })
      assert.equal(await later, blockOf(LINE))
    })
  })

  it('two calls finishing in reverse order both show the newer list', async () => {
    const gate = gated()
    await withDaemon(gate.answer, async ({ core }) => {
      const older = ask(core)
      await gate.started(1)
      const newer = ask(core)
      await gate.started(2)
      gate.release[1](whole([FIXED]))
      assert.equal(await newer, blockOf(lineOf(FIXED)))
      gate.release[0](whole([RULE]))
      assert.equal(await older, blockOf(lineOf(FIXED)))
    })
  })

  it('a late failure shows the list a newer call brought without the out-of-date line', async () => {
    const gate = gated()
    await withDaemon(gate.answer, async ({ core }) => {
      const older = ask(core)
      await gate.started(1)
      const newer = ask(core)
      await gate.started(2)
      gate.release[1](whole([FIXED]))
      await newer
      gate.release[0]({ http: 503 })
      assert.equal(await older, blockOf(lineOf(FIXED)))
    })
  })

  it('a changed token does not see it, nor another namespace or project', async () => {
    const replies = [whole([RULE])]
    await withDaemon(
      () => replies.shift() ?? { http: 503 },
      async ({ core, server }) => {
        await ask(core)
        assert.equal(
          await core.currentRulesBlock('other-ns', '/project'),
          blockOf(LINE)
        )
        assert.equal(await core.currentRulesBlock(NS, '/other'), blockOf(LINE))
        assert.equal(await ask(core), blockOf(STALE, lineOf(RULE)))
        await core.initialize({
          config: {
            namespace: NS,
            endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
            bearerToken: 'other-token',
            strictMode: false,
            requestTimeoutMs: 2000
          },
          tool: { hook: async () => {} },
          hooks: {}
        })
        assert.equal(await ask(core), blockOf(LINE))
      }
    )
  })

  it('a daemon that ignores whole_list shows its first batch and the left-out line', async () => {
    const { whole_list: _none, ...old } = whole([RULE], {
      not_shown: [{ id: 'r2' }]
    })
    const replies = [old, { http: 503 }]
    await withDaemon(
      () => replies.shift(),
      async ({ core }) => {
        const leftOut =
          '[NeuroStrata Golden Rules Not Shown] count=1 | ids:r2 | expand:neurostrata_get_snapshot'
        assert.equal(await ask(core), blockOf(lineOf(RULE), leftOut))
        assert.equal(await ask(core), blockOf(STALE, lineOf(RULE), leftOut))
      }
    )
  })

  it('a partial answer to a whole-list ask does not replace a held whole list', async () => {
    const other = { id: 'rule-2', text: 'Never force-push.' }
    const { whole_list: _none, ...unknown } = whole([RULE])
    const partial = whole([RULE], { not_shown: [{ id: 'rule-2' }] })
    const replies = [whole([RULE, other]), unknown, partial, whole([other])]
    await withDaemon(
      () => replies.shift(),
      async ({ core }) => {
        const all = [lineOf(RULE), lineOf(other)]
        assert.equal(await ask(core), blockOf(...all))
        assert.equal(await ask(core), blockOf(STALE, ...all))
        assert.equal(await ask(core), blockOf(STALE, ...all))
        assert.equal(await ask(core), blockOf(lineOf(other)))
      }
    )
  })

  // `make(text)` builds a sink holding host text; `read` gives its text back.
  const sinks = {
    'a string': [(text) => ({ content: text }), (sink) => sink.content],
    'an additionalContext string': [
      (text) => ({ additionalContext: text }),
      (sink) => sink.additionalContext
    ],
    'an array': [
      (text) => ({ context: ['host', text] }),
      (sink) => sink.context.join('|')
    ],
    'an object': [
      (text) => ({ system: [{ type: 'text', text }] }),
      (sink) => sink.system.map((part) => part.text).join('|')
    ]
  }
  const FRAME = `${WORKING_SET_FRAME_OPEN} new\n${WORKING_SET_FRAME_CLOSE}\n`
  for (const [name, [make, read]] of Object.entries(sinks)) {
    it(`an opening marker without a closing one and all host text stay as they are: ${name}`, async () => {
      const core = await import('./dist/index.js')
      const first = blockOf(lineOf(RULE))
      const second = blockOf(lineOf(FIXED))
      const cases = [
        `before\n${WORKING_SET_TIER0_OPEN}\nhost words after it`,
        `quoted ${WORKING_SET_TIER0_OPEN} and ${WORKING_SET_TIER0_CLOSE} inline`,
        `${WORKING_SET_TIER0_CLOSE}\nhost words`,
        'plain host text',
        `${WORKING_SET_TIER0_OPEN} example\nkeep me ${WORKING_SET_TIER0_CLOSE}\nend`,
        `${WORKING_SET_TIER0_OPEN} example\nkeep me\n${WORKING_SET_TIER0_CLOSE}\nend`,
        `${WORKING_SET_TIER0_OPEN}\nkeep me ${WORKING_SET_TIER0_CLOSE}\nend`
      ]
      for (const host of cases) {
        const sink = make(host)
        const before = read(sink)
        assert.equal(core.upsertRulesBlock(sink, first), true)
        assert.ok(read(sink).includes(host), read(sink))
        assert.ok(read(sink).includes(first))
        assert.equal(core.upsertRulesBlock(sink, first), false, 'same block')
        assert.equal(core.upsertRulesBlock(sink, second), true)
        assert.ok(read(sink).includes(host), read(sink))
        assert.equal(read(sink).split(lineOf(FIXED)).length, 2)
        assert.ok(!read(sink).includes(lineOf(RULE)), read(sink))
        assert.equal(core.upsertRulesBlock(sink, ''), true)
        assert.equal(read(sink), before, 'an empty block leaves no trace')
        assert.equal(core.upsertRulesBlock(sink, ''), false)
      }
    })
  }

  it('host text between a stray opening marker and our block is not taken with it', async () => {
    const core = await import('./dist/index.js')
    const stray = `${WORKING_SET_TIER0_OPEN}\nhost words\n`
    const sink = { content: `${stray}${blockOf(lineOf(RULE))}after` }
    core.upsertRulesBlock(sink, blockOf(lineOf(FIXED)))
    assert.equal(sink.content, `${stray}${blockOf(lineOf(FIXED))}after`)
    const part = { type: 'text', text: `${stray}${blockOf(lineOf(RULE))}` }
    const system = [part]
    core.upsertRulesBlock(system, blockOf(lineOf(FIXED)))
    assert.equal(system[0], part)
    assert.equal(system[1].text, blockOf(lineOf(FIXED)))
    const open = `${WORKING_SET_FRAME_OPEN} cut\nhost words\n`
    for (const frame of [
      { content: `${open}${FRAME}after` },
      { context: [`${open}${FRAME}after`] }
    ]) {
      const next = FRAME.replace('new', 'newer')
      core.upsertWorkingSetFrame(frame, next)
      assert.equal(frame.content ?? frame.context[0], `${open}${next}after`)
    }
  })

  it('a frame marker without its end keeps the host text after it, in strings and arrays', async () => {
    const core = await import('./dist/index.js')
    const cut = `before\n${WORKING_SET_FRAME_OPEN} cut\nhost words after it`
    const text = { content: cut }
    core.upsertWorkingSetFrame(text, FRAME)
    assert.equal(text.content, `${FRAME}${cut}`)
    const list = { context: [cut, `[NeuroStrata Note] mine\n${FRAME}tail`] }
    const next = FRAME.replace('new', 'newer')
    core.upsertWorkingSetFrame(list, next)
    assert.deepEqual(list.context, [
      cut,
      `[NeuroStrata Note] mine\n${next}tail`
    ])
  })

  it('host text that quotes the end of a frame inside a line stays', async () => {
    const core = await import('./dist/index.js')
    const host = `${WORKING_SET_FRAME_OPEN} is what it adds\nkeep me ${WORKING_SET_FRAME_CLOSE}\nend`
    const sink = { content: host }
    core.upsertWorkingSetFrame(sink, FRAME)
    assert.equal(sink.content, `${FRAME}${host}`)
  })

  it('a combined frame from the old plugin is replaced', async () => {
    const core = await import('./dist/index.js')
    const combined = `${WORKING_SET_FRAME_OPEN} Namespace: x\n[NeuroStrata Golden Rules — ALWAYS ENFORCED]\n  - rule:old | old rule text\n[NeuroStrata Working Set]\n${WORKING_SET_FRAME_CLOSE}\n`
    for (const [make, read] of [sinks['a string'], sinks['an array']]) {
      const sink = make(`before\n${combined}after`)
      core.upsertWorkingSetFrame(sink, FRAME)
      core.upsertRulesBlock(sink, blockOf(lineOf(RULE)))
      assert.ok(!read(sink).includes('old rule text'), read(sink))
      assert.ok(read(sink).includes(`before\n${FRAME}after`), read(sink))
      assert.ok(read(sink).includes(blockOf(lineOf(RULE))))
    }
  })

  it('the compaction summary holds no rule lines', async () => {
    const core = await import('./dist/index.js')
    const scope = wsScope(REPO_ROOT)
    const summary = core.renderWorkingSetCompactionSummary(wsState(scope), {
      task_id: 'task-5',
      golden_rules: [
        'file rule',
        '(+2 more Golden Rules: ids a, b; call neurostrata_get_snapshot)'
      ]
    })
    assert.match(summary, /task-5/)
    assert.ok(!/\[Rules\]|file rule|Not Shown/u.test(summary), summary)
  })
})
