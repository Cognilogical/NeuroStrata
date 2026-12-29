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
import { trackedRules } from '../../tests/fixtures/golden-rules-daemon.mjs'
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
    const { text } = core.renderWorkingSetFrame(wsState(scope), parent)
    assert.ok(!/\| \(\+3 more/u.test(text), text)
    // The left-out rules are named, with the one the file could not name.
    assert.ok(text.includes(`count=3 | ids:${uuid(7)},${uuid(8)},...`), text)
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
      // Named as pointers on every window.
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
      for (const frame of deliver(core, state, parent)) {
        assert.ok(
          frame.text.includes(`count=2 | ids:${uuid(3)},${uuid(4)} |`),
          frame.text
        )
        assert.ok(!frame.text.includes('Golden Rules not shown'), frame.text)
      }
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
          notShown: ['r2']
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
      assert.equal(hookRoom('github-cli', 'postToolUse'), 6500)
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

    for (const [harness, big, mid] of [
      ['claude', 11000, 8000],
      ['codex', 9000, 6700]
    ])
      it(`every rule behind one over the limit is named on every hook: ${harness}`, () =>
        withHook(
          [rule('big', big), rule('mid', mid)],
          async ({ core, daemon, written }) => {
            for (let hook = 0; hook < 3; hook++) {
              const reply = {}
              const event = { session_id: 's1' }
              await core.addHookRules(harness, 'PostToolUse', event, reply)
              assert.match(
                reply.additionalContext,
                /count=2 \| ids:big,mid \| not shown in this hook; read it with neurostrata_get_memory\n/
              )
              await written()
            }
            assertAllAnswered(daemon)
          }
        ))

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
        assert.equal(await run('github-cli', 'sessionStart', 7000), LATER)
        assert.deepEqual(daemon.calls, [])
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
          const brief = `${blockOf(LINE)}the task context`
          const reply = { additionalContext: brief }
          const event = { session_id: 's1', agent_id: 'a1' }
          await core.addHookRules('claude', 'SubagentStart', event, reply)
          assert.equal(reply.additionalContext, brief)
        }
      ))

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

    it('a deadline in the middle gives back what was not shown', async () => {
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
          // The unanswered ask carried the first give-back, so it is repeated.
          assert.deepEqual(
            new Set(daemon.givenBack),
            new Set(daemon.calls.map((call) => call.request_id))
          )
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
        'plain host text'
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
    const summary = core.renderWorkingSetCompactionSummary(
      wsState(scope, {
        roots: [wsNode('rule:one', 'golden_rule', { summary: 'stored rule' })]
      }),
      {
        task_id: 'task-5',
        golden_rules: [
          'file rule',
          '(+2 more Golden Rules: ids a, b; call neurostrata_get_snapshot)'
        ]
      }
    )
    assert.match(summary, /task-5/)
    assert.ok(
      !/\[Rules\]|stored rule|file rule|Not Shown/u.test(summary),
      summary
    )
  })
})
