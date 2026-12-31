import { hookRunnerRulesTests } from '../../tests/fixtures/golden-rules-daemon.mjs'
import test from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import { spawnSync } from 'node:child_process'
import {
  existsSync,
  mkdtempSync,
  mkdirSync,
  readFileSync,
  rmSync,
  writeFileSync
} from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  canonicalTempDir,
  writeMarker
} from '../../tests/fixtures/root-marker-layout.mjs'
import {
  assertLeanPreToolUse,
  runHookAgainstRecordingDaemon
} from '../../tests/fixtures/hook-runner-daemon.mjs'
import plugin, {
  detectTaskIntentsLocal,
  parseGuardValidate,
  parseFileMemoryHits,
  resolveConfig,
  NeuroStrataMCPClient,
  adapterStatus,
  onTurnEnd,
  fetchContextPlan,
  resetClientForTesting,
  prefetchMemoriesForFile,
  SUBAGENT_CONTEXT_MARKER,
  buildSubagentContextHeader,
  injectSubagentPrompt,
  __workingSetTest
} from './dist/index.js'

function resetModuleState() {
  resetClientForTesting()
}

const CODEX_RUNNER = fileURLToPath(new URL('./cli-hook.mjs', import.meta.url))

function writeCodexWorkingSetParent(root, goldenRule = 'claim before editing') {
  writeMarker(root, 'gc-codex')
  writeFileSync(
    join(root, '.NeuroStrata', 'neurostrata-plugin.json'),
    JSON.stringify({ endpoint: 'http://127.0.0.1:1/mcp', requestTimeoutMs: 50 })
  )
  writeFileSync(
    join(root, '.NeuroStrata', 'active_session.json'),
    JSON.stringify({
      namespace: 'gc-codex',
      session_id: 'ses-codex-gc',
      task_id: 'task-codex-gc',
      status: 'in_progress',
      golden_rules: [goldenRule]
    })
  )
}

function runCodexReply(event, root) {
  const env = { ...process.env }
  delete env.NEUROSTRATA_NAMESPACE
  delete env.CLAUDE_PROJECT_DIR
  const run = spawnSync(process.execPath, [CODEX_RUNNER], {
    input: JSON.stringify(event),
    cwd: root,
    env,
    encoding: 'utf8',
    timeout: 30000
  })
  assert.equal(run.status, 0, run.stderr)
  return { reply: JSON.parse(run.stdout), stdout: run.stdout }
}

test('Plugin.define exports V2 setup and registers execute.before hook', async () => {
  assert.ok(plugin.id.startsWith('neurostrata'))
  assert.equal(typeof plugin.setup, 'function')

  let registeredHook = null
  let registeredCallback = null
  const ctx = {
    config: {
      namespace: 'test-ns',
      endpoint: 'http://127.0.0.1:1/mcp',
      bearerToken: 'test-token',
      strictMode: true,
      requestTimeoutMs: 100
    },
    tool: {
      hook: async (name, cb) => {
        registeredHook = name
        registeredCallback = cb
      }
    }
  }

  await plugin.setup(ctx)
  assert.equal(registeredHook, 'execute.before')
  assert.equal(typeof registeredCallback, 'function')

  // Non-mutating tool passes through without throwing
  await registeredCallback({
    tool: 'read',
    input: { path: 'foo' },
    sessionID: 's1'
  })

  // Mutating tool invokes guard_validate and fails closed when core unreachable
  await assert.rejects(
    () =>
      registeredCallback({
        tool: 'write',
        input: { path: 'foo.txt', content: 'bar' },
        sessionID: 's1'
      }),
    /Guard validation unavailable/
  )
})

test('parseGuardValidate and detectTaskIntentsLocal', () => {
  const verdict = parseGuardValidate(
    JSON.stringify({
      verdict: {
        bucket: 'DeterministicReject',
        reasons: ['claim task first']
      },
      rule_ids_triggered: ['r1']
    })
  )
  assert.equal(verdict.verdict, 'reject')
  assert.deepEqual(verdict.reasons, ['claim task first'])

  const intents = detectTaskIntentsLocal('TODO: wire up validation later')
  assert.equal(intents.length, 1)
  assert.equal(intents[0].marker, 'todo:')
})

// ─── Mock local HTTP JSON-RPC server for healthy daemon round-trip ───

function makeMockRpcResponse(id, resultObj, errorObj = null) {
  return JSON.stringify({
    jsonrpc: '2.0',
    id,
    ...(errorObj ? { error: errorObj } : { result: resultObj })
  })
}

function createMockDaemonServer(port = 0) {
  // Cross-test call counter, surfaced so tests can assert a deduped touch
  // did not re-query the daemon.
  const counters = { memoriesForFile: 0 }
  return new Promise((resolve) => {
    const server = http.createServer((req, res) => {
      if (req.method !== 'POST') {
        res.writeHead(405)
        res.end()
        return
      }
      let body = ''
      req.on('data', (chunk) => (body += chunk))
      req.on('end', () => {
        try {
          const payload = JSON.parse(body)
          const id = payload.id ?? 0
          const method = payload.method
          if (method === 'tools/list') {
            res.writeHead(200, { 'Content-Type': 'application/json' })
            res.end(
              makeMockRpcResponse(id, {
                tools: [
                  { name: 'neurostrata_guard_validate' },
                  { name: 'neurostrata_task_create' },
                  { name: 'neurostrata_get_snapshot' },
                  { name: 'neurostrata_append_log' },
                  { name: 'neurostrata_search_memory' },
                  { name: 'neurostrata_context_plan' },
                  { name: 'neurostrata_memories_for_file' }
                ]
              })
            )
            return
          }
          if (method === 'tools/call') {
            const params = payload.params ?? {}
            const name = params.name ?? params.arguments?.name
            if (
              name === 'neurostrata_context_plan' &&
              params.arguments?.trigger === 'file_touch'
            ) {
              counters.memoriesForFile++
              counters.fileTouchArgs = params.arguments
              res.writeHead(200, { 'Content-Type': 'application/json' })
              res.end(
                makeMockRpcResponse(id, {
                  content: [
                    {
                      type: 'text',
                      text: JSON.stringify({
                        files: (params.arguments?.files ?? []).map((path) => ({
                          path,
                          memories: [
                            {
                              id: 'mem-rule-1',
                              valid_from: '2026-01-01T00:00:00Z',
                              memory_type: 'rule',
                              content:
                                'Always claim a task before editing files.'
                            },
                            {
                              id: 'mem-fact-2',
                              valid_from: '2026-01-02T00:00:00Z',
                              memory_type: 'fact',
                              content:
                                'The daemon serves MCP on 127.0.0.1:34343.'
                            }
                          ]
                        }))
                      })
                    }
                  ]
                })
              )
              return
            }
            // Healthy pass for guard; snapshot / log / search return ready + unlocked
            if (name === 'neurostrata_get_snapshot') {
              res.writeHead(200, { 'Content-Type': 'application/json' })
              res.end(
                makeMockRpcResponse(id, {
                  content: [
                    {
                      type: 'text',
                      text: '{"status":"ready","preflight_unlocked":true}'
                    }
                  ]
                })
              )
              return
            }
            if (name === 'neurostrata_append_log') {
              res.writeHead(200, { 'Content-Type': 'application/json' })
              res.end(
                makeMockRpcResponse(id, {
                  content: [
                    {
                      type: 'text',
                      text: '{"status":"ready","preflight_unlocked":true,"logged":true}'
                    }
                  ]
                })
              )
              return
            }
            if (name === 'neurostrata_search_memory') {
              res.writeHead(200, { 'Content-Type': 'application/json' })
              res.end(
                makeMockRpcResponse(id, {
                  content: [
                    {
                      type: 'text',
                      text: '{"status":"ready","unlocked_preflight":true}'
                    }
                  ]
                })
              )
              return
            }
            if (name === 'neurostrata_context_plan') {
              res.writeHead(200, { 'Content-Type': 'application/json' })
              res.end(
                makeMockRpcResponse(id, {
                  content: [
                    { type: 'text', text: '{"schema_version":"v1","items":[]}' }
                  ]
                })
              )
              return
            }
            if (name === 'neurostrata_guard_validate') {
              res.writeHead(200, { 'Content-Type': 'application/json' })
              res.end(
                makeMockRpcResponse(id, {
                  content: [
                    {
                      type: 'text',
                      text: '{"verdict":{"bucket":"Pass"},"rule_ids_triggered":[]}'
                    }
                  ]
                })
              )
              return
            }
            // Unknown tool → error response
            res.writeHead(200, { 'Content-Type': 'application/json' })
            res.end(
              makeMockRpcResponse(id, null, {
                code: -32601,
                message: 'Unknown tool'
              })
            )
            return
          }
          // Unknown method
          res.writeHead(200, { 'Content-Type': 'application/json' })
          res.end(
            makeMockRpcResponse(id, null, {
              code: -32601,
              message: 'Unknown method'
            })
          )
        } catch {
          res.writeHead(400)
          res.end()
        }
      })
    })
    server.listen(port, () => {
      const addr = server.address()
      resolve({ server, url: `http://127.0.0.1:${addr.port}/mcp`, counters })
    })
  })
}

// ─── (a) Healthy daemon round-trip + adapter status "ready" / unlocked ───

test('Healthy mock daemon: JSON-RPC 2.0 round-trip and unlocked pre-flight', async () => {
  const { server, url } = await createMockDaemonServer()
  try {
    const client = new NeuroStrataMCPClient({
      endpoint: url,
      token: 'mock-token',
      timeoutMs: 2000
    })

    // Snapshot
    const snapshotText = await client.callTool('neurostrata_get_snapshot', {})
    const snapshot = JSON.parse(snapshotText)
    assert.equal(snapshot.status, 'ready')
    assert.equal(snapshot.preflight_unlocked, true)

    // Append log
    const logText = await client.callTool('neurostrata_append_log', {
      tags: ['test']
    })
    const log = JSON.parse(logText)
    assert.equal(log.status, 'ready')
    assert.equal(log.preflight_unlocked, true)
    assert.equal(log.logged, true)

    // Search memory
    const searchText = await client.callTool('neurostrata_search_memory', {
      query: 'preflight'
    })
    const search = JSON.parse(searchText)
    assert.equal(search.status, 'ready')
    assert.equal(search.unlocked_preflight, true)

    // Adapter status via initialize on a healthy endpoint should report ready
    const ctxHealthy = {
      config: {
        namespace: 'healthy-ns',
        endpoint: url,
        bearerToken: 'mock-token',
        strictMode: false,
        requestTimeoutMs: 500
      },
      tool: { hook: async () => {} }
    }
    await plugin.setup(ctxHealthy)
    const status = adapterStatus()
    assert.equal(
      status.state,
      'ready',
      'adapter should be ready with healthy daemon'
    )
    assert.equal(status.endpoint, url)
  } finally {
    server.close()
  }
})

// ─── (b) Unreachable daemon fail-open fallback (degraded / unavailable) ───

test('Unreachable daemon fail-open fallback keeps degraded endpoint visible', async () => {
  // Intentionally use unreachable endpoint (127.0.0.1:1)
  const ctxUnreachable = {
    config: {
      namespace: 'fail-open',
      endpoint: 'http://127.0.0.1:1/mcp',
      bearerToken: null,
      strictMode: true,
      requestTimeoutMs: 100
    },
    tool: {
      hook: async (name, cb) => {
        // Mutating tool should throw because guard is unreachable
        if (name === 'execute.before') {
          await assert.rejects(
            () =>
              cb({
                tool: 'write',
                input: { path: 'x.txt', content: 'y' },
                sessionID: 's1'
              }),
            /Guard validation unavailable/
          )
        }
      }
    }
  }
  await plugin.setup(ctxUnreachable)
  const status = adapterStatus()
  assert.equal(
    status.endpoint,
    'http://127.0.0.1:1/mcp',
    'degraded endpoint preserved'
  )
  assert.equal(
    status.state,
    'unavailable',
    'adapter should be unavailable when daemon unreachable'
  )
})

// ─── (c) onTurnEnd + fetchContextPlan ───

test('onTurnEnd resolves without throwing', async () => {
  await onTurnEnd({ role: 'user', content: 'TODO: track this work' })
  await onTurnEnd({ role: 'assistant', content: 'no intents here' })
})

test('fetchContextPlan calls neurostrata_context_plan and returns text', async () => {
  const { server, url } = await createMockDaemonServer()
  try {
    const ctx = {
      config: {
        namespace: 'ctx-ns',
        endpoint: url,
        bearerToken: 'mock-token',
        strictMode: false,
        requestTimeoutMs: 500
      },
      tool: { hook: async () => {} }
    }
    await plugin.setup(ctx)
    const text = await fetchContextPlan({
      namespace: 'ctx-ns',
      query: 'foo',
      max_items: 2
    })
    assert.equal(typeof text, 'string')
    assert.ok(text.includes('schema_version') || text.includes('items'))
  } finally {
    server.close()
  }
})

test('fetchContextPlan throws when MCP client not initialized', async () => {
  // Drop the cached client so the module is back to "not initialized".
  resetClientForTesting()
  await assert.rejects(
    () => fetchContextPlan({ namespace: 'ctx-ns' }),
    /NeuroStrata MCP client not initialized/
  )
})

// ─── (d) File-touch prefetch (design §4.5) ───

test('parseFileMemoryHits reads hits and memories arrays', () => {
  const asHits = parseFileMemoryHits(
    JSON.stringify({
      hits: [{ id: 'm1', valid_from: 't0', memory_type: 'rule', content: 'x' }]
    })
  )
  assert.equal(asHits.length, 1)
  assert.equal(asHits[0].id, 'm1')

  const asMemories = parseFileMemoryHits(
    JSON.stringify({
      memories: [
        { id: 'm2', valid_from: 't1', memory_type: 'fact', content: 'y' }
      ]
    })
  )
  assert.equal(asMemories.length, 1)
  assert.equal(asMemories[0].id, 'm2')

  // A hit without an id can never be deduped, so it is never surfaced.
  const noId = parseFileMemoryHits(
    JSON.stringify({
      hits: [
        { valid_from: 't2', content: 'z' },
        { id: 'm3', content: 'w' }
      ]
    })
  )
  assert.equal(noId.length, 1)
  assert.equal(noId[0].id, 'm3')
})

test('prefetchMemoriesForFile: one file_touch call; stateless without a session', async () => {
  const { server, url, counters } = await createMockDaemonServer()
  try {
    await plugin.setup({
      config: {
        namespace: 'prefetch-ns',
        endpoint: url,
        bearerToken: 'mock-token',
        strictMode: false,
        requestTimeoutMs: 500
      },
      tool: { hook: async () => {} }
    })
    counters.memoriesForFile = 0
    const first = await prefetchMemoriesForFile('prefetch-ns', 'src/foo.rs')
    assert.equal(first.length, 2)
    assert.ok(first[0].startsWith('[NeuroStrata rule mem-rule-1'))
    assert.ok(first[1].startsWith('[NeuroStrata fact mem-fact-2'))
    assert.equal(counters.memoriesForFile, 1)
    assert.equal(counters.fileTouchArgs.trigger, 'file_touch')
    assert.deepEqual(counters.fileTouchArgs.files, ['src/foo.rs'])
    assert.equal(counters.fileTouchArgs.session_id, undefined, 'stateless')
    assert.deepEqual(await prefetchMemoriesForFile('prefetch-ns', '   '), [])
    assert.equal(counters.memoriesForFile, 1, 'a blank path sends nothing')
  } finally {
    server.close()
  }
})

test('injectSubagentPrompt prepends context header once and is idempotent', () => {
  const target = { prompt: 'Original prompt text' }
  const namespace = 'test-ns'
  const taskId = 'task-123'

  // First call should inject
  const first = injectSubagentPrompt(target, namespace, taskId)
  assert.equal(first, true, 'first call returns true')
  assert.ok(target.prompt.includes(SUBAGENT_CONTEXT_MARKER))
  assert.ok(
    target.prompt.startsWith(
      `### NeuroStrata Task & Graph Context (AUTO-INJECTED BY NEUROSTRATA PLUGIN)`
    )
  )
  assert.ok(target.prompt.includes(`Namespace: \`${namespace}\``))
  assert.ok(target.prompt.includes(`Active Task ID: \`${taskId}\``))
  assert.ok(target.prompt.endsWith('Original prompt text'))

  // Second call should be idempotent (no double-injection)
  const second = injectSubagentPrompt(target, namespace, taskId)
  assert.equal(second, false, 'second call returns false')
  // Header embeds the marker twice (title line + body reference); assert count
  // stability across repeated injection rather than an exact count of 1.
  const afterFirst = (
    target.prompt.match(/### NeuroStrata Task & Graph Context/g) || []
  ).length
  assert.ok(afterFirst >= 1, 'header injected at least once')
  assert.equal(
    injectSubagentPrompt(target, namespace, taskId),
    false,
    'third call is also a no-op'
  )
  assert.equal(
    (target.prompt.match(/### NeuroStrata Task & Graph Context/g) || []).length,
    afterFirst,
    'idempotent: no additional markers injected'
  )

  // Missing prompt property returns false
  const noPrompt = { other: 'data' }
  assert.equal(injectSubagentPrompt(noPrompt, namespace, taskId), false)

  // null prompt property returns false
  const nullPrompt = { prompt: null }
  assert.equal(injectSubagentPrompt(nullPrompt, namespace, taskId), false)
})

test('buildSubagentContextHeader includes required fields', () => {
  const header = buildSubagentContextHeader('my-ns', 'task-abc')
  assert.ok(header.includes('### NeuroStrata Task & Graph Context'))
  assert.ok(header.includes('AUTO-INJECTED BY NEUROSTRATA PLUGIN'))
  assert.ok(header.includes('Namespace: \`my-ns\`'))
  assert.ok(header.includes('Active Task ID: \`task-abc\`'))
  assert.ok(header.includes('Graph-First Lookup Rule'))
  assert.ok(header.includes('neurostrata_memories_for_file'))
  assert.ok(header.includes('neurostrata_search_memory'))

  // With null taskId
  const headerNull = buildSubagentContextHeader('other-ns', null)
  assert.ok(
    headerNull.includes('Active Task ID: \`unclaimed (claim a task first)\`')
  )
})

test('working-set GC PostToolUse records context without unsupported fields', () => {
  const root = canonicalTempDir('ns-codex-ws-result-')
  try {
    writeCodexWorkingSetParent(root)
    const raw = `HEAD${'x'.repeat(4000)}TAIL`
    const { reply, stdout } = runCodexReply(
      {
        hook_event_name: 'PostToolUse',
        session_id: 'ses-codex-gc',
        turn_id: 'turn-codex-1',
        tool_name: 'Read',
        tool_use_id: 'tool-codex-1',
        tool_input: { file_path: 'src/a.ts' },
        tool_response: raw,
        cwd: root
      },
      root
    )
    assert.deepEqual(Object.keys(reply), ['hookSpecificOutput'])
    assert.deepEqual(Object.keys(reply.hookSpecificOutput).sort(), [
      'additionalContext',
      'hookEventName'
    ])
    assert.equal(reply.hookSpecificOutput.hookEventName, 'PostToolUse')
    assert.match(
      reply.hookSpecificOutput.additionalContext,
      /task:task-codex-gc/
    )
    assert.ok(!stdout.includes(raw))
    assert.ok(!stdout.includes('updatedMCPToolOutput'))
    assert.ok(!stdout.includes('suppressOutput'))
    assert.ok(!stdout.includes('updatedToolOutput'))
    const state = JSON.parse(
      readFileSync(join(root, '.NeuroStrata', 'active_session.json'), 'utf8')
    ).working_set
    assert.equal(state.tool_output_digests.length, 1)
    assert.equal(state.tool_output_digests[0].read_count, 1)
    assert.equal(
      state.turn_seq,
      0,
      'a result hook without a shared stop cannot advance'
    )
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('a Codex subagent gets a changed frame and the main agent still gets it', () => {
  const root = canonicalTempDir('ns-codex-gr-sub-')
  try {
    writeCodexWorkingSetParent(root, 'claim before editing')
    runCodexReply(
      {
        hook_event_name: 'SessionStart',
        session_id: 'ses-codex-gc',
        cwd: root
      },
      root
    )
    // Codex 0.170 sends a spawned agent's hooks with the parent session id
    // plus agent_id (seen in a live run).
    const touch = (id, file, extra = {}) =>
      runCodexReply(
        {
          hook_event_name: 'PostToolUse',
          session_id: 'ses-codex-gc',
          tool_name: 'Read',
          tool_use_id: id,
          tool_input: { file_path: file },
          tool_response: 'ok',
          cwd: root,
          ...extra
        },
        root
      ).reply
    const sub = touch('s1', 'src/s.ts', { agent_id: 'agent-1' })
    assert.match(sub.hookSpecificOutput.additionalContext, /src\/s\.ts/)
    const main = touch('m1', 'src/s.ts')
    assert.match(main.hookSpecificOutput.additionalContext, /src\/s\.ts/)
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('working-set GC SessionStart UserPromptSubmit and Stop emit native shapes', () => {
  const root = canonicalTempDir('ns-codex-ws-context-')
  try {
    writeCodexWorkingSetParent(root)
    const start = runCodexReply(
      {
        hook_event_name: 'SessionStart',
        session_id: 'ses-codex-gc',
        cwd: root
      },
      root
    ).reply
    assert.deepEqual(Object.keys(start), ['hookSpecificOutput'])
    assert.deepEqual(Object.keys(start.hookSpecificOutput).sort(), [
      'additionalContext',
      'hookEventName'
    ])
    assert.equal(start.hookSpecificOutput.hookEventName, 'SessionStart')
    assert.match(
      start.hookSpecificOutput.additionalContext,
      /task:task-codex-gc/
    )

    const repeat = runCodexReply(
      {
        hook_event_name: 'UserPromptSubmit',
        session_id: 'ses-codex-gc',
        cwd: root
      },
      root
    ).reply
    // No daemon answers here, so only the line that says so is left.
    assert.doesNotMatch(
      repeat.hookSpecificOutput.additionalContext,
      /Active Context/
    )

    const sessionFile = join(root, '.NeuroStrata', 'active_session.json')
    const session = JSON.parse(readFileSync(sessionFile, 'utf8'))
    session.handoff_note = 'changed codex note'
    writeFileSync(sessionFile, JSON.stringify(session))
    const prompt = runCodexReply(
      {
        hook_event_name: 'UserPromptSubmit',
        session_id: 'ses-codex-gc',
        turn_id: 'turn-codex-prompt',
        cwd: root
      },
      root
    ).reply
    assert.equal(prompt.hookSpecificOutput.hookEventName, 'UserPromptSubmit')
    assert.match(
      prompt.hookSpecificOutput.additionalContext,
      /changed codex note/
    )
    assert.deepEqual(
      runCodexReply(
        {
          hook_event_name: 'Stop',
          session_id: 'ses-codex-gc',
          turn_id: 'turn-codex-stop',
          cwd: root
        },
        root
      ).reply,
      { continue: true }
    )
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('a Stop with a pending frame advances the turn but preserves the sent marks (F0512)', () => {
  const root = canonicalTempDir('ns-codex-ws-stop-')
  try {
    writeCodexWorkingSetParent(root)
    const path = join(root, '.NeuroStrata', 'active_session.json')
    const read = () => JSON.parse(readFileSync(path, 'utf8')).working_set
    const touch = (id, file) =>
      runCodexReply(
        {
          hook_event_name: 'PostToolUse',
          session_id: 'ses-codex-gc',
          tool_name: 'Read',
          tool_use_id: id,
          tool_input: { file_path: file },
          tool_response: 'ok',
          cwd: root
        },
        root
      ).reply
    const start = runCodexReply(
      {
        hook_event_name: 'SessionStart',
        session_id: 'ses-codex-gc',
        cwd: root
      },
      root
    ).reply
    assert.match(
      start.hookSpecificOutput.additionalContext,
      /task:task-codex-gc/
    )
    touch('t1', 'src/a.ts')
    const before = read()
    // A note lands after the frame was rendered: the Stop frame is stale.
    const parent = JSON.parse(readFileSync(path, 'utf8'))
    parent.handoff_note = 'pending stop note'
    writeFileSync(path, JSON.stringify(parent))
    assert.deepEqual(
      runCodexReply(
        {
          hook_event_name: 'Stop',
          session_id: 'ses-codex-gc',
          turn_id: 'turn-stop-1',
          cwd: root
        },
        root
      ).reply,
      { continue: true }
    )
    const stopped = read()
    // The turn advanced (the boundary ran), but nothing was delivered: the
    // marks and the byte count must be the ones the next call will compare.
    assert.ok(stopped.turn_seq > before.turn_seq)
    assert.equal(stopped.frame_fingerprint, before.frame_fingerprint)
    assert.equal(
      stopped.last_injected_fingerprint,
      before.last_injected_fingerprint
    )
    assert.equal(stopped.used_frame_bytes, before.used_frame_bytes)
    const next = touch('t2', 'src/b.ts')
    assert.match(
      next.hookSpecificOutput.additionalContext,
      /pending stop note/,
      'the pending frame is still owed after Stop'
    )
    const delivered = read()
    assert.notEqual(
      delivered.last_injected_fingerprint,
      before.last_injected_fingerprint
    )
    // The delivered frame is marked: a quiet tool call adds no second copy.
    const quiet = touch('t2', 'src/b.ts')
    assert.ok(
      !(quiet.hookSpecificOutput.additionalContext ?? '').includes(
        'pending stop note'
      )
    )
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('UserPromptSubmit preserves typed edges in the working set', () => {
  const root = canonicalTempDir('ns-codex-ws-edges-')
  try {
    writeCodexWorkingSetParent(root)
    const path = join(root, '.NeuroStrata', 'active_session.json')
    const parent = JSON.parse(readFileSync(path, 'utf8'))
    const rootNode = {
      id: 'file:src/a.ts',
      kind: 'file',
      label: 'file:src/a.ts',
      summary: 'a',
      governing_ids: [],
      byte_cost: 0,
      last_touched_turn: 0,
      expand_tool: 'neurostrata_memories_for_file',
      path: 'src/a.ts'
    }
    rootNode.byte_cost = Buffer.byteLength(
      `[Root] ${rootNode.id} | ${rootNode.summary} | expand:${rootNode.expand_tool}\n`
    )
    const young = {
      id: 'mem:r1',
      kind: 'memory',
      label: 'mem:r1',
      summary: 'r1',
      governing_ids: [],
      byte_cost: 0,
      last_touched_turn: 0,
      expand_tool: 'neurostrata_get_memory'
    }
    young.byte_cost = Buffer.byteLength(
      `[Young] ${young.id} | ${young.summary} | expand:${young.expand_tool}\n`
    )
    parent.working_set = {
      version: 1,
      project_id: __workingSetTest.projectId(root),
      namespace: 'gc-codex',
      session_id: 'ses-codex-gc',
      epoch: 0,
      turn_seq: 0,
      active_turn_id: null,
      recent_event_ids: [],
      max_frame_bytes: 4096,
      max_idle_turns: 3,
      used_frame_bytes: 0,
      frame_fingerprint: '0'.repeat(64),
      last_injected_fingerprint: '0'.repeat(64),
      roots: [rootNode],
      young_gen: [young],
      evicted_stubs: [],
      edges: [
        {
          from: 'file:src/a.ts',
          to: 'mem:r1',
          kind: 'GOVERNS',
          weight_bps: 10000,
          last_touched_turn: 0
        }
      ],
      tool_output_stubs: [],
      tool_output_digests: []
    }
    writeFileSync(path, JSON.stringify(parent))
    const reply = runCodexReply(
      {
        hook_event_name: 'UserPromptSubmit',
        session_id: 'ses-codex-gc',
        prompt: 'inspect file:src/a.ts',
        cwd: root
      },
      root
    ).reply
    assert.equal(reply.hookSpecificOutput.hookEventName, 'UserPromptSubmit')
    assert.match(
      reply.hookSpecificOutput.additionalContext,
      /task:task-codex-gc/
    )
    assert.deepEqual(Object.keys(reply.hookSpecificOutput).sort(), [
      'additionalContext',
      'hookEventName'
    ])
    const persisted = JSON.parse(readFileSync(path, 'utf8')).working_set
    assert.deepEqual(persisted.edges, parent.working_set.edges)
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('working-set GC failures and unknown events return neutral success', () => {
  const root = canonicalTempDir('ns-codex-ws-failure-')
  try {
    mkdirSync(join(root, '.codex', 'plugins'), { recursive: true })
    writeFileSync(join(root, '.codex', 'plugins', 'neurostrata.json'), '{')
    // A failed hook answers `{}` for every event but PreToolUse (#425).
    for (const hook_event_name of [
      'PostToolUse',
      'SessionStart',
      'UserPromptSubmit',
      'SubagentStart',
      'UnknownEvent'
    ]) {
      assert.deepEqual(
        runCodexReply({ hook_event_name, cwd: root }, root).reply,
        {}
      )
    }
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

// ── PR #400: event-specific hook failure replies ────────────────────────
test('hook runner replies in the shape of the failing event (#400)', async () => {
  const { spawnSync } = await import('node:child_process')
  const { mkdtempSync, mkdirSync, writeFileSync, rmSync } = await import(
    'node:fs'
  )
  const { tmpdir } = await import('node:os')
  const { join, dirname } = await import('node:path')
  const { fileURLToPath } = await import('node:url')
  const runner = fileURLToPath(new URL('./cli-hook.mjs', import.meta.url))
  const base = mkdtempSync(join(tmpdir(), 'ns-400-codex-runner-'))
  try {
    const config = join(base, '.codex', 'plugins', 'neurostrata.json')
    mkdirSync(dirname(config), { recursive: true })
    writeFileSync(config, '{ broken json')
    const env = { ...process.env }
    delete env.NEUROSTRATA_NAMESPACE
    delete env.CLAUDE_PROJECT_DIR
    delete env.NEUROSTRATA_HOOK_EVENT
    const run = (event) =>
      spawnSync(process.execPath, [runner], {
        input: JSON.stringify(event),
        cwd: base,
        env,
        encoding: 'utf8',
        timeout: 30000
      })
    const stop = run({
      hook_event_name: 'Stop',
      cwd: base,
      session_id: 'failing'
    })
    assert.equal(
      stop.status,
      2,
      `Stop must exit 2; stderr=${stop.stderr.slice(0, 200)}`
    )
    assert.equal(stop.stdout.trim(), '{}')
    const pre = run({
      hook_event_name: 'PreToolUse',
      cwd: base,
      tool_name: 'Write',
      tool_input: {}
    })
    assert.equal(pre.status, 0)
    const reply = JSON.parse(pre.stdout)
    assert.equal(reply.hookSpecificOutput.hookEventName, 'PreToolUse')
    assert.equal(reply.hookSpecificOutput.permissionDecision, 'deny')
    // An event without a permission decision answers {}, whether the bundle
    // lacks its handler or the hook failed; Codex rejects a decision on
    // SessionStart and PreCompact.
    for (const name of [
      'SessionStart',
      'SessionEnd',
      'PreCompact',
      'PostToolUse'
    ]) {
      const quiet = run({
        hook_event_name: name,
        cwd: base,
        session_id: 'failing'
      })
      assert.equal(quiet.status, 0, name)
      assert.deepEqual(JSON.parse(quiet.stdout), {}, name)
    }
  } finally {
    rmSync(base, { recursive: true, force: true })
  }
})

test('SubagentStart reaches the launch context instead of a no-op', () => {
  const root = canonicalTempDir('ns-codex-subagent-start-')
  try {
    writeCodexWorkingSetParent(root)
    const { reply } = runCodexReply(
      {
        hook_event_name: 'SubagentStart',
        session_id: 'ses-codex-gc',
        cwd: root
      },
      root
    )
    // The daemon is unreachable: the fail-closed advisory still proves the
    // event reached the plugin handler rather than the no-op reply.
    assert.match(
      reply.hookSpecificOutput?.additionalContext ?? '',
      /task context unavailable for subagent/
    )
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
})

test('Codex manifest paths resolve from the repository root', () => {
  const repoRoot = join(dirname(CODEX_RUNNER), '..', '..')
  const manifest = JSON.parse(
    readFileSync(
      join(repoRoot, '.codex', 'plugins', 'neurostrata.json'),
      'utf8'
    )
  )
  for (const key of ['cliHookRunner', 'entry']) {
    const rel = manifest[key]
    assert.equal(typeof rel, 'string', `${key} should be a string`)
    assert.ok(!rel.startsWith('/'), `${key} must be repo-root-relative: ${rel}`)
    const resolved = join(repoRoot, rel)
    assert.ok(
      existsSync(resolved),
      `${key} does not resolve from repo root: ${rel} -> ${resolved}`
    )
  }
})

test('cli-hook truncation cuts on grapheme clusters (F0229)', () => {
  const src = readFileSync(
    fileURLToPath(new URL('./cli-hook.mjs', import.meta.url)),
    'utf8'
  )
  const start = src.indexOf('const MAX_HOOK_TOOL_OUTPUT_BYTES')
  const end = src.indexOf('function textResult')
  assert.ok(start > 0 && end > start, 'truncateHookOutput block not found')
  const fn = new Function(
    src.slice(start, end) + '; return truncateHookOutput;'
  )()
  const marker = '\n[truncated by NeuroStrata hook]'
  const budget = 16384 - Buffer.byteLength(marker)
  // A family emoji (four code points joined by ZWJ) placed so a code-point
  // cut would keep only its first member plus the trailing ZWJ is dropped
  // whole.
  const family = '👨\u200d👩\u200d👧\u200d👦'
  const filler = 'a'.repeat(budget - 7)
  const split = fn(filler + family + 'b'.repeat(100))
  assert.ok(split.endsWith(marker), 'missing truncation marker')
  assert.ok(Buffer.byteLength(split) <= 16384, 'byte budget exceeded')
  const kept = split.slice(0, -marker.length)
  assert.equal(kept, filler, 'a cut must not split a grapheme cluster')
  assert.ok(!kept.endsWith('\u200d'), 'trailing ZWJ would join the marker')
  // A combining mark never survives without its base.
  const combining = 'e\u0301'.repeat(20)
  const base = 'a'.repeat(budget - 1)
  const marked = fn(base + combining)
  const keptMarks = marked.slice(0, -marker.length)
  assert.equal(keptMarks, base)
  assert.ok(!/[\u0300-\u036f]/.test(keptMarks), 'lone combining mark kept')
})

test('a PreToolUse through the runner, in the Codex spelling, skips the task listing and the capability probe', async () => {
  // One process per event: the guard resolves the session's task itself.
  const run = await runHookAgainstRecordingDaemon({
    runner: CODEX_RUNNER,
    event: (root) => ({
      hook_event_name: 'PreToolUse',
      session_id: 'ses-codex-lean',
      cwd: root,
      tool_name: 'Bash',
      tool_input: { command: 'cargo build' }
    })
  })
  assertLeanPreToolUse(assert, run, 'ses-codex-lean')
})

test('session start, compact and end through the runner each post one neurostrata_session_report', async () => {
  for (const [hook, kind] of [
    ['SessionStart', 'start'],
    ['PreCompact', 'compact'],
    ['SessionEnd', 'end']
  ]) {
    const run = await runHookAgainstRecordingDaemon({
      runner: CODEX_RUNNER,
      event: (root) => ({
        hook_event_name: hook,
        session_id: 'ses-lc',
        cwd: root
      })
    })
    assert.equal(run.status, 0, run.stderr)
    const reports = run.calls.filter(
      (c) =>
        c.method === 'tools/call' && c.name === 'neurostrata_session_report'
    )
    assert.equal(reports.length, 1, `${hook}: ${JSON.stringify(run.calls)}`)
    assert.equal(reports[0].args.kind, kind, hook)
  }
})

const codexHooks = hookRunnerRulesTests({
  label: 'codex',
  launch: true,
  waitsForStart: true,
  oneDeadline: true,
  longRule: 'named',
  runner: () => CODEX_RUNNER,
  event: (hook_event_name) => ({
    hook_event_name,
    session_id: 'ses-rules',
    ...(hook_event_name === 'SessionStart' ? { source: 'startup' } : {}),
    ...(hook_event_name === 'UserPromptSubmit' ? { prompt: 'go on' } : {}),
    ...(hook_event_name.endsWith('ToolUse')
      ? {
          tool_name: 'Bash',
          tool_input: { command: 'npm test' },
          tool_response: 'ok'
        }
      : {})
  })
})

test('session start asks for the rules although its report hangs', async () => {
  await codexHooks(async ({ state, hook }) => {
    state.stallReports = true
    const shown = (await hook('SessionStart')).hookSpecificOutput
      .additionalContext
    assert.match(shown, /claim a task first/)
    assert.doesNotMatch(shown, /Golden Rules could not be loaded/)
    // The daemon has no reset yet, so no call may be recorded.
    assert.ok(state.calls.every((call) => call.stateless))
  })
})

test('the time node takes to start counts against the session start deadline', async () => {
  await codexHooks(async ({ state, hook }) => {
    const block =
      'data:text/javascript,Atomics.wait(new%20Int32Array(new%20SharedArrayBuffer(4)),0,0,1600)'
    const start = await hook(
      'SessionStart',
      {},
      { hookEnv: { NODE_OPTIONS: `--import ${block}` } }
    )
    assert.match(
      start.hookSpecificOutput.additionalContext,
      /Golden Rules could not be loaded/
    )
    assert.deepEqual(state.calls, [])
  })
})

// The fields of Codex 0.179.0: a subagent's hooks name the parent's session
// and the agent, and no SessionStart follows its compaction.
test('codex: a compaction inside a subagent brings its rules again', () =>
  codexHooks(async ({ hook }) => {
    const subagent = {
      agent_id: '01a2c65e-4c2d-73f2-83a6-c0d9a76295ea',
      agent_type: 'default'
    }
    const shows = async () =>
      (
        await hook('PostToolUse', subagent)
      ).hookSpecificOutput?.additionalContext?.includes('claim a task first') ??
      false
    assert.equal(await shows(), true)
    assert.equal(await shows(), false)
    await hook('PreCompact', { ...subagent, trigger: 'auto' })
    await hook('PostCompact', { ...subagent, trigger: 'auto' })
    assert.equal(await shows(), true)
    assert.equal(await shows(), false)
  }))
