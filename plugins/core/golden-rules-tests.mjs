import { describe, it, beforeEach, afterEach, mock } from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import { createHash, randomUUID } from 'node:crypto'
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
  enrichAndInjectSubagentPrompt,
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
  cachedTaskInjection,
  cachedSubagentPromptByTask,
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
  WORKING_SET_TIER0_MAX_BYTES,
  WORKING_SET_TIER0_OPEN,
  WORKING_SET_TIER0_CLOSE,
  renderRuleWindowForTesting,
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
  renderWorkingSetTier0Prefix,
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
  wsBigTaskHeaders,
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

        cachedTaskInjection.set('task-A', 'block-A')
        cachedTaskInjection.set('task-B', 'block-B')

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
        assert.equal(
          cachedTaskInjection.has('task-A'),
          false,
          `${kind}: first completed task injection evicted`
        )
        assert.equal(
          cachedTaskInjection.has('task-B'),
          false,
          `${kind}: second completed task injection evicted`
        )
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

// ──────────────────────────────────────────────────────────────────────
// Golden Rule delivery invariants (one decision: wsDecideRuleWindow)
// ──────────────────────────────────────────────────────────────────────

describe('Golden Rule delivery invariants', () => {
  const TAG = '[NeuroStrata Golden Rules Not Shown]'
  const sha = (text) => createHash('sha256').update(text).digest('hex')
  // The frame escapes these so a rule cannot forge a frame line.
  const esc = (text) =>
    text.replace(
      /[%[\]\r\n]/gu,
      (c) => `%${Buffer.from(c).toString('hex').toUpperCase()}`
    )
  // A session-file rule line, as the daemon writes it.
  const ruleLine = (id, text) => `[rule] ${id}: ${text}`
  const uuid = (i) => `00000000-0000-4000-8000-${String(i).padStart(12, '0')}`
  const sessionRules = (sizes, extra = {}) => {
    const lines = sizes.map((size, i) =>
      ruleLine(uuid(i), `rule ${i} `.padEnd(size, 'w') + ` end-${i}.`)
    )
    return {
      lines,
      parent: { namespace: 'NeuroStrata', golden_rules: lines, ...extra }
    }
  }
  const ruleLines = (text) =>
    text.split('\n').filter((line) => line.startsWith('  - '))
  const notShown = (text) =>
    text.split('\n').find((line) => line.startsWith(TAG)) ?? null
  // Every delivery records the mark of the window it carried; the next call
  // renders from that mark. Stops when the mark no longer changes (rest).
  const deliver = (core, state, parent, maxCalls = 400) => {
    const frames = []
    let sent = ''
    for (let call = 0; call < maxCalls; call++) {
      const frame = core.renderWorkingSetFrame(state, parent, {
        rulesSent: sent
      })
      if (frame.goldenFingerprint === sent) break
      frames.push(frame)
      sent = frame.goldenFingerprint
    }
    return frames
  }
  const big = () =>
    Array.from({ length: 3 }, (_, i) =>
      wsNode(`task:hdr-${i}-${'h'.repeat(900)}`, 'task_header', {
        summary: 'h'.repeat(512)
      })
    )
  const ROWS = [
    { name: 'every rule fits', sizes: [200, 200, 200] },
    { name: 'eight rules overflow', sizes: Array(8).fill(700) },
    {
      name: 'two rules fit alone, not beside the Not Shown line',
      sizes: [3820, 3820]
    },
    { name: 'a rule larger than the frame', sizes: [5000, 300, 300] },
    {
      name: 'a large rule ahead of two that fit together',
      sizes: [5000, 2200, 2200]
    },
    { name: 'one hundred twenty small rules', sizes: Array(120).fill(160) },
    {
      name: 'twenty rules of 200 characters (#934)',
      sizes: Array(20).fill(200)
    },
    {
      name: 'sixty rules of 100 characters (#934)',
      sizes: Array(60).fill(100)
    },
    { name: 'one rule over 512 bytes (#934)', sizes: [600] },
    {
      name: 'task headers leave no room',
      sizes: Array(5).fill(512),
      roots: big
    }
  ]

  for (const row of ROWS) {
    it(`whole, named, progress, rest, distinct: ${row.name}`, async () => {
      const core = await import('./dist/index.js')
      const scope = wsScope(REPO_ROOT)
      const { lines, parent } = sessionRules(row.sizes)
      const state = wsState(scope, { roots: row.roots ? row.roots() : [] })
      const projection = new Map(
        lines.map((line, i) => [`  - rule:${sha(line)} | ${esc(line)}`, i])
      )
      const frames = deliver(core, state, parent)
      const seen = new Set()
      frames.forEach((frame, call) => {
        const shown = ruleLines(frame.text)
          .filter((line) => !line.startsWith('  - task:'))
          .map((line) => {
            // Whole: every rule line is the full projection of one rule.
            assert.ok(
              projection.has(line),
              `cut or unknown: ${line.slice(0, 80)}`
            )
            return projection.get(line)
          })
        // Progress: every window leads with a whole rule.
        assert.ok(shown.length > 0, `window ${call} shows no rule`)
        shown.forEach((i) => seen.add(i))
        // Named: every rule this window does not show is in its Not Shown
        // line, by id while ids fit, and counted.
        const left = lines.map((_, i) => i).filter((i) => !shown.includes(i))
        const named = notShown(frame.text)
        if (left.length === 0) assert.equal(named, null, frame.text)
        else {
          assert.ok(named, `window ${call} leaves rules unnamed`)
          assert.ok(named.includes(`count=${left.length} |`), named)
          const ids = named.slice(
            named.indexOf('ids:') + 4,
            named.indexOf(' | expand:')
          )
          const listed = ids.split(',').filter((id) => id !== '...')
          for (const id of listed) assert.ok(left.map(uuid).includes(id), id)
          assert.ok(listed.length === left.length || ids.endsWith('...'), named)
        }
        // Distinct: consecutive windows differ, so a gate keyed on the frame
        // text alone still sends each one.
        if (call > 0) assert.notEqual(frame.text, frames[call - 1].text)
      })
      // Progress: every rule has been sent whole, within one delivery per rule.
      assert.equal(seen.size, lines.length, `${seen.size}/${lines.length}`)
      assert.ok(frames.length <= lines.length, `${frames.length} deliveries`)
      // Rest: once every rule went out, the mark stops changing.
      const last = frames.at(-1).goldenFingerprint
      assert.equal(
        core.renderWorkingSetFrame(state, parent, { rulesSent: last })
          .goldenFingerprint,
        last
      )
    })
  }

  it('a window charges the Not Shown line it carries, not the longest one possible', async () => {
    const { renderRuleWindowForTesting } = await import('./dist/index.js')
    const scope = wsScope(REPO_ROOT)
    // Two rule lines and a line naming the third fit 3,600 bytes; a reserve
    // for the longest possible line (512 bytes of ids) would not.
    const { parent } = sessionRules([1500, 1500, 1500])
    const window = renderRuleWindowForTesting(wsState(scope), parent, 3600)
    assert.equal(window.branch, 'partial')
    assert.equal(window.shown, 2)
    assert.ok(Buffer.byteLength(window.body) <= 3600, window.body)
    assert.ok(notShown(window.body).includes('count=1 |'), window.body)
  })

  it('change: an edit to any rule, shown or not, restarts the windows at the list head', async () => {
    const core = await import('./dist/index.js')
    const scope = wsScope(REPO_ROOT)
    const { lines, parent } = sessionRules(Array(12).fill(700))
    const state = wsState(scope)
    const frames = deliver(core, state, parent)
    assert.ok(frames.length > 2)
    for (const at of [0, lines.length - 1]) {
      const edited = {
        ...parent,
        golden_rules: lines.map((l, i) => (i === at ? `${l} Edited.` : l))
      }
      for (const frame of frames) {
        const next = core.renderWorkingSetFrame(state, edited, {
          rulesSent: frame.goldenFingerprint
        })
        assert.notEqual(next.goldenFingerprint, frame.goldenFingerprint)
        assert.ok(
          next.text.includes(esc(edited.golden_rules[0])),
          'restarts at the head'
        )
      }
    }
  })

  it('cursor: without a trusted mark the window starts at the list head', async () => {
    const core = await import('./dist/index.js')
    const scope = wsScope(REPO_ROOT)
    const { lines, parent } = sessionRules(Array(8).fill(700))
    const second = deliver(core, wsState(scope), parent)[1]
    // A mark planted in state is not a delivered mark the caller verified.
    const planted = wsState(scope, {
      golden_injected_fingerprint: second.goldenFingerprint
    })
    const frame = core.renderWorkingSetFrame(planted, parent)
    assert.ok(frame.text.includes(esc(lines[0])), frame.text.slice(0, 300))
  })

  it('cursor: a planted mark without a valid MAC never moves the window at the gate', async () => {
    const root = canonicalTempDir('ns-gr-inv-cursor-')
    try {
      const core = await import('./dist/index.js')
      const scope = wsScope(root)
      const { lines, parent } = sessionRules(Array(8).fill(700))
      const windows = deliver(core, wsState(scope), parent)
      // The planted mark names the second-to-last window; only its MAC is bad.
      wsParent(
        root,
        wsState(scope, {
          golden_injected_fingerprint: windows.at(-2).goldenFingerprint,
          golden_injected_mac: 'f'.repeat(64)
        }),
        { golden_rules: parent.golden_rules }
      )
      const text = await core.workingSetInjection(scope, { changed: true })
      assert.ok(
        text.includes(esc(lines[0])),
        'the head window, not the last one'
      )
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('session start: after a compaction or resume every rule arrives whole again', async () => {
    const root = canonicalTempDir('ns-gr-inv-start-')
    try {
      const core = await import('./dist/index.js')
      const scope = wsScope(root)
      const { lines, parent } = sessionRules(Array(8).fill(700))
      wsParent(root, wsState(scope), { golden_rules: parent.golden_rules })
      const run = async (sessionStart) => {
        const seen = new Set()
        for (let call = 0; call < 20; call++) {
          const text = await core.workingSetInjection(
            scope,
            { changed: false },
            call === 0 && sessionStart ? { sessionStart: true } : undefined
          )
          lines.forEach((line, i) => {
            if (text.includes(`| ${esc(line)}\n`)) seen.add(i)
          })
        }
        return seen
      }
      assert.equal((await run(true)).size, lines.length)
      // Rested: an ordinary call has nothing new to send.
      assert.equal((await run(false)).size, 0)
      // Compaction: the session-start hook restarts at the list head.
      assert.equal((await run(true)).size, lines.length)
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it("notices: the session file's not-shown lines are never rendered as rules", async () => {
    const core = await import('./dist/index.js')
    const scope = wsScope(REPO_ROOT)
    const { lines } = sessionRules([300, 300])
    const parent = {
      namespace: 'NeuroStrata',
      golden_rules: [
        ...lines,
        `(+3 more Golden Rules: ids ${uuid(7)}, ${uuid(8)}, ...; call neurostrata_get_snapshot)`
      ]
    }
    for (const text of [
      core.renderWorkingSetFrame(wsState(scope), parent).text,
      core.renderWorkingSetTier0Prefix(wsState(scope), parent).text,
      core.renderWorkingSetCompactionSummary(wsState(scope), parent)
    ]) {
      assert.ok(!/\| \(\+3 more/u.test(text), text)
      assert.ok(!/\[Rules\] rule:\S+ \(/u.test(text), text)
      // The left-out rules are named, with the one the file could not name.
      assert.ok(text.includes(`count=3 | ids:${uuid(7)},${uuid(8)},...`), text)
    }
  })

  it('left out: rules the session file only names stay named pointers and nothing is fetched', async () => {
    const root = canonicalTempDir('ns-gr-inv-pointer-')
    const calls = []
    const server = http.createServer((req, res) => {
      let body = ''
      req.on('data', (chunk) => (body += chunk))
      req.on('end', () => {
        const payload = JSON.parse(body)
        if (payload.params?.name) calls.push(payload.params.name)
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(
          JSON.stringify({
            jsonrpc: '2.0',
            id: payload.id ?? 0,
            result: { content: [{ type: 'text', text: 'unused' }] }
          })
        )
      })
    })
    await new Promise((done) => server.listen(0, '127.0.0.1', done))
    try {
      const core = await import('./dist/index.js')
      core.resetClientForTesting()
      await core.initialize({
        config: {
          namespace: 'NeuroStrata',
          endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
          bearerToken: null,
          strictMode: false,
          requestTimeoutMs: 2000
        },
        tool: { hook: async () => {} },
        hooks: {}
      })
      const scope = wsScope(root)
      const { lines } = sessionRules(Array(4).fill(800))
      const golden_rules = [
        ...lines,
        `(+2 more Golden Rules: ids ${uuid(5)}, ${uuid(6)}; call neurostrata_get_snapshot)`
      ]
      wsParent(root, wsState(scope), { golden_rules })
      const state = await core.loadWorkingSet(scope)
      const parent = { namespace: 'NeuroStrata', golden_rules }
      // The plugin keeps no copy of a rule the daemon did not send (rule
      // a11806d4): no read, no stored rule.
      assert.deepEqual(calls, [])
      assert.equal(
        state.roots.filter((n) => n.kind === 'golden_rule').length,
        0
      )
      // Named as pointers on the prefix and on every window.
      const tier0 = core.renderWorkingSetTier0Prefix(state, parent)
      assert.ok(
        tier0.text.includes(`count=2 | ids:${uuid(5)},${uuid(6)} |`),
        tier0.text
      )
      for (const frame of deliver(core, state, parent))
        assert.ok(
          frame.text.includes(uuid(5)) && frame.text.includes(uuid(6)),
          frame.text
        )
    } finally {
      server.close()
      resetModuleState()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('legacy: an older ids line is read as left-out ids, never as a rule', async () => {
    const root = canonicalTempDir('ns-gr-inv-legacy-ids-')
    try {
      const core = await import('./dist/index.js')
      const scope = wsScope(root)
      const { lines } = sessionRules([200])
      const golden_rules = [
        ...lines,
        `(Golden Rules not shown: ${uuid(3)}, ${uuid(4)})`,
        '(+2 more Golden Rules: call neurostrata_get_snapshot)'
      ]
      wsParent(root, wsState(scope), { golden_rules })
      const state = await core.loadWorkingSet(scope)
      const parent = { namespace: 'NeuroStrata', golden_rules }
      const tier0 = core.renderWorkingSetTier0Prefix(state, parent)
      assert.ok(
        tier0.text.includes(`count=2 | ids:${uuid(3)},${uuid(4)} |`),
        tier0.text
      )
      assert.ok(!tier0.text.includes('Golden Rules not shown'), tier0.text)
      for (const frame of deliver(core, state, parent))
        assert.ok(!frame.text.includes('Golden Rules not shown'), frame.text)
    } finally {
      resetModuleState()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('legacy: a rule copy an unreleased build fetched is dropped on load', async () => {
    const root = canonicalTempDir('ns-gr-inv-legacy-')
    try {
      const core = await import('./dist/index.js')
      const scope = wsScope(root)
      const kept = wsNode('golden:kept', 'golden_rule', {
        summary: 'kept rule text'
      })
      const legacy = wsNode('golden:left-out', 'golden_rule', {
        label: uuid(9),
        memory_type: 'left_out_golden_rule',
        summary: 'removed rule text'
      })
      // Stored roots keep the working set's order: larger byte cost first,
      // then id.
      const roots = [kept, legacy].sort(
        (a, b) => b.byte_cost - a.byte_cost || (a.id < b.id ? -1 : 1)
      )
      wsParent(root, wsState(scope, { roots }), { golden_rules: [] })
      const back = await core.loadWorkingSet(scope)
      assert.deepEqual(
        back.roots.map((node) => node.id),
        ['golden:kept']
      )
      for (const golden_rules of [[], [ruleLine(uuid(2), 'new rule text')]]) {
        const frame = core.renderWorkingSetFrame(back, {
          namespace: 'NeuroStrata',
          golden_rules
        })
        assert.ok(!frame.text.includes('removed rule text'), frame.text)
      }
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('persist: a frame led by a rule over the budget still saves the state', async () => {
    const root = canonicalTempDir('ns-gr-inv-persist-')
    try {
      const core = await import('./dist/index.js')
      const scope = wsScope(root)
      const { parent } = sessionRules([5000, 300])
      wsParent(root, wsState(scope), { golden_rules: parent.golden_rules })
      const state = wsState(scope, { turn_seq: 3 })
      const frame = core.renderWorkingSetFrame(state, parent)
      assert.ok(frame.usedBytes > 4096, String(frame.usedBytes))
      await core.persistWorkingSet(scope, {
        ...state,
        turn_seq: 4,
        used_frame_bytes: frame.usedBytes
      })
      const back = await core.loadWorkingSet(scope)
      assert.equal(back.turn_seq, 4)
      assert.equal(back.used_frame_bytes, frame.usedBytes)
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('lean: a frame that omits delivered rules gives their bytes to the working lines', async () => {
    const core = await import('./dist/index.js')
    const scope = wsScope(REPO_ROOT)
    for (const sizes of [Array(8).fill(700), [5000]]) {
      const { parent } = sessionRules(sizes)
      const state = wsState(scope, {
        roots: [wsNode('file:src/lean.rs', 'file', { summary: 'lean root' })]
      })
      const full = core.renderWorkingSetFrame(state, parent)
      const lean = core.renderWorkingSetFrame(state, parent, {
        omitGoldenRules: true,
        rulesSent: ''
      })
      assert.ok(!lean.text.includes('rule 0 '), lean.text)
      assert.ok(lean.text.includes('file:src/lean.rs'), lean.text)
      assert.equal(lean.goldenFingerprint, full.goldenFingerprint)
      // The lean render keeps the full frame's identity (#670), also when
      // the omitted rules' room lets it carry lines the full frame cannot.
      assert.equal(lean.fingerprint, full.fingerprint)
      assert.equal(lean.usedBytes, Buffer.byteLength(lean.text))
    }
  })

  it('cursor: finding the delivered window costs one hash per window, not per pair', async () => {
    const core = await import('./dist/index.js')
    const scope = wsScope(REPO_ROOT)
    const { parent } = sessionRules(Array(600).fill(160))
    const state = wsState(scope)
    const rest = deliver(core, state, parent, 1000).at(-1).goldenFingerprint
    const hashes = (sent) => {
      const before = core.wsShaCallsForTesting()
      core.renderWorkingSetFrame(state, parent, { rulesSent: sent })
      return core.wsShaCallsForTesting() - before
    }
    // The rest window is the last one the search reaches: at most two marks
    // per position (next= and rest=), never one per pair of positions.
    const extra = hashes(rest) - hashes('')
    assert.ok(extra <= 2 * 600 + 2, `${extra} extra hashes for 600 rules`)
    assert.equal(
      core.renderWorkingSetFrame(state, parent, { rulesSent: rest })
        .goldenFingerprint,
      rest
    )
  })

  it('OpenCode: the prefix carries every rule whole and stays byte-identical', async () => {
    const core = await import('./dist/index.js')
    const scope = wsScope(REPO_ROOT)
    const { lines, parent } = sessionRules(Array(12).fill(700))
    const first = core.renderWorkingSetTier0Prefix(wsState(scope), parent)
    for (const line of lines) assert.ok(first.text.includes(`| ${esc(line)}\n`))
    assert.ok(!first.text.includes(TAG))
    assert.equal(first.rulesLeftOut, false)
    const later = core.renderWorkingSetTier0Prefix(
      wsState(scope, { turn_seq: 9 }),
      { ...parent, task_id: 'other', handoff_note: 'changed' }
    )
    assert.equal(later.text, first.text)
    // The delta still keeps the task header and handoff share.
    const delta = core.renderWorkingSetDeltaFrame(
      wsState(scope),
      { ...parent, task_id: 'task-x', handoff_note: 'h'.repeat(600) },
      { omitImmortalRules: true }
    )
    assert.ok(delta.text.includes('Active Task: task-x'), delta.text)
    assert.ok(delta.text.includes('h'.repeat(WORKING_SET_SUMMARY_MAX_BYTES)))
  })

  it('OpenCode handler: every model call carries every rule whole in the cached prefix', async () => {
    const root = canonicalTempDir('ns-gr-inv-opencode-')
    try {
      const core = await import('./dist/index.js')
      const scope = wsScope(root)
      const { lines } = sessionRules(Array(12).fill(700))
      wsParent(root, wsState(scope), { golden_rules: lines })
      const config = {
        projectRoot: root,
        namespace: 'NeuroStrata',
        intentDetection: { enabled: false, injectReminder: false }
      }
      const call = async () => {
        const ev = {
          sessionID: scope.sessionId,
          system: [{ type: 'text', text: 'host system' }],
          messages: [
            { role: 'user', content: [{ type: 'text', text: 'hello' }] }
          ]
        }
        await core.sessionContextHandler(ev, config)
        return ev.system.map((part) => part.text).join('\n')
      }
      const first = await call()
      for (const line of lines) assert.ok(first.includes(`| ${esc(line)}\n`))
      assert.ok(!first.includes(TAG), first)
      assert.equal(await call(), first)
    } finally {
      rmSync(root, { recursive: true, force: true })
      resetModuleState()
    }
  })

  it('delta: a rules-bearing delta that overflows keeps every rule whole', async () => {
    const core = await import('./dist/index.js')
    const scope = wsScope(REPO_ROOT)
    const { lines, parent } = sessionRules(Array(5).fill(1000))
    for (const maxBytes of [undefined, 600]) {
      const delta = core.renderWorkingSetDeltaFrame(wsState(scope), parent, {
        ...(maxBytes ? { maxBytes } : {})
      })
      for (const line of lines)
        assert.ok(delta.text.includes(`| ${esc(line)}\n`))
    }
  })
})
