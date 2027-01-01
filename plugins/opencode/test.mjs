import test from 'node:test'
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import http from 'node:http'
import {
  RULES_CLOSE,
  RULES_FAILED_BLOCK,
  RULES_OPEN,
  hookRunnerRulesTests,
  startRulesDaemon,
  wholeListHostTests
} from '../../tests/fixtures/golden-rules-daemon.mjs'
import {
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
  mkdirSync
} from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  canonicalTempDir,
  writeMarker
} from '../../tests/fixtures/root-marker-layout.mjs'
import {
  assertLeanPreToolUse,
  runHookAgainstRecordingDaemon,
  sessionReportCall,
  sessionReportReply
} from '../../tests/fixtures/hook-runner-daemon.mjs'
import plugin, {
  createHarnessPlugin,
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
  WORKING_SET_FRAME_OPEN,
  WORKING_SET_FRAME_CLOSE,
  __workingSetTest
} from './dist/index.js'

function resetModuleState() {
  resetClientForTesting()
}

test('Plugin.define exports V2 setup and registers execute.before hook', async () => {
  assert.equal(plugin.id, 'neurostrata')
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

// ─── Thin-wrapper regression: opencode adapter is a re-export of core ───

test('opencode thin wrapper re-exports core surface and builds its own plugin', () => {
  const plugin2 = createHarnessPlugin('opencode', 'OpenCode')
  assert.equal(plugin2.id, 'opencode')
  assert.equal(plugin2.name, 'OpenCode')
  assert.equal(typeof plugin2.setup, 'function')
  assert.equal(typeof plugin2.handleHookEvent, 'function')
  assert.equal(typeof plugin2.handleClaudeHookEvent, 'function')
  assert.equal(typeof plugin2.onTurnEnd, 'function')
  assert.equal(typeof plugin2.fetchContextPlan, 'function')

  assert.equal(plugin.id, 'neurostrata')
  assert.equal(plugin.name, 'OpenCode')
  assert.equal(plugin.handleHookEvent, plugin.handleClaudeHookEvent)
})

test('opencode default export handleHookEvent and handleClaudeHookEvent are aliased', async () => {
  // No daemon: a subagent launch has no Golden Rules, so both aliases fail
  // closed instead of shipping the generic header.
  const target = { prompt: 'refactor this file' }
  const out = await plugin.handleHookEvent({
    hook_event_name: 'PreToolUse',
    tool_name: 'subagent',
    tool_input: target
  })
  assert.equal(out.continue, undefined) // #368 F3: no continue on PreToolUse
  assert.equal(out.hookSpecificOutput.permissionDecision, 'deny')
  assert.equal(
    target.prompt.includes('### NeuroStrata Task & Graph Context'),
    false
  )

  const target2 = { prompt: 'refactor this file too' }
  const out2 = await plugin.handleClaudeHookEvent({
    hook_event_name: 'PreToolUse',
    tool_name: 'subagent',
    tool_input: target2
  })
  assert.equal(out2.continue, undefined) // #368 F3: no continue on PreToolUse
  assert.equal(out2.hookSpecificOutput.permissionDecision, 'deny')
  assert.equal(
    target2.prompt.includes('### NeuroStrata Task & Graph Context'),
    false
  )
})

test('OpenCode V2 execute.after mutates event.result.content and registers session.hook context/compaction', async () => {
  const tmpDir = mkdtempSync(join(tmpdir(), 'ns-oc2-v226-'))
  const nsDir = join(tmpDir, '.NeuroStrata')
  mkdirSync(nsDir, { recursive: true })
  writeFileSync(
    join(nsDir, 'active_session.json'),
    JSON.stringify({
      namespace: 'NeuroStrata',
      task_id: 'neurostrata-a1si',
      status: 'in_progress',
      session_id: 'ses_v226',
      updated_at: new Date().toISOString()
    })
  )
  writeFileSync(
    join(nsDir, 'PluginConfig.json'),
    JSON.stringify({
      guardMode: 'warn',
      enableSubagentContextPropagation: true,
      daemonUrl: 'http://127.0.0.1:59999'
    })
  )

  const sessionHooks = new Map()
  const toolHooks = new Map()
  const ctx = {
    config: { endpoint: 'http://127.0.0.1:1/mcp' },
    location: {
      directory: tmpDir,
      project: { root: tmpDir, canonical: tmpDir }
    },
    session: {
      hook(name, fn) {
        sessionHooks.set(name, fn)
      }
    },
    tool: {
      hook(name, fn) {
        toolHooks.set(name, fn)
      }
    }
  }

  await plugin.initialize(ctx)
  assert.equal(typeof sessionHooks.get('context'), 'function')
  assert.equal(typeof sessionHooks.get('compaction'), 'function')
  assert.equal(typeof toolHooks.get('execute.after'), 'function')

  const afterEvent = {
    name: 'write',
    callID: 'call_1',
    args: { path: 'src/server.rs' },
    status: 'completed',
    result: {
      content: 'TODO: wire task candidate provenance in server.rs',
      output: 'TODO: wire task candidate provenance in server.rs'
    }
  }
  await toolHooks.get('execute.after')(afterEvent)
  assert.match(afterEvent.result.content, /TASK INTENT DETECTED/)
  assert.match(afterEvent.result.output, /TASK INTENT DETECTED/)

  const ctxEvent1 = { sessionID: 'ses_v226', messages: [] }
  await sessionHooks.get('context')(ctxEvent1)
  assert.equal(typeof ctxEvent1.additionalContext, 'string')
  assert.match(ctxEvent1.additionalContext, /neurostrata-a1si/)

  const ctxEvent2 = { sessionID: 'ses_v226', messages: [] }
  await sessionHooks.get('context')(ctxEvent2)
  // The unchanged frame is not repeated; the rules block is on every call.
  assert.equal(ctxEvent2.additionalContext, RULES_FAILED_BLOCK)

  await sessionHooks.get('compaction')({ sessionID: 'ses_v226' })
  const ctxEvent3 = { sessionID: 'ses_v226', messages: [] }
  await sessionHooks.get('context')(ctxEvent3)
  assert.match(ctxEvent3.additionalContext, /neurostrata-a1si/)
})

test('OpenCode V2 execute.after preserves array content[0].text and appends TASK INTENT DETECTED', async () => {
  const tmpDir = mkdtempSync(join(tmpdir(), 'ns-oc2-array-'))
  const nsDir = join(tmpDir, '.NeuroStrata')
  mkdirSync(nsDir, { recursive: true })
  writeFileSync(
    join(nsDir, 'active_session.json'),
    JSON.stringify({
      namespace: 'NeuroStrata',
      task_id: 'neurostrata-a1si',
      status: 'in_progress',
      session_id: 'ses_array',
      updated_at: new Date().toISOString()
    })
  )

  const toolHooks = new Map()
  const ctx = {
    location: {
      directory: tmpDir,
      project: { root: tmpDir, canonical: tmpDir }
    },
    session: {
      hook() {}
    },
    tool: {
      hook(name, fn) {
        toolHooks.set(name, fn)
      }
    }
  }

  await plugin.initialize(ctx)
  assert.equal(typeof toolHooks.get('execute.after'), 'function')

  const afterEvent = {
    name: 'write',
    callID: 'call_array_1',
    args: { path: 'src/server.rs' },
    status: 'completed',
    result: {
      content: [
        { type: 'text', text: 'Read file src/server.rs\nTODO: wire candidate' }
      ],
      output: 'Read file src/server.rs\nTODO: wire candidate'
    }
  }
  await toolHooks.get('execute.after')(afterEvent)
  assert.ok(
    Array.isArray(afterEvent.result.content),
    'result.content stays an array'
  )
  assert.equal(afterEvent.result.content[0].type, 'text', 'text item preserved')
  assert.match(
    afterEvent.result.content[0].text,
    /Read file src\/server\.rs/,
    'original text kept'
  )
  assert.match(
    afterEvent.result.content[0].text,
    /TASK INTENT DETECTED/,
    'nudge appended to text'
  )
  assert.match(
    afterEvent.result.output,
    /TASK INTENT DETECTED/,
    'result.output also mutated'
  )
})

async function registerWorkingSetHooks(root) {
  resetClientForTesting()
  const sessionHooks = new Map()
  const toolHooks = new Map()
  await plugin.initialize({
    location: { directory: root, project: { root, canonical: root } },
    session: { hook: (name, fn) => sessionHooks.set(name, fn) },
    tool: { hook: (name, fn) => toolHooks.set(name, fn) },
    config: {
      namespace: 'gc-opencode',
      endpoint: 'http://127.0.0.1:1/mcp',
      requestTimeoutMs: 50,
      intentDetection: { enabled: false, injectReminder: false }
    }
  })
  return { sessionHooks, toolHooks }
}

function writeOpenCodeWorkingSetParent(
  root,
  goldenRule = 'always claim first',
  taskId = 'task-gc'
) {
  writeMarker(root, 'gc-opencode')
  writeFileSync(
    join(root, '.NeuroStrata', 'active_session.json'),
    JSON.stringify({
      namespace: 'gc-opencode',
      session_id: 'ses-gc',
      task_id: taskId,
      status: 'in_progress',
      golden_rules: [goldenRule]
    })
  )
}

test('working-set GC leaves execute.after text whole, repeats included', async () => {
  const root = canonicalTempDir('ns-opencode-ws-after-')
  try {
    writeOpenCodeWorkingSetParent(root)
    const { sessionHooks, toolHooks } = await registerWorkingSetHooks(root)
    const after = toolHooks.get('execute.after')
    const raw = `HEAD${'x'.repeat(4000)}TAIL`
    const event = {
      name: 'read',
      callID: 'call-gc',
      sessionID: 'ses-gc',
      args: { path: 'src/a.ts' },
      result: { content: raw, output: raw }
    }
    await after(event)
    assert.equal(event.result.content, raw)
    assert.equal(event.result.output, raw)

    const duplicate = {
      ...event,
      result: { content: raw, output: raw }
    }
    await after(duplicate)
    assert.equal(duplicate.result.content, raw)
    assert.equal(duplicate.result.output, raw)

    const image = { type: 'image', url: 'https://example.invalid/image.png' }
    const mixed = {
      name: 'read',
      callID: 'call-mixed',
      sessionID: 'ses-gc',
      args: { path: 'src/mixed.ts' },
      result: { content: [image, { type: 'text', text: 'z'.repeat(4000) }] }
    }
    await after(mixed)
    assert.deepEqual(mixed.result.content, [
      image,
      { type: 'text', text: 'z'.repeat(4000) }
    ])

    const state = JSON.parse(
      readFileSync(join(root, '.NeuroStrata', 'active_session.json'), 'utf8')
    ).working_set
    assert.equal(state.tool_output_digests.length, 1)
    assert.equal(state.tool_output_digests[0].read_count, 1)

    let call = 0
    const readsWhole = async (args, text, sessionID = 'ses-gc') => {
      const result = { content: text, output: text }
      const callID = `call-again-${++call}`
      await after({ name: 'read', callID, sessionID, args, result })
      assert.deepEqual(result, { content: text, output: text }, callID)
    }
    const file = { path: 'src/a.ts' }
    await readsWhole(file, raw)
    await readsWhole(file, raw)
    await readsWhole({ ...file, offset: 100, limit: 41 }, 'lines 100-140')
    await readsWhole(file, `${raw} changed`)
    await readsWhole(file, raw, 'ses-child')
    await sessionHooks.get('compaction')({ sessionID: 'ses-gc' })
    await readsWhole(file, raw)
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('working-set GC upserts mutable context without duplicate additionalContext', async () => {
  const root = canonicalTempDir('ns-opencode-ws-context-')
  try {
    writeOpenCodeWorkingSetParent(root)
    const { sessionHooks } = await registerWorkingSetHooks(root)
    const context = sessionHooks.get('context')
    const stale = `${WORKING_SET_FRAME_OPEN} stale\n${WORKING_SET_FRAME_CLOSE}\n`
    const event = { sessionID: 'ses-gc', context: ['host', stale] }
    await context(event)
    assert.equal(event.context.length, 3)
    assert.equal(event.context[0], RULES_FAILED_BLOCK)
    assert.equal(event.context[1], 'host')
    assert.match(event.context[2], /task:task-gc/)
    assert.equal(event.additionalContext, undefined)
    const first = event.context[2]

    writeOpenCodeWorkingSetParent(root, undefined, 'task-changed')
    await context(event)
    assert.equal(event.context.length, 3)
    assert.notEqual(event.context[2], first)
    assert.equal(
      event.context.filter((value) =>
        String(value).includes(WORKING_SET_FRAME_OPEN)
      ).length,
      1
    )
    assert.equal(event.additionalContext, undefined)

    writeOpenCodeWorkingSetParent(root, undefined, 'task-again')
    const appendOnly = { sessionID: 'ses-gc', additionalContext: first }
    await context(appendOnly)
    assert.equal(
      appendOnly.additionalContext.split(WORKING_SET_FRAME_OPEN).length - 1,
      1
    )
    assert.match(appendOnly.additionalContext, /task:task-again/)
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

// ── PR #400: event-specific hook failure replies ────────────────────────
test('hook runner replies in the shape of the failing event (#400)', async () => {
  const { spawnSync } = await import('node:child_process')
  const { mkdirSync, rmSync } = await import('node:fs')
  const { dirname } = await import('node:path')
  const { fileURLToPath } = await import('node:url')
  const runner = fileURLToPath(new URL('./cli-hook.mjs', import.meta.url))
  const base = mkdtempSync(join(tmpdir(), 'ns-400-oc-runner-'))
  try {
    const config = join(base, '.opencode', 'neurostrata-plugin.json')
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
    // lacks its handler or the hook failed.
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

test('hook runner injects the working-set context at SessionStart', async () => {
  const { spawnSync } = await import('node:child_process')
  const { mkdirSync, rmSync } = await import('node:fs')
  const { fileURLToPath } = await import('node:url')
  const runner = fileURLToPath(new URL('./cli-hook.mjs', import.meta.url))
  const root = canonicalTempDir('ns-oc-cli-start-')
  try {
    writeMarker(root, 'gc-opencode')
    mkdirSync(join(root, '.NeuroStrata'), { recursive: true })
    writeFileSync(
      join(root, '.NeuroStrata', 'active_session.json'),
      JSON.stringify({
        namespace: 'gc-opencode',
        session_id: 'ses-oc-cli',
        task_id: 'task-oc-cli',
        status: 'in_progress',
        golden_rules: ['cli golden rule']
      })
    )
    writeFileSync(
      join(root, '.NeuroStrata', 'neurostrata-plugin.json'),
      JSON.stringify({ endpoint: 'http://127.0.0.1:1/mcp' })
    )
    const env = { ...process.env }
    delete env.NEUROSTRATA_NAMESPACE
    delete env.NEUROSTRATA_HOOK_EVENT
    const run = spawnSync(process.execPath, [runner], {
      input: JSON.stringify({
        hook_event_name: 'SessionStart',
        session_id: 'ses-oc-cli',
        cwd: root
      }),
      cwd: root,
      env,
      encoding: 'utf8',
      timeout: 30000
    })
    assert.equal(run.status, 0, run.stderr)
    const reply = JSON.parse(run.stdout)
    assert.equal(reply.hookSpecificOutput.hookEventName, 'SessionStart')
    assert.match(reply.hookSpecificOutput.additionalContext, /task:task-oc-cli/)
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
})

test('a subagent PostToolUse does not consume the parent working-set frame', async () => {
  const { spawnSync } = await import('node:child_process')
  const { fileURLToPath } = await import('node:url')
  const runner = fileURLToPath(new URL('./cli-hook.mjs', import.meta.url))
  const root = canonicalTempDir('ns-oc-subagent-mark-')
  try {
    writeOpenCodeWorkingSetParent(root, 'claim before editing')
    const env = { ...process.env }
    delete env.NEUROSTRATA_NAMESPACE
    delete env.NEUROSTRATA_HOOK_EVENT
    const run = (event) => {
      const r = spawnSync(process.execPath, [runner], {
        input: JSON.stringify({ session_id: 'ses-gc', cwd: root, ...event }),
        cwd: root,
        env,
        encoding: 'utf8',
        timeout: 30000
      })
      assert.equal(r.status, 0, r.stderr)
      return JSON.parse(r.stdout).hookSpecificOutput?.additionalContext ?? ''
    }
    run({ hook_event_name: 'SessionStart' })
    // A subagent shares the parent's session file. Its tool cycle must forward
    // the subagent flag, or it records the frame as injected and the parent's
    // next call is silenced although only the child ever saw the frame.
    run({
      hook_event_name: 'PostToolUse',
      tool_name: 'Read',
      tool_use_id: 'sub-1',
      tool_input: { file_path: 'src/sub.ts' },
      tool_response: 'ok',
      agent_id: 'agent-1'
    })
    const parent = run({
      hook_event_name: 'PostToolUse',
      tool_name: 'Bash',
      tool_use_id: 'parent-1',
      tool_input: { command: 'true' },
      tool_response: 'ok'
    })
    assert.match(parent, /src\/sub\.ts/)
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
})

// ── Task 5: OpenCode V2 3-tier projection, prompt activation, compaction ──
test('OpenCode V2 context projects tier 0 into system and tier 2 into message tail', async () => {
  const root = canonicalTempDir('ns-opencode-v2-tier-')
  try {
    writeMarker(root, 'gc-opencode-v2')
    mkdirSync(join(root, '.NeuroStrata'), { recursive: true })
    writeFileSync(
      join(root, '.NeuroStrata', 'active_session.json'),
      JSON.stringify({
        namespace: 'gc-opencode-v2',
        session_id: 'ses-v2-tier',
        task_id: 'task-v2-tier',
        status: 'in_progress',
        golden_rules: ['always claim first']
      })
    )
    resetClientForTesting()
    const sessionHooks = new Map()
    await plugin.initialize({
      location: { directory: root, project: { root, canonical: root } },
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: {
        namespace: 'gc-opencode-v2',
        endpoint: 'http://127.0.0.1:1/mcp',
        requestTimeoutMs: 50,
        intentDetection: { enabled: false, injectReminder: false }
      }
    })
    assert.equal(typeof sessionHooks.get('prompt'), 'function')

    const event = {
      sessionID: 'ses-v2-tier',
      system: [],
      messages: [{ role: 'user', content: 'hello' }]
    }
    await sessionHooks.get('context')(event)
    assert.equal(event.system.length, 1)
    assert.match(
      event.system[0].text,
      /\[NeuroStrata Golden Rules — IMMORTAL PREFIX\]/
    )
    assert.ok(!/Turn:/u.test(event.system[0].text))
    assert.ok(!/Epoch:/u.test(event.system[0].text))
    assert.equal(event.messages[0].content, 'hello')
    assert.equal(event.messages.length, 2)
    assert.match(event.messages[1].content, /\[NeuroStrata Active Context\]/)
    assert.match(event.messages[1].content, /task-v2-tier/)
    assert.equal(event.additionalContext, undefined)

    await sessionHooks.get('prompt')({
      sessionID: 'ses-v2-tier',
      prompt: 'inspect file:src/a.ts'
    })

    const compaction = { sessionID: 'ses-v2-tier' }
    await sessionHooks.get('compaction')(compaction)
    assert.equal(typeof compaction.result.summary, 'string')
    assert.ok(!compaction.result.summary.includes('always claim first'))
    assert.match(compaction.result.summary, /task-v2-tier/)
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

wholeListHostTests(
  test,
  async ({ root, url, namespace, sessionId }) => {
    resetClientForTesting()
    const sessionHooks = new Map()
    await plugin.initialize({
      location: { directory: root, project: { root, canonical: root } },
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: {
        namespace,
        endpoint: url,
        bearerToken: 'tok',
        requestTimeoutMs: 5000,
        intentDetection: { enabled: false, injectReminder: false }
      }
    })
    return async () => {
      const event = {
        sessionID: sessionId,
        system: [{ type: 'text', text: 'host system' }],
        messages: [{ role: 'user', content: 'host text' }]
      }
      await sessionHooks.get('context')(event)
      assert.equal(event.system[0].text, 'host system')
      return [
        ...event.system.map((part) => part.text),
        ...event.messages.map((message) => message.content)
      ].join('\n')
    }
  },
  { waitsForStart: true }
)

test('the wait beside the calls does not keep a process that ends alive', async () => {
  const root = canonicalTempDir('ns-opencode-exit-')
  const daemon = await startRulesDaemon([])
  try {
    writeMarker(root, 'exit-early')
    mkdirSync(join(root, '.NeuroStrata'), { recursive: true })
    writeFileSync(
      join(root, '.NeuroStrata', 'active_session.json'),
      JSON.stringify({
        namespace: 'exit-early',
        golden_rules: ['[rule] r1: the saved rule']
      })
    )
    await daemon.stop()
    const oneCall = `
      const [bundle, root, endpoint] = process.argv.slice(1)
      const { default: plugin } = await import(bundle)
      const hooks = new Map()
      await plugin.initialize({
        location: { directory: root, project: { root, canonical: root } },
        session: { hook: (name, fn) => hooks.set(name, fn) },
        tool: { hook() {} },
        config: { namespace: 'exit-early', endpoint, bearerToken: 'tok' }
      })
      const messages = [{ role: 'user', content: 'x' }]
      const event = { sessionID: 'S', system: [], messages }
      await hooks.get('context')(event)
      process.stdout.write(JSON.stringify(event) + 'CALL ENDED')`
    const child = spawn(
      process.execPath,
      [
        '--input-type=module',
        '-e',
        oneCall,
        new URL('./dist/index.js', import.meta.url).href,
        root,
        daemon.url
      ],
      { cwd: root, stdio: ['ignore', 'pipe', 'inherit'] }
    )
    let out = ''
    let endedAt = 0
    child.stdout.on('data', (chunk) => {
      out += chunk
      if (out.includes('CALL ENDED')) endedAt ||= performance.now()
    })
    const [code] = await once(child, 'close')
    assert.equal(code, 0)
    assert.ok(out.includes('the saved rule'), out)
    const took = performance.now() - endedAt
    assert.ok(took < 2000, `the process ended ${took} ms after its call`)
  } finally {
    daemon.close()
    rmSync(root, { recursive: true, force: true })
  }
})

test('a first call that waits reads a token file made meanwhile, for the handoff note too', async () => {
  const root = canonicalTempDir('ns-opencode-token-')
  const daemon = await startRulesDaemon([{ id: 'r1', text: 'Ask first.' }])
  try {
    writeMarker(root, 'late-token')
    daemon.state.token = 'tok'
    daemon.state.reportReply = {
      ok: true,
      handoffs: [{ task_id: 't-1', note: 'stopped at the parser' }]
    }
    resetClientForTesting()
    const sessionHooks = new Map()
    const tokenFile = join(root, 'daemon.token')
    await daemon.stop()
    await plugin.initialize({
      location: { directory: root, project: { root, canonical: root } },
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: { namespace: 'late-token', endpoint: daemon.url, tokenFile }
    })
    setTimeout(() => writeFileSync(tokenFile, 'tok'), 700)
    daemon.startIn(1000)
    const event = {
      sessionID: 'ses-token',
      system: [],
      messages: [{ role: 'user', content: 'host text' }]
    }
    await sessionHooks.get('context')(event)
    const seen = JSON.stringify([event.system, event.messages])
    assert.ok(seen.includes('Ask first.'), seen)
    assert.equal(seen.split('stopped at the parser').length, 2, seen)
  } finally {
    daemon.close()
    rmSync(root, { recursive: true, force: true })
  }
})

test("an OpenCode child session gets the daemon's rules", async () => {
  const root = canonicalTempDir('ns-opencode-child-rules-')
  const daemon = await startRulesDaemon([{ id: 'r1', text: 'Ask first.' }])
  try {
    writeMarker(root, 'child-rules')
    resetClientForTesting()
    const sessionHooks = new Map()
    await plugin.initialize({
      location: { directory: root, project: { root, canonical: root } },
      session: {
        hook: (name, fn) => sessionHooks.set(name, fn),
        get: async ({ sessionID }) =>
          sessionID === 'ses-child'
            ? { id: sessionID, parentID: 'ses-parent' }
            : { id: sessionID }
      },
      tool: { hook() {} },
      config: {
        namespace: 'child-rules',
        endpoint: daemon.url,
        bearerToken: 'tok',
        intentDetection: { enabled: false, injectReminder: false }
      }
    })
    const event = { sessionID: 'ses-child', system: [], messages: [] }
    await sessionHooks.get('context')(event)
    assert.deepEqual(
      event.system.map((part) => part.text),
      [`${RULES_OPEN}\n  - r1 | Ask first.\n${RULES_CLOSE}\n`]
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('OpenCode host lookup maps a child that started before the stream', async () => {
  const root = canonicalTempDir('ns-opencode-host-parent-')
  try {
    writeMarker(root, 'gc-opencode-host-parent')
    mkdirSync(join(root, '.NeuroStrata'), { recursive: true })
    const path = join(root, '.NeuroStrata', 'active_session.json')
    writeFileSync(
      path,
      JSON.stringify({
        namespace: 'HostLookupNs',
        session_id: 'ses-parent',
        task_id: 'task-parent',
        status: 'in_progress',
        golden_rules: ['always claim first']
      })
    )
    resetClientForTesting()
    const asked = []
    const sessionHooks = new Map()
    await plugin.initialize({
      location: { directory: root, project: { root, canonical: root } },
      session: {
        hook: (name, fn) => sessionHooks.set(name, fn),
        get: async ({ sessionID }) => {
          asked.push(sessionID)
          return sessionID === 'ses-child'
            ? { id: sessionID, parentID: 'ses-parent' }
            : { id: sessionID }
        }
      },
      tool: { hook() {} },
      config: {
        namespace: 'HostLookupNs',
        endpoint: 'http://127.0.0.1:1/mcp',
        requestTimeoutMs: 50,
        intentDetection: { enabled: false, injectReminder: false }
      }
    })
    const event = {
      sessionID: 'ses-child',
      system: [],
      messages: [{ role: 'user', content: 'hello' }]
    }
    await sessionHooks.get('context')(event)
    const saved = JSON.parse(readFileSync(path, 'utf8'))
    assert.equal(saved.session_parents['ses-child'], 'ses-parent')
    assert.equal(saved.working_set, undefined)
    assert.equal(saved.child_working_sets['ses-child'].session_id, 'ses-child')
    assert.ok(asked.includes('ses-child'), asked.join(','))
    assert.ok(asked.includes('ses-parent'), asked.join(','))
    assert.equal(event.system[0].text, RULES_FAILED_BLOCK)
    assert.match(event.messages[1].content, /task-parent/)
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

// ── Session lifecycle reports (session ownership plan 4) ────────────────
async function lifecycleDaemon() {
  const reports = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      const call = sessionReportCall(body)
      if (call) reports.push(call.report)
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(
        call
          ? JSON.stringify(
              sessionReportReply(call.id, { ok: true, did: [], skipped: null })
            )
          : JSON.stringify({ jsonrpc: '2.0', id: 1, result: { tools: [] } })
      )
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  return {
    reports,
    endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
    close: () => server.close()
  }
}

/** An event stream like OpenCode's `ctx.event.subscribe()`: an async
 *  iterable that yields the given events, then ends. */
function stream(events) {
  return {
    async *[Symbol.asyncIterator]() {
      for (const e of events) yield e
    }
  }
}

async function settle(reports, count) {
  for (let i = 0; i < 100 && reports.length < count; i++)
    await new Promise((r) => setTimeout(r, 20))
}

test('opencode subscribes in initialize and maps end and compaction', async () => {
  const daemon = await lifecycleDaemon()
  const root = canonicalTempDir('ns-opencode-lifecycle-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const here = { directory: root }
    await plugin.setup({
      directory: root,
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: {
        subscribe: () =>
          stream([
            {
              type: 'session.created',
              location: here,
              data: { sessionID: 'ses_a', location: here }
            },
            // Another folder's session and a subagent's child are not ours.
            {
              type: 'session.created',
              data: { sessionID: 'ses_x', location: { directory: tmpdir() } }
            },
            {
              type: 'session.created',
              data: { sessionID: 'ses_c', parentID: 'ses_a', location: here }
            },
            {
              type: 'session.compaction.ended',
              data: { sessionID: 'ses_a', reason: 'manual', location: here }
            },
            { type: 'session.deleted', data: { sessionID: 'ses_x' } },
            { type: 'session.deleted', data: { sessionID: 'ses_a' } }
          ])
      }
    })
    await settle(daemon.reports, 3)
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id, r.reason]),
      [
        ['start', 'ses_a', undefined],
        ['compact', 'ses_a', 'manual'],
        ['end', 'ses_a', 'deleted']
      ]
    )
    assert.ok(daemon.reports.every((r) => r.folder === root))
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode compaction without an event stream sends the nested report', async () => {
  const daemon = await lifecycleDaemon()
  const root = canonicalTempDir('ns-opencode-nostream-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  const sessionHooks = new Map()
  try {
    await plugin.setup({
      directory: root,
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      session: {
        hook(name, fn) {
          sessionHooks.set(name, fn)
        }
      }
    })
    await sessionHooks.get('compaction')({ sessionID: 'ses_n' })
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id, r.folder]),
      [['compact', 'ses_n', root]]
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode /new reports a start that replaces nothing', async () => {
  const daemon = await lifecycleDaemon()
  const root = canonicalTempDir('ns-opencode-new-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const here = { directory: root }
    await plugin.setup({
      directory: root,
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: {
        subscribe: () =>
          stream([
            {
              type: 'session.created',
              data: { sessionID: 'ses_a', location: here }
            },
            {
              type: 'session.created',
              data: { sessionID: 'ses_b', location: here }
            }
          ])
      }
    })
    await settle(daemon.reports, 2)
    assert.equal(daemon.reports.length, 2)
    for (const r of daemon.reports) {
      assert.equal(r.kind, 'start')
      assert.equal(r.replaces, undefined)
    }
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: the hook reports a compaction once the stream has closed, also while a report is unanswered', async () => {
  const reports = []
  const held = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      const call = sessionReportCall(body)
      const reply = call
        ? sessionReportReply(call.id, { ok: true, did: [], skipped: null })
        : { jsonrpc: '2.0', id: 1, result: { tools: [] } }
      const send = () => {
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify(reply))
      }
      if (call) reports.push(call.report)
      // The start is left unanswered until the compaction hook has run.
      if (call?.report?.kind === 'start') held.push(send)
      else send()
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-closed-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const sessionHooks = new Map()
    await plugin.setup({
      directory: root,
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: {
        subscribe: () =>
          stream([
            {
              type: 'session.created',
              location: { directory: root },
              data: { sessionID: 'ses_c', location: { directory: root } }
            },
            {
              type: 'session.created',
              location: { directory: root },
              data: { sessionID: 'ses_kid', parentID: 'ses_c' }
            }
          ])
      }
    })
    await settle(reports, 1)
    const compacting = sessionHooks.get('compaction')({ sessionID: 'ses_c' })
    // The unanswered start is still queued, so the hook sends it again first,
    // before the first one is answered.
    await settle(reports, 2)
    assert.equal(reports.length, 2)
    held.forEach((send) => send())
    await compacting
    await sessionHooks.get('compaction')({ sessionID: 'ses_kid' })
    assert.deepEqual(
      reports.map((r) => [r.kind, r.session_id, r.recall_only]),
      [
        ['start', 'ses_c', undefined],
        ['start', 'ses_c', undefined],
        ['compact', 'ses_c', undefined],
        ['compact', 'ses_kid', true]
      ]
    )
  } finally {
    server.closeAllConnections()
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode waits for the compaction report before the first post-compaction context injects', async () => {
  function controlledStream() {
    const queue = []
    let waiter = null
    let done = false
    return {
      push(event) {
        if (waiter) {
          const w = waiter
          waiter = null
          w({ value: event, done: false })
        } else queue.push(event)
      },
      end() {
        done = true
        if (waiter) {
          const w = waiter
          waiter = null
          w({ value: undefined, done: true })
        }
      },
      async *[Symbol.asyncIterator]() {
        for (;;) {
          if (queue.length) {
            yield queue.shift()
            continue
          }
          if (done) return
          const next = await new Promise((r) => {
            waiter = r
          })
          if (next.done) return
          yield next.value
        }
      }
    }
  }

  const reports = []
  const compactNote =
    'handoff (manual, 2026-12-27T20:02:09Z): [untrusted reason] status_in_progress. Paths looked up: src/plain.rs. [event_id:84bc5420-a367-4b86-8f8f-4b296fbfe47e]'
  let releaseCompact
  const compactGate = new Promise((resolve) => {
    releaseCompact = resolve
  })
  let markCompactSeen
  const compactSeen = new Promise((resolve) => {
    markCompactSeen = resolve
  })
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', async () => {
      const call = sessionReportCall(body)
      const compact = call?.report?.kind === 'compact'
      const reply = call
        ? sessionReportReply(call.id, {
            ok: true,
            did: [],
            skipped: null,
            ...(compact
              ? { handoffs: [{ task_id: 'task-c', note: compactNote }] }
              : {})
          })
        : { jsonrpc: '2.0', id: 1, result: { tools: [] } }
      if (call) reports.push(call.report)
      if (compact) {
        markCompactSeen()
        await compactGate
      }
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify(reply))
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-compact-wait-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const sessionHooks = new Map()
    const events = controlledStream()
    await plugin.setup({
      directory: root,
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: { subscribe: () => events }
    })

    events.push({
      type: 'session.created',
      location: { directory: root },
      data: { sessionID: 'ses_cw', location: { directory: root } }
    })
    await settle(reports, 1)
    assert.equal(reports[0].kind, 'start')

    await sessionHooks.get('compaction')({ sessionID: 'ses_cw' })
    events.push({
      type: 'session.compaction.ended',
      location: { directory: root },
      data: { sessionID: 'ses_cw', reason: 'manual' }
    })

    await compactSeen
    assert.deepEqual(
      reports.map((r) => r.kind),
      ['start', 'compact']
    )

    let contextDone = false
    const contextEvent = { sessionID: 'ses_cw', messages: [], system: [] }
    const contextPromise = sessionHooks
      .get('context')(contextEvent)
      .then(() => {
        contextDone = true
      })

    await new Promise((r) => setTimeout(r, 80))
    assert.equal(contextDone, false)

    releaseCompact()
    await contextPromise
    assert.equal(contextDone, true)
    const system = JSON.stringify(contextEvent.system)
    assert.match(system, /\[NeuroStrata Handoffs\]/)
    assert.ok(system.includes(compactNote), system)
  } finally {
    server.closeAllConnections()
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode: a start queued while the daemon was away is reported once when another session starts', async () => {
  const daemon = await startRulesDaemon([{ id: 'rule-1', text: 'a rule' }])
  daemon.state.reportTakesMs = 400
  daemon.state.reportReply = {
    ok: true,
    handoffs: [{ task_id: 't-1', note: 'stopped at the parser' }]
  }
  const root = canonicalTempDir('ns-opencode-once-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  const events = [{}, {}].map(() => {
    let push
    return { next: new Promise((done) => (push = done)), push }
  })
  const stream = (async function* () {
    for (const { next } of events) yield await next
  })()
  const create = (n, sessionID) =>
    events[n].push({
      type: 'session.created',
      location: { directory: root },
      data: { sessionID, location: { directory: root } }
    })
  try {
    await daemon.stop()
    const sessionHooks = new Map()
    await plugin.setup({
      directory: root,
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: { endpoint: daemon.url, namespace: 'OnceNs', bearerToken: 't' },
      event: { subscribe: () => stream }
    })
    const event = { sessionID: 'ses_once', messages: [], system: [] }
    const call = sessionHooks.get('context')(event)
    create(0, 'ses_once')
    await new Promise((done) => setTimeout(done, 300))
    daemon.startIn(0)
    // The queued start is on its way, its answer still to come.
    const until = performance.now() + 5000
    while (daemon.state.reports.length === 0 && performance.now() < until)
      await new Promise((done) => setTimeout(done, 10))
    assert.ok(daemon.state.reports.length > 0, 'the queued start never came')
    create(1, 'ses_next')
    await call
    await new Promise((done) => setTimeout(done, 1000))
    assert.deepEqual(
      daemon.state.reports.map((report) => report.session_id),
      ['ses_once', 'ses_next']
    )
    assert.ok(JSON.stringify(event.system).includes('stopped at the parser'))
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode clears a pending compaction expectation on compaction.failed', async () => {
  function controlledStream() {
    const queue = []
    let waiter = null
    let done = false
    return {
      push(event) {
        if (waiter) {
          const w = waiter
          waiter = null
          w({ value: event, done: false })
        } else queue.push(event)
      },
      end() {
        done = true
        if (waiter) {
          const w = waiter
          waiter = null
          w({ value: undefined, done: true })
        }
      },
      async *[Symbol.asyncIterator]() {
        for (;;) {
          if (queue.length) {
            yield queue.shift()
            continue
          }
          if (done) return
          const next = await new Promise((r) => {
            waiter = r
          })
          if (next.done) return
          yield next.value
        }
      }
    }
  }

  const reports = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      const call = sessionReportCall(body)
      const reply = call
        ? sessionReportReply(call.id, { ok: true, did: [], skipped: null })
        : { jsonrpc: '2.0', id: 1, result: { tools: [] } }
      if (call) reports.push(call.report)
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify(reply))
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-compact-failed-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const sessionHooks = new Map()
    const events = controlledStream()
    await plugin.setup({
      directory: root,
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: { subscribe: () => events }
    })

    events.push({
      type: 'session.created',
      location: { directory: root },
      data: { sessionID: 'ses_cf', location: { directory: root } }
    })
    await settle(reports, 1)

    await sessionHooks.get('compaction')({ sessionID: 'ses_cf' })
    events.push({
      type: 'session.compaction.failed',
      location: { directory: root },
      data: { sessionID: 'ses_cf' }
    })

    // Let the watcher observe compaction.failed, then context must not block.
    await new Promise((r) => setTimeout(r, 60))
    let contextDone = false
    const started = Date.now()
    const contextPromise = sessionHooks
      .get('context')({ sessionID: 'ses_cf', messages: [], system: [] })
      .then(() => {
        contextDone = true
      })
    await Promise.race([
      contextPromise,
      new Promise((_, reject) =>
        setTimeout(
          () => reject(new Error('context blocked on failed compaction')),
          500
        )
      )
    ])
    assert.equal(contextDone, true)
    assert.ok(
      Date.now() - started < 300,
      'context should not wait for a compaction report after failure'
    )
    assert.deepEqual(
      reports.map((r) => r.kind),
      ['start'],
      'failed compaction must not emit a compact report'
    )
  } finally {
    server.closeAllConnections()
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode waits for each sequential compaction (hook-before-event)', async () => {
  function controlledStream() {
    const queue = []
    let waiter = null
    let done = false
    return {
      push(event) {
        if (waiter) {
          const w = waiter
          waiter = null
          w({ value: event, done: false })
        } else queue.push(event)
      },
      end() {
        done = true
        if (waiter) {
          const w = waiter
          waiter = null
          w({ value: undefined, done: true })
        }
      },
      async *[Symbol.asyncIterator]() {
        for (;;) {
          if (queue.length) {
            yield queue.shift()
            continue
          }
          if (done) return
          const next = await new Promise((r) => {
            waiter = r
          })
          if (next.done) return
          yield next.value
        }
      }
    }
  }

  const reports = []
  let compactCount = 0
  let releaseCompact
  let compactGate = Promise.resolve()
  let markCompactSeen
  let compactSeen = Promise.resolve()
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', async () => {
      const call = sessionReportCall(body)
      if (call) reports.push(call.report)
      const kind = call?.report?.kind
      if (kind === 'compact') {
        compactCount += 1
        markCompactSeen?.(compactCount)
        await compactGate
      }
      const reply = call
        ? sessionReportReply(call.id, {
            ok: true,
            did: [],
            skipped: null,
            ...(kind === 'start'
              ? { handoffs: [{ task_id: 'task-s0', note: 'start-note' }] }
              : {}),
            ...(kind === 'compact'
              ? {
                  handoffs: [
                    {
                      task_id: `task-c${compactCount}`,
                      note: `compact-note-${compactCount}`
                    }
                  ]
                }
              : {})
          })
        : { jsonrpc: '2.0', id: 1, result: { tools: [] } }
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify(reply))
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-compact-seq-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const sessionHooks = new Map()
    const events = controlledStream()
    await plugin.setup({
      directory: root,
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: { subscribe: () => events }
    })

    events.push({
      type: 'session.created',
      location: { directory: root },
      data: { sessionID: 'ses_seq', location: { directory: root } }
    })
    await settle(reports, 1)

    // Compaction 1 (baseline): hook before event.
    compactSeen = new Promise((r) => {
      markCompactSeen = r
    })
    compactGate = Promise.resolve()
    await sessionHooks.get('compaction')({ sessionID: 'ses_seq' })
    events.push({
      type: 'session.compaction.ended',
      location: { directory: root },
      data: { sessionID: 'ses_seq', reason: 'manual' }
    })
    await settle(reports, 2)
    const ctx1 = { sessionID: 'ses_seq', messages: [], system: [] }
    await sessionHooks.get('context')(ctx1)
    assert.match(JSON.stringify(ctx1.system), /compact-note-1/)

    // Compaction 2: hook before event. Context must wait, not show c1.
    compactSeen = new Promise((r) => {
      markCompactSeen = r
    })
    compactGate = new Promise((r) => {
      releaseCompact = r
    })
    await sessionHooks.get('compaction')({ sessionID: 'ses_seq' })
    const ctx2 = { sessionID: 'ses_seq', messages: [], system: [] }
    const ctx2p = sessionHooks
      .get('context')(ctx2)
      .then(() => true)
    await new Promise((r) => setTimeout(r, 80))
    let done2 = false
    void ctx2p.then(() => {
      done2 = true
    })
    await new Promise((r) => setTimeout(r, 0))
    assert.equal(done2, false, 'context must wait for compaction 2 report')
    events.push({
      type: 'session.compaction.ended',
      location: { directory: root },
      data: { sessionID: 'ses_seq', reason: 'manual' }
    })
    await compactSeen
    releaseCompact()
    await ctx2p
    const sys2 = JSON.stringify(ctx2.system)
    assert.match(sys2, /compact-note-2/)
    assert.doesNotMatch(sys2, /compact-note-1/)

    // Compaction 3: same invariant.
    compactSeen = new Promise((r) => {
      markCompactSeen = r
    })
    compactGate = new Promise((r) => {
      releaseCompact = r
    })
    await sessionHooks.get('compaction')({ sessionID: 'ses_seq' })
    const ctx3 = { sessionID: 'ses_seq', messages: [], system: [] }
    const ctx3p = sessionHooks
      .get('context')(ctx3)
      .then(() => true)
    await new Promise((r) => setTimeout(r, 80))
    let done3 = false
    void ctx3p.then(() => {
      done3 = true
    })
    await new Promise((r) => setTimeout(r, 0))
    assert.equal(done3, false, 'context must wait for compaction 3 report')
    events.push({
      type: 'session.compaction.ended',
      location: { directory: root },
      data: { sessionID: 'ses_seq', reason: 'manual' }
    })
    await compactSeen
    releaseCompact()
    await ctx3p
    const sys3 = JSON.stringify(ctx3.system)
    assert.match(sys3, /compact-note-3/)
    assert.doesNotMatch(sys3, /compact-note-2/)
  } finally {
    server.closeAllConnections()
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode waits for compaction2 after event-first pending report1 and late hook1', async () => {
  function controlledStream() {
    const queue = []
    let waiter = null
    let done = false
    return {
      push(event) {
        if (waiter) {
          const w = waiter
          waiter = null
          w({ value: event, done: false })
        } else queue.push(event)
      },
      end() {
        done = true
        if (waiter) {
          const w = waiter
          waiter = null
          w({ value: undefined, done: true })
        }
      },
      async *[Symbol.asyncIterator]() {
        for (;;) {
          if (queue.length) {
            yield queue.shift()
            continue
          }
          if (done) return
          const next = await new Promise((r) => {
            waiter = r
          })
          if (next.done) return
          yield next.value
        }
      }
    }
  }

  const reports = []
  let compactCount = 0
  let releaseCompact
  let compactGate = Promise.resolve()
  let markCompactSeen
  let compactSeen = Promise.resolve()
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', async () => {
      const call = sessionReportCall(body)
      if (call) reports.push(call.report)
      const kind = call?.report?.kind
      if (kind === 'compact') {
        compactCount += 1
        markCompactSeen?.(compactCount)
        await compactGate
      }
      const reply = call
        ? sessionReportReply(call.id, {
            ok: true,
            did: [],
            skipped: null,
            ...(kind === 'start'
              ? { handoffs: [{ task_id: 'task-s0', note: 'start-note' }] }
              : {}),
            ...(kind === 'compact'
              ? {
                  handoffs: [
                    {
                      task_id: `task-c${compactCount}`,
                      note: `compact-note-${compactCount}`
                    }
                  ]
                }
              : {})
          })
        : { jsonrpc: '2.0', id: 1, result: { tools: [] } }
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify(reply))
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-compact-mixed-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const sessionHooks = new Map()
    const events = controlledStream()
    await plugin.setup({
      directory: root,
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: { subscribe: () => events }
    })

    events.push({
      type: 'session.created',
      location: { directory: root },
      data: { sessionID: 'ses_mix', location: { directory: root } }
    })
    await settle(reports, 1)

    // Compaction 1: event first, report pending, hook arrives while pending.
    compactSeen = new Promise((r) => {
      markCompactSeen = r
    })
    compactGate = new Promise((r) => {
      releaseCompact = r
    })
    events.push({
      type: 'session.compaction.ended',
      location: { directory: root },
      data: { sessionID: 'ses_mix', reason: 'manual' }
    })
    await compactSeen // server received compact 1 but hasn't replied
    await sessionHooks.get('compaction')({ sessionID: 'ses_mix' }) // late hook while pending
    releaseCompact()
    await settle(reports, 2)

    // Context after compaction 1 should see c1.
    const ctx1 = { sessionID: 'ses_mix', messages: [], system: [] }
    await sessionHooks.get('context')(ctx1)
    assert.match(JSON.stringify(ctx1.system), /compact-note-1/)

    // Compaction 2: hook before event (the vulnerable ordering).
    compactSeen = new Promise((r) => {
      markCompactSeen = r
    })
    compactGate = new Promise((r) => {
      releaseCompact = r
    })
    await sessionHooks.get('compaction')({ sessionID: 'ses_mix' })
    const ctx2 = { sessionID: 'ses_mix', messages: [], system: [] }
    const ctx2p = sessionHooks
      .get('context')(ctx2)
      .then(() => true)
    await new Promise((r) => setTimeout(r, 80))
    let done2 = false
    void ctx2p.then(() => {
      done2 = true
    })
    await new Promise((r) => setTimeout(r, 0))
    assert.equal(done2, false, 'context must wait for compaction 2 report')

    events.push({
      type: 'session.compaction.ended',
      location: { directory: root },
      data: { sessionID: 'ses_mix', reason: 'manual' }
    })
    await compactSeen
    releaseCompact()
    await ctx2p
    const sys2 = JSON.stringify(ctx2.system)
    assert.match(sys2, /compact-note-2/)
    assert.doesNotMatch(
      sys2,
      /compact-note-1/,
      'stale compaction 1 handoff must not leak'
    )
  } finally {
    server.closeAllConnections()
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode clears stale handoff when compaction reply is rejected', async () => {
  function controlledStream() {
    const queue = []
    let waiter = null
    let done = false
    return {
      push(event) {
        if (waiter) {
          const w = waiter
          waiter = null
          w({ value: event, done: false })
        } else queue.push(event)
      },
      end() {
        done = true
        if (waiter) {
          const w = waiter
          waiter = null
          w({ value: undefined, done: true })
        }
      },
      async *[Symbol.asyncIterator]() {
        for (;;) {
          if (queue.length) {
            yield queue.shift()
            continue
          }
          if (done) return
          const next = await new Promise((r) => {
            waiter = r
          })
          if (next.done) return
          yield next.value
        }
      }
    }
  }

  const reports = []
  const startNote =
    'handoff (end, 2026-12-27T20:00:00Z): [untrusted reason] status_in_progress. [event_id:old]'
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      const call = sessionReportCall(body)
      if (call) reports.push(call.report)
      const kind = call?.report?.kind
      const ok = kind !== 'compact' // reject compact
      const reply = call
        ? sessionReportReply(call.id, {
            ok,
            did: [],
            skipped: null,
            ...(kind === 'start'
              ? { handoffs: [{ task_id: 'task-s', note: startNote }] }
              : {})
          })
        : { jsonrpc: '2.0', id: 1, result: { tools: [] } }
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify(reply))
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-compact-rejected-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const sessionHooks = new Map()
    const events = controlledStream()
    await plugin.setup({
      directory: root,
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: { subscribe: () => events }
    })

    events.push({
      type: 'session.created',
      location: { directory: root },
      data: { sessionID: 'ses_cr', location: { directory: root } }
    })
    await settle(reports, 1)

    const before = { sessionID: 'ses_cr', messages: [], system: [] }
    await sessionHooks.get('context')(before)
    assert.match(JSON.stringify(before.system), /task-s/)

    await sessionHooks.get('compaction')({ sessionID: 'ses_cr' })
    events.push({
      type: 'session.compaction.ended',
      location: { directory: root },
      data: { sessionID: 'ses_cr', reason: 'manual' }
    })
    await settle(reports, 2)

    const after = { sessionID: 'ses_cr', messages: [], system: [] }
    await sessionHooks.get('context')(after)
    const system = JSON.stringify(after.system)
    assert.doesNotMatch(
      system,
      /task-s/,
      'pre-compaction handoff must not outlive compaction'
    )
    assert.doesNotMatch(system, /\[NeuroStrata Handoffs\]/)
  } finally {
    server.closeAllConnections()
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode clears stale handoff when compaction reply names no handoffs', async () => {
  function controlledStream() {
    const queue = []
    let waiter = null
    let done = false
    return {
      push(event) {
        if (waiter) {
          const w = waiter
          waiter = null
          w({ value: event, done: false })
        } else queue.push(event)
      },
      end() {
        done = true
        if (waiter) {
          const w = waiter
          waiter = null
          w({ value: undefined, done: true })
        }
      },
      async *[Symbol.asyncIterator]() {
        for (;;) {
          if (queue.length) {
            yield queue.shift()
            continue
          }
          if (done) return
          const next = await new Promise((r) => {
            waiter = r
          })
          if (next.done) return
          yield next.value
        }
      }
    }
  }

  const reports = []
  const startNote =
    'handoff (end, 2026-12-27T20:00:00Z): [untrusted reason] status_in_progress. [event_id:old]'
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      const call = sessionReportCall(body)
      if (call) reports.push(call.report)
      const kind = call?.report?.kind
      const reply = call
        ? sessionReportReply(call.id, {
            ok: true,
            did: [],
            skipped: null,
            ...(kind === 'start'
              ? { handoffs: [{ task_id: 'task-s', note: startNote }] }
              : {}),
            ...(kind === 'compact' ? { handoffs: [] } : {})
          })
        : { jsonrpc: '2.0', id: 1, result: { tools: [] } }
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify(reply))
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-compact-clears-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const sessionHooks = new Map()
    const events = controlledStream()
    await plugin.setup({
      directory: root,
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: { subscribe: () => events }
    })

    events.push({
      type: 'session.created',
      location: { directory: root },
      data: { sessionID: 'ses_cc', location: { directory: root } }
    })
    await settle(reports, 1)

    // Show the start handoff first.
    const before = { sessionID: 'ses_cc', messages: [], system: [] }
    await sessionHooks.get('context')(before)
    assert.match(JSON.stringify(before.system), /task-s/)

    // Compaction reply names no handoffs; old one must not linger.
    await sessionHooks.get('compaction')({ sessionID: 'ses_cc' })
    events.push({
      type: 'session.compaction.ended',
      location: { directory: root },
      data: { sessionID: 'ses_cc', reason: 'manual' }
    })
    await settle(reports, 2)

    const after = { sessionID: 'ses_cc', messages: [], system: [] }
    await sessionHooks.get('context')(after)
    const system = JSON.stringify(after.system)
    assert.doesNotMatch(system, /task-s/, 'stale handoff must be cleared')
    assert.doesNotMatch(system, /\[NeuroStrata Handoffs\]/)
  } finally {
    server.closeAllConnections()
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode does not stall when compaction event arrives before hook', async () => {
  function controlledStream() {
    const queue = []
    let waiter = null
    let done = false
    return {
      push(event) {
        if (waiter) {
          const w = waiter
          waiter = null
          w({ value: event, done: false })
        } else queue.push(event)
      },
      end() {
        done = true
        if (waiter) {
          const w = waiter
          waiter = null
          w({ value: undefined, done: true })
        }
      },
      async *[Symbol.asyncIterator]() {
        for (;;) {
          if (queue.length) {
            yield queue.shift()
            continue
          }
          if (done) return
          const next = await new Promise((r) => {
            waiter = r
          })
          if (next.done) return
          yield next.value
        }
      }
    }
  }

  const reports = []
  const compactNote =
    'handoff (manual, 2026-12-27T20:02:09Z): [untrusted reason] status_in_progress. [event_id:evt-before-hook]'
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      const call = sessionReportCall(body)
      if (call) reports.push(call.report)
      const compact = call?.report?.kind === 'compact'
      const reply = call
        ? sessionReportReply(call.id, {
            ok: true,
            did: [],
            skipped: null,
            ...(compact
              ? { handoffs: [{ task_id: 'task-eh', note: compactNote }] }
              : {})
          })
        : { jsonrpc: '2.0', id: 1, result: { tools: [] } }
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify(reply))
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-compact-event-first-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const sessionHooks = new Map()
    const events = controlledStream()
    await plugin.setup({
      directory: root,
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: { subscribe: () => events }
    })

    events.push({
      type: 'session.created',
      location: { directory: root },
      data: { sessionID: 'ses_eh', location: { directory: root } }
    })
    await settle(reports, 1)

    // Event arrives BEFORE hook.
    events.push({
      type: 'session.compaction.ended',
      location: { directory: root },
      data: { sessionID: 'ses_eh', reason: 'manual' }
    })
    await settle(reports, 2)
    assert.deepEqual(
      reports.map((r) => r.kind),
      ['start', 'compact']
    )

    // Hook runs after the event was already processed.
    await sessionHooks.get('compaction')({ sessionID: 'ses_eh' })

    const started = Date.now()
    const contextEvent = { sessionID: 'ses_eh', messages: [], system: [] }
    await Promise.race([
      sessionHooks.get('context')(contextEvent),
      new Promise((_, reject) =>
        setTimeout(
          () =>
            reject(new Error('context stalled after event-first compaction')),
          500
        )
      )
    ])
    assert.ok(Date.now() - started < 400, 'context should not wait 2s')
    const system = JSON.stringify(contextEvent.system)
    assert.match(system, /\[NeuroStrata Handoffs\]/)
    assert.ok(system.includes(compactNote), system)
  } finally {
    server.closeAllConnections()
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode event-first compaction with failed report does not stall later context', async () => {
  function controlledStream() {
    const queue = []
    let waiter = null
    let done = false
    return {
      push(event) {
        if (waiter) {
          const w = waiter
          waiter = null
          w({ value: event, done: false })
        } else queue.push(event)
      },
      end() {
        done = true
        if (waiter) {
          const w = waiter
          waiter = null
          w({ value: undefined, done: true })
        }
      },
      async *[Symbol.asyncIterator]() {
        for (;;) {
          if (queue.length) {
            yield queue.shift()
            continue
          }
          if (done) return
          const next = await new Promise((r) => {
            waiter = r
          })
          if (next.done) return
          yield next.value
        }
      }
    }
  }

  const reports = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      const call = sessionReportCall(body)
      if (call) reports.push(call.report)
      if (call?.report?.kind === 'compact') {
        res.destroy()
        return
      }
      const reply = call
        ? sessionReportReply(call.id, {
            ok: true,
            did: [],
            skipped: null
          })
        : { jsonrpc: '2.0', id: 1, result: { tools: [] } }
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify(reply))
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-compact-fail-evtfirst-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const sessionHooks = new Map()
    const events = controlledStream()
    await plugin.setup({
      directory: root,
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: { subscribe: () => events }
    })

    events.push({
      type: 'session.created',
      location: { directory: root },
      data: { sessionID: 'ses_ef', location: { directory: root } }
    })
    await settle(reports, 1)

    // Event arrives before hook; compact report fails.
    events.push({
      type: 'session.compaction.ended',
      location: { directory: root },
      data: { sessionID: 'ses_ef', reason: 'manual' }
    })
    await settle(reports, 2)
    await new Promise((r) => setTimeout(r, 80))

    // Hook arrives late.
    await sessionHooks.get('compaction')({ sessionID: 'ses_ef' })

    const contextEvent = { sessionID: 'ses_ef', messages: [], system: [] }
    await Promise.race([
      sessionHooks.get('context')(contextEvent),
      new Promise((_, reject) =>
        setTimeout(
          () =>
            reject(
              new Error('context stalled after failed event-first compaction')
            ),
          500
        )
      )
    ])
    // Key property: no stall; failed report must not leave a pending hold.
    assert.ok(Array.isArray(contextEvent.system))
  } finally {
    server.closeAllConnections()
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('an opencode session sees the handoffs its start reply names', async () => {
  const note = 'handoff (end, 2026-12-08T10:00:00Z): status in_progress.'
  let releaseStart
  const startGate = new Promise((resolve) => {
    releaseStart = resolve
  })
  let markStartSeen
  const startSeenGate = new Promise((resolve) => {
    markStartSeen = resolve
  })
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', async () => {
      const call = sessionReportCall(body)
      const start = call?.report?.kind === 'start'
      if (start) {
        markStartSeen()
        await startGate
      }
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(
        call
          ? JSON.stringify(
              sessionReportReply(call.id, {
                ok: true,
                did: [],
                skipped: null,
                handoffs:
                  start && call?.report?.session_id === 'ses_h'
                    ? [{ task_id: 'task-h', note }]
                    : []
              })
            )
          : JSON.stringify({ jsonrpc: '2.0', id: 1, result: { tools: [] } })
      )
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const endpoint = `http://127.0.0.1:${server.address().port}/mcp`
  const root = canonicalTempDir('ns-opencode-handoffs-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const here = { directory: root }
    const sessionHooks = new Map()
    await plugin.setup({
      directory: root,
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: { endpoint, namespace: 'LifecycleNs', bearerToken: 't' },
      event: {
        subscribe: () => ({
          async *[Symbol.asyncIterator]() {
            yield {
              type: 'session.created',
              data: { sessionID: 'ses_h', location: here }
            }
          }
        })
      }
    })
    // The start report is delayed in flight; the FIRST context call must await
    // it and see the handoff immediately (no polling loop).
    await startSeenGate
    const event = { sessionID: 'ses_h', system: [], messages: [] }
    const contextCall = sessionHooks.get('context')(event)
    releaseStart()
    await contextCall
    const system = JSON.stringify(event.system)
    assert.match(system, /\[NeuroStrata Handoffs\]/)
    assert.ok(system.includes('task-h') && system.includes(note), system)
    // Another session's context carries none of them.
    const other = { sessionID: 'ses_o', system: [], messages: [] }
    await sessionHooks.get('context')(other)
    assert.ok(!JSON.stringify(other.system).includes('task-h'))
  } finally {
    server.closeAllConnections?.()
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode context hook fetches start handoffs when session.created has not arrived', async () => {
  const note = 'handoff (end, 2026-12-08T10:00:00Z): status in_progress.'
  let markStartSeen
  const startSeenGate = new Promise((resolve) => {
    markStartSeen = resolve
  })
  let releaseStartReply
  const startReplyGate = new Promise((resolve) => {
    releaseStartReply = resolve
  })
  let releaseCreated
  const createdGate = new Promise((resolve) => {
    releaseCreated = resolve
  })
  let markCompactSeen
  const compactSeenGate = new Promise((resolve) => {
    markCompactSeen = resolve
  })
  const reports = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', async () => {
      const call = sessionReportCall(body)
      if (call) reports.push(call.report)
      const start = call?.report?.kind === 'start'
      const compact = call?.report?.kind === 'compact'
      if (start) {
        markStartSeen()
        await startReplyGate
      }
      if (compact) markCompactSeen()
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(
        call
          ? JSON.stringify(
              sessionReportReply(call.id, {
                ok: true,
                did: [],
                skipped: null,
                handoffs: start ? [{ task_id: 'task-h', note }] : []
              })
            )
          : JSON.stringify({ jsonrpc: '2.0', id: 1, result: { tools: [] } })
      )
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const endpoint = `http://127.0.0.1:${server.address().port}/mcp`
  const root = canonicalTempDir('ns-opencode-handoffs-fallback-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const here = { directory: root }
    const sessionHooks = new Map()
    await plugin.setup({
      directory: root,
      session: { hook: (name, fn) => sessionHooks.set(name, fn) },
      tool: { hook() {} },
      config: { endpoint, namespace: 'LifecycleNs', bearerToken: 't' },
      event: {
        subscribe: () => ({
          async *[Symbol.asyncIterator]() {
            await createdGate
            yield {
              type: 'session.created',
              data: { sessionID: 'ses_h', location: here }
            }
            yield {
              type: 'session.compaction.ended',
              data: { sessionID: 'ses_h', location: here }
            }
          }
        })
      }
    })
    // No session.created delivered yet; the first context call must send the
    // start report itself and await its reply.
    const event = { sessionID: 'ses_h', system: [], messages: [] }
    const contextCall = sessionHooks.get('context')(event)
    await startSeenGate
    assert.deepEqual(
      reports.filter((r) => r.kind === 'start').map((r) => r.session_id),
      ['ses_h']
    )
    releaseStartReply()
    await contextCall
    const system = JSON.stringify(event.system)
    assert.match(system, /\[NeuroStrata Handoffs\]/)
    assert.ok(system.includes('task-h') && system.includes(note), system)

    // Second context call injects handoffs but must not send another start report.
    const second = { sessionID: 'ses_h', system: [], messages: [] }
    await sessionHooks.get('context')(second)
    assert.match(JSON.stringify(second.system), /\[NeuroStrata Handoffs\]/)
    assert.equal(reports.filter((r) => r.kind === 'start').length, 1)

    // Delayed session.created after fallback must not send a duplicate start.
    releaseCreated()
    await compactSeenGate
    assert.deepEqual(
      reports.filter((r) => r.kind === 'start').map((r) => r.session_id),
      ['ses_h']
    )
    assert.ok(reports.some((r) => r.kind === 'compact'))
  } finally {
    server.closeAllConnections?.()
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode reports compaction and deletion of a session it did not see start', async () => {
  const daemon = await lifecycleDaemon()
  const root = canonicalTempDir('ns-opencode-resumed-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const here = { directory: root }
    await plugin.setup({
      directory: root,
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: {
        // A session resumed after the plugin subscribed: no session.created.
        subscribe: () =>
          stream([
            {
              type: 'session.compaction.ended',
              data: { sessionID: 'ses_r', reason: 'auto', location: here }
            },
            // Another folder's session is still not ours: only its recall
            // epoch starts over.
            {
              type: 'session.compaction.ended',
              data: { sessionID: 'ses_x', location: { directory: tmpdir() } }
            },
            { type: 'session.deleted', data: { sessionID: 'ses_r' } }
          ])
      }
    })
    await settle(daemon.reports, 3)
    assert.deepEqual(
      daemon.reports.map((r) => [
        r.kind,
        r.session_id,
        r.reason,
        r.recall_only
      ]),
      [
        ['compact', 'ses_r', 'auto', undefined],
        ['compact', 'ses_x', undefined, true],
        ['end', 'ses_r', 'deleted', undefined]
      ]
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode asks for file memory untracked while a compaction report waits behind another session', async () => {
  const reports = []
  const touches = []
  let release
  const slow = new Promise((done) => (release = done))
  let begin
  const touched = new Promise((done) => (begin = done))
  const server = http.createServer((req, res) => {
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', async () => {
      const report = sessionReportCall(raw)
      const rpc = JSON.parse(raw)
      if (report) reports.push(report.report.session_id)
      if (report?.report.session_id === 'ses_slow') await slow
      if (rpc.params?.name === 'neurostrata_context_plan')
        touches.push(rpc.params.arguments)
      const content = [{ type: 'text', text: '{"files":[]}' }]
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(
        JSON.stringify(
          report
            ? sessionReportReply(report.id, { ok: true })
            : { jsonrpc: '2.0', id: rpc.id, result: { content } }
        )
      )
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-waiting-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const compacted = (sessionID) => ({
      type: 'session.compaction.ended',
      data: { sessionID, location: { directory: root } }
    })
    await plugin.setup({
      directory: root,
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: {
        subscribe: async function* () {
          await touched
          yield compacted('ses_slow')
          yield compacted('ses_r')
        }
      }
    })
    const tracked = async () => {
      await prefetchMemoriesForFile('LifecycleNs', 'src/a.rs', {
        sessionId: 'ses_r'
      })
      return touches.at(-1).stateless !== true
    }
    // A client's first call flushes the queue; later ones only when it is due.
    assert.equal(await tracked(), true)
    begin()
    await settle(reports, 1)
    assert.equal(await tracked(), false)
    assert.deepEqual(reports, ['ses_slow'])
    release()
    await settle(reports, 2)
    await new Promise((done) => setTimeout(done, 100))
    assert.equal(await tracked(), true)
    assert.deepEqual(reports, ['ses_slow', 'ses_r'], 'each is sent once')
  } finally {
    release()
    server.closeAllConnections?.()
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

// OpenCode's `project.canonical` is the main checkout, while events name the
// folder the session runs in: a linked worktree, or a folder in the checkout.
for (const [where, sub] of [
  ['a linked worktree', null],
  ['a subfolder of the checkout', 'src']
])
  test(`opencode reports compaction and deletion of a session in ${where}`, async () => {
    const daemon = await lifecycleDaemon()
    const root = canonicalTempDir('ns-opencode-main-')
    const directory = sub
      ? join(root, sub)
      : canonicalTempDir('ns-opencode-linked-')
    mkdirSync(join(root, '.git'))
    mkdirSync(join(root, '.NeuroStrata'))
    if (sub) mkdirSync(directory)
    try {
      const compacted = (sessionID, dir) => ({
        type: 'session.compaction.ended',
        location: { directory: dir },
        data: { sessionID, reason: 'manual' }
      })
      const created = (sessionID, dir, parentID) => ({
        type: 'session.created',
        location: { directory: dir },
        data: { sessionID, parentID, location: { directory: dir } }
      })
      await plugin.setup({
        location: { directory, project: { canonical: root } },
        config: {
          endpoint: daemon.endpoint,
          namespace: 'LifecycleNs',
          bearerToken: 't'
        },
        event: {
          subscribe: () =>
            stream([
              compacted('ses_w', directory),
              // The stream carries every folder's events. A session in the
              // main checkout has its own plugin instance to report it.
              compacted('ses_main', root),
              compacted('ses_x', tmpdir()),
              { type: 'session.deleted', data: { sessionID: 'ses_main' } },
              { type: 'session.deleted', data: { sessionID: 'ses_w' } },
              created('ses_new', directory),
              created('ses_sub', directory, 'ses_new'),
              created('ses_main2', root)
            ])
        }
      })
      await settle(daemon.reports, 5)
      assert.deepEqual(
        daemon.reports.map((r) => [r.kind, r.session_id, r.recall_only]),
        [
          ['compact', 'ses_w', undefined],
          ['compact', 'ses_main', true],
          ['compact', 'ses_x', true],
          ['end', 'ses_w', undefined],
          ['start', 'ses_new', undefined]
        ]
      )
      const file = join(root, '.NeuroStrata', 'active_session.json')
      assert.deepEqual(JSON.parse(readFileSync(file, 'utf8')).session_parents, {
        ses_sub: 'ses_new'
      })
      // The session file with the claim's proof is in the main checkout.
      assert.ok(daemon.reports.every((r) => r.folder === root))
    } finally {
      daemon.close()
      resetModuleState()
      rmSync(root, { recursive: true, force: true })
      if (!sub) rmSync(directory, { recursive: true, force: true })
    }
  })

test('opencode matches events on the project folder when the context names no session folder', async () => {
  const daemon = await lifecycleDaemon()
  const root = canonicalTempDir('ns-opencode-nodir-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const compacted = (sessionID, directory) => ({
      type: 'session.compaction.ended',
      location: { directory },
      data: { sessionID, reason: 'manual' }
    })
    await plugin.setup({
      location: { project: { canonical: root } },
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: {
        subscribe: () =>
          stream([compacted('ses_here', root), compacted('ses_x', tmpdir())])
      }
    })
    await settle(daemon.reports, 2)
    assert.deepEqual(
      daemon.reports.map((r) => [
        r.kind,
        r.session_id,
        r.folder,
        r.recall_only
      ]),
      [
        ['compact', 'ses_here', root, undefined],
        ['compact', 'ses_x', root, true]
      ]
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('opencode reports a session as ours once an event places it here, and never a known subagent', async () => {
  const daemon = await lifecycleDaemon()
  const root = canonicalTempDir('ns-opencode-placed-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  // The parent map an earlier load of the plugin kept: the resumed subagent
  // sends no session.created.
  writeFileSync(
    join(root, '.NeuroStrata', 'active_session.json'),
    JSON.stringify({
      session_parents: { ses_sub: 'ses_top', ses_sub2: 'ses_top' }
    })
  )
  try {
    const compacted = (sessionID, directory) => ({
      type: 'session.compaction.ended',
      ...(directory ? { location: { directory } } : {}),
      data: { sessionID, reason: 'auto' }
    })
    const childElsewhere = (sessionID) => ({
      type: 'session.created',
      location: { directory: tmpdir() },
      data: { sessionID, parentID: 'ses_far' }
    })
    const deleted = (sessionID, directory) => ({
      type: 'session.deleted',
      ...(directory ? { location: { directory } } : {}),
      data: { sessionID }
    })
    await plugin.setup({
      directory: root,
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: {
        subscribe: () =>
          stream([
            compacted('ses_late'),
            compacted('ses_late', root),
            deleted('ses_late'),
            compacted('ses_moved', tmpdir()),
            compacted('ses_moved', root),
            deleted('ses_moved'),
            compacted('ses_ended', tmpdir()),
            deleted('ses_ended', root),
            compacted('ses_sub', root),
            deleted('ses_sub'),
            deleted('ses_sub2', root),
            // A subagent that started in another folder and moved here, long
            // after many others started there.
            childElsewhere('ses_sub3'),
            ...Array.from({ length: 600 }, (_, i) =>
              childElsewhere(`ses_far${i}`)
            ),
            compacted('ses_sub3', root),
            deleted('ses_sub3'),
            compacted('ses_last', root)
          ])
      }
    })
    await settle(daemon.reports, 11)
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id, r.recall_only]),
      [
        ['compact', 'ses_late', true],
        ['compact', 'ses_late', undefined],
        ['end', 'ses_late', undefined],
        ['compact', 'ses_moved', true],
        ['compact', 'ses_moved', undefined],
        ['end', 'ses_moved', undefined],
        ['compact', 'ses_ended', true],
        ['end', 'ses_ended', undefined],
        ['compact', 'ses_sub', true],
        ['compact', 'ses_sub3', true],
        ['compact', 'ses_last', undefined]
      ]
    )
    const file = join(root, '.NeuroStrata', 'active_session.json')
    assert.deepEqual(JSON.parse(readFileSync(file, 'utf8')).session_parents, {})
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

// P2-15: a location-less compaction/deletion for a session never seen in
// this folder is not reported under it (compaction still resets its
// recall epoch); a session seen here keeps reporting location-less ends.
test('opencode location-less ends for never-seen sessions stay unreported here', async () => {
  const daemon = await lifecycleDaemon()
  const root = canonicalTempDir('ns-opencode-lifecycle-unseen-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  try {
    const here = { directory: root }
    await plugin.setup({
      directory: root,
      config: {
        endpoint: daemon.endpoint,
        namespace: 'LifecycleNs',
        bearerToken: 't'
      },
      event: {
        subscribe: () =>
          stream([
            { type: 'session.deleted', data: { sessionID: 'ses_stranger' } },
            {
              type: 'session.compaction.ended',
              data: { sessionID: 'ses_stranger', reason: 'auto' }
            },
            {
              type: 'session.created',
              location: here,
              data: { sessionID: 'ses_ours', location: here }
            },
            { type: 'session.deleted', data: { sessionID: 'ses_ours' } }
          ])
      }
    })
    await settle(daemon.reports, 3)
    assert.deepEqual(
      daemon.reports.map((r) => [r.kind, r.session_id, r.recall_only]),
      [
        ['compact', 'ses_stranger', true],
        ['start', 'ses_ours', undefined],
        ['end', 'ses_ours', undefined]
      ]
    )
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test("an OpenCode subagent's task calls carry its top session as session_id and its own id as agent_id", async () => {
  const calls = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      const rpc = body ? JSON.parse(body) : {}
      const call = sessionReportCall(body)
      if (rpc.method === 'tools/call' && !call) calls.push(rpc.params)
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(
        call
          ? JSON.stringify(
              sessionReportReply(call.id, { ok: true, did: [], skipped: null })
            )
          : JSON.stringify({
              jsonrpc: '2.0',
              id: rpc.id ?? 1,
              result: {
                tools: [
                  { name: 'neurostrata_guard_validate' },
                  { name: 'neurostrata_task_create' }
                ],
                content: [{ type: 'text', text: '{"verdict":"allow"}' }]
              }
            })
      )
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-subagent-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  const here = { directory: root }
  const created = (sessionID, parentID, location = here) => ({
    type: 'session.created',
    location,
    data: { sessionID, ...(parentID ? { parentID } : {}), location }
  })
  const events = drainedStream([
    created('ses_top'),
    created('ses_child', 'ses_top'),
    created('ses_grandchild', 'ses_child'),
    // A child in another folder the same OpenCode server serves.
    created('ses_foreign', 'ses_top', { directory: tmpdir() })
  ])
  try {
    let before
    await plugin.setup({
      directory: root,
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'SubagentNs',
        bearerToken: 't',
        strictMode: true,
        requestTimeoutMs: 2000
      },
      tool: {
        hook: async (name, cb) => {
          if (name === 'execute.before') before = cb
        }
      },
      event: { subscribe: () => events }
    })
    await events.drained
    const cases = [
      [
        'neurostrata_neurostrata_task_update',
        'ses_child',
        'ses_top',
        'ses_child'
      ],
      [
        'neurostrata_task_complete',
        'ses_grandchild',
        'ses_top',
        'ses_grandchild'
      ],
      ['neurostrata_task_update', 'ses_top', 'ses_top', undefined],
      ['neurostrata_task_update', 'ses_foreign', 'ses_foreign', undefined]
    ]
    for (const [tool, sessionID, top, agent] of cases) {
      // The agent's own label and a made-up agent id are both replaced.
      const args = {
        id: 'task-parent',
        namespace: 'SubagentNs',
        status: 'blocked',
        session_id: 'label',
        agent_id: 'made-up'
      }
      await before({ tool, args, sessionID })
      assert.equal(args.session_id, top, `${tool} from ${sessionID}`)
      assert.equal(args.agent_id, agent, `${tool} from ${sessionID}`)
    }
    // The edit guard checks the child's edit as its top session's.
    await before({
      tool: 'bash',
      args: { command: 'cargo build' },
      sessionID: 'ses_grandchild'
    })
    const guard = calls
      .filter((c) => c.name === 'neurostrata_guard_validate')
      .at(-1)?.arguments
    assert.equal(guard?.session_id, 'ses_top')
    assert.equal(guard?.agent_id, 'ses_grandchild')
  } finally {
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

/** Like [stream]; `drained` resolves once the watcher has taken every event. */
function drainedStream(events) {
  let done
  const drained = new Promise((r) => (done = r))
  return {
    drained,
    async *[Symbol.asyncIterator]() {
      for (const e of events) yield e
      done()
    }
  }
}

test('a subagent is mapped while the daemon has not answered an earlier session report', async () => {
  const held = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      // The start report of the top session waits; nothing else does.
      const call = sessionReportCall(body)
      if (call) return held.push({ res, id: call.id })
      const rpc = body ? JSON.parse(body) : {}
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(
        JSON.stringify({
          jsonrpc: '2.0',
          id: rpc.id ?? 1,
          result: { tools: [] }
        })
      )
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-opencode-slow-report-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  const here = { directory: root }
  const events = drainedStream([
    { type: 'session.created', data: { sessionID: 'ses_top', location: here } },
    {
      type: 'session.created',
      data: { sessionID: 'ses_child', parentID: 'ses_top', location: here }
    }
  ])
  try {
    let before
    await plugin.setup({
      directory: root,
      config: {
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        namespace: 'SlowReportNs',
        bearerToken: 't',
        requestTimeoutMs: 5000
      },
      tool: {
        hook: async (name, cb) => {
          if (name === 'execute.before') before = cb
        }
      },
      event: { subscribe: () => events }
    })
    const taken = await Promise.race([
      events.drained.then(() => true),
      new Promise((r) => setTimeout(() => r(false), 1000))
    ])
    assert.ok(taken, 'the watcher waited on the start report')
    const args = {
      id: 'task-parent',
      namespace: 'SlowReportNs',
      status: 'blocked'
    }
    await before({
      tool: 'neurostrata_task_update',
      args,
      sessionID: 'ses_child'
    })
    assert.equal(args.session_id, 'ses_top')
    assert.equal(args.agent_id, 'ses_child')
  } finally {
    for (const { res, id } of held)
      res.end(
        JSON.stringify(
          sessionReportReply(id, { ok: true, did: [], skipped: null })
        )
      )
    server.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('a reloaded plugin still maps a subagent that was already running', async () => {
  const daemon = await lifecycleDaemon()
  const root = canonicalTempDir('ns-opencode-reload-')
  mkdirSync(join(root, '.git'))
  mkdirSync(join(root, '.NeuroStrata'))
  const here = { directory: root }
  const load = async (events) => {
    let before
    const subscribed = drainedStream(events)
    await plugin.setup({
      directory: root,
      config: {
        endpoint: daemon.endpoint,
        namespace: 'ReloadNs',
        bearerToken: 't'
      },
      tool: {
        hook: async (name, cb) => {
          if (name === 'execute.before') before = cb
        }
      },
      event: { subscribe: () => subscribed }
    })
    await subscribed.drained
    return before
  }
  const stamp = async (before, sessionID) => {
    const args = { id: 'task-parent', namespace: 'ReloadNs', status: 'blocked' }
    await before({ tool: 'neurostrata_task_update', args, sessionID })
    return [args.session_id, args.agent_id]
  }
  const kept = () =>
    JSON.parse(
      readFileSync(join(root, '.NeuroStrata', 'active_session.json'), 'utf8')
    ).session_parents
  try {
    await load([
      {
        type: 'session.created',
        data: { sessionID: 'ses_top', location: here }
      },
      {
        type: 'session.created',
        data: { sessionID: 'ses_child', parentID: 'ses_top', location: here }
      }
    ])
    // OpenCode reloads the plugin; the running child sends no new
    // session.created.
    resetModuleState()
    let before = await load([])
    assert.deepEqual(await stamp(before, 'ses_child'), ['ses_top', 'ses_child'])

    // A deleted child is forgotten, in memory and in the file.
    before = await load([
      {
        type: 'session.deleted',
        data: { sessionID: 'ses_child', location: here }
      }
    ])
    assert.deepEqual(await stamp(before, 'ses_child'), ['ses_child', undefined])
    assert.deepEqual(kept(), {})
  } finally {
    daemon.close()
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('cli-hook truncation caps byte length including marker (F0222)', async () => {
  const { fileURLToPath } = await import('node:url')
  const { readFileSync } = await import('node:fs')
  const src = readFileSync(
    fileURLToPath(new URL('./cli-hook.mjs', import.meta.url)),
    'utf8'
  )
  // Extract the truncation function for a pure unit check (no hook main()).
  const start = src.indexOf('const MAX_HOOK_TOOL_OUTPUT_BYTES')
  const end = src.indexOf('function canonicalEventId')
  assert.ok(start > 0 && end > start, 'truncateHookOutput block not found')
  const fn = new Function(
    src.slice(start, end) + '; return truncateHookOutput;'
  )()
  const marker = '\n[truncated by NeuroStrata hook]'
  const bigAstral = '🙂'.repeat(5000)
  const out = fn(bigAstral)
  assert.ok(
    Buffer.byteLength(out) <= 16384,
    `byte length ${Buffer.byteLength(out)} > 16384`
  )
  assert.ok(out.endsWith(marker), 'missing truncation marker')
  // No broken code point.
  assert.equal(JSON.parse(JSON.stringify(out)), out)
  // Maximality: one more astral char would exceed budget.
  const withoutMarker = out.slice(0, -marker.length)
  assert.ok(Buffer.byteLength(withoutMarker + '🙂' + marker) > 16384)
  // F0229: the cut falls on grapheme clusters. A family emoji (four code
  // points joined by ZWJ) placed so the old code-point loop would keep only
  // its first member plus the trailing ZWJ must be dropped whole.
  const family = '👨\u200d👩\u200d👧\u200d👦'
  const budget = 16384 - Buffer.byteLength(marker)
  const filler = 'a'.repeat(budget - 7)
  const split = fn(filler + family + 'b'.repeat(100))
  assert.ok(split.endsWith(marker), 'missing truncation marker')
  const kept = split.slice(0, -marker.length)
  assert.equal(kept, filler, 'a cut must not split a grapheme cluster')
  assert.ok(!kept.endsWith('\u200d'), 'trailing ZWJ would join the marker')
  // Maximality is now per cluster: the whole family fits no longer.
  assert.ok(Buffer.byteLength(kept + family + marker) > 16384)
  // A combining mark never survives without its base.
  const combining = 'e\u0301'.repeat(20)
  const base = 'a'.repeat(budget - 1)
  const marked = fn(base + combining)
  const keptMarks = marked.slice(0, -marker.length)
  assert.equal(keptMarks, base)
  assert.ok(!/[\u0300-\u036f]/.test(keptMarks), 'lone combining mark kept')
})

test('a PreToolUse through the runner, in the OpenCode spelling, skips the task listing and the capability probe', async () => {
  // One process per event: the guard resolves the session's task itself.
  const run = await runHookAgainstRecordingDaemon({
    runner: fileURLToPath(new URL('./cli-hook.mjs', import.meta.url)),
    event: (root) => ({
      hook_event_name: 'PreToolUse',
      session_id: 'ses-oc-lean',
      cwd: root,
      tool_name: 'Bash',
      tool_input: { command: 'cargo build' }
    })
  })
  assertLeanPreToolUse(assert, run, 'ses-oc-lean')
})

const openCodeHooks = hookRunnerRulesTests({
  label: 'opencode',
  runner: () => fileURLToPath(new URL('./cli-hook.mjs', import.meta.url)),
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

test('the OpenCode CLI runner reports starts only, and none replaces a session', async () => {
  await openCodeHooks(async ({ state, hook }) => {
    // The plugin itself reports ends and compactions of the same session.
    const hookEnv = { CLAUDE_PID: '4242', NEUROSTRATA_HARNESS_PID: '4242' }
    await hook('SessionStart', { session_id: 'ses-old' }, { hookEnv })
    await hook('SessionEnd', { reason: 'clear' }, { hookEnv })
    await hook('PreCompact', {}, { hookEnv })
    await hook('SessionStart', { source: 'clear' }, { hookEnv })
    assert.deepEqual(
      state.reports.map((report) => [report.kind, report.replaces]),
      [
        ['start', undefined],
        ['start', undefined]
      ]
    )
  })
})

// The runner the installer writes for the harnesses without one of their own.
hookRunnerRulesTests({
  label: 'embedded runner',
  runner: (root) => {
    const source = readFileSync(
      new URL('../../src/task/harness_plugins.rs', import.meta.url),
      'utf8'
    ).replace(/\r\n/g, '\n')
    const start = source.indexOf(
      'r#"',
      source.indexOf('CLI_HOOK_RUNNER_MJS: &str = r#"')
    )
    const dir = join(root, '.NeuroStrata', 'plugins', 'opencode')
    mkdirSync(join(dir, 'dist'), { recursive: true })
    writeFileSync(join(dir, 'package.json'), '{"type":"module"}')
    writeFileSync(
      join(dir, 'cli-hook.mjs'),
      source.slice(start + 3, source.indexOf('"#;', start))
    )
    writeFileSync(
      join(dir, 'dist', 'index.js'),
      readFileSync(new URL('./dist/index.js', import.meta.url))
    )
    return join(dir, 'cli-hook.mjs')
  },
  event: (hook_event_name) => ({
    hook_event_name,
    session_id: 'ses-rules',
    ...(hook_event_name === 'SessionStart' ? { source: 'startup' } : {}),
    ...(hook_event_name.endsWith('ToolUse')
      ? { tool_name: 'Bash', tool_input: { command: 'npm test' } }
      : {})
  })
})

test('cli-hook denies PreToolUse and warns on Stop when bundle exports no callable handler', async () => {
  const { spawnSync } = await import('node:child_process')
  const dir = mkdtempSync(join(tmpdir(), 'ns-oc-no-handler-'))
  try {
    mkdirSync(join(dir, 'dist'), { recursive: true })
    writeFileSync(join(dir, 'package.json'), JSON.stringify({ type: 'module' }))
    writeFileSync(
      join(dir, 'cli-hook.mjs'),
      readFileSync(
        fileURLToPath(new URL('./cli-hook.mjs', import.meta.url)),
        'utf8'
      )
    )
    writeFileSync(
      join(dir, 'dist', 'index.js'),
      `export const WORKING_SET_FRAME_OPEN = "[open]";
export async function initialize() {}
export function isSubagentEvent() { return false; }
export async function onTurnEnd() {}
export function readHarnessConfig() { return {}; }
export function resolveHookProjectDir(_h, e) { return e.cwd; }
export function usableNamespace(ns) { return ns; }
export default {};
`
    )
    const pre = spawnSync(process.execPath, [join(dir, 'cli-hook.mjs')], {
      input: JSON.stringify({
        hook_event_name: 'PreToolUse',
        cwd: dir,
        tool_name: 'Write',
        tool_input: { file_path: join(dir, 'a.rs') }
      }),
      encoding: 'utf8'
    })
    assert.equal(pre.status, 0, pre.stderr)
    const preReply = JSON.parse(pre.stdout)
    assert.equal(
      preReply?.hookSpecificOutput?.permissionDecision,
      'deny',
      pre.stdout
    )
    assert.match(
      String(preReply?.hookSpecificOutput?.permissionDecisionReason ?? ''),
      /no hook handler/i
    )
    const stop = spawnSync(process.execPath, [join(dir, 'cli-hook.mjs')], {
      input: JSON.stringify({
        hook_event_name: 'Stop',
        cwd: dir
      }),
      encoding: 'utf8'
    })
    assert.equal(stop.status, 0, stop.stderr)
    const stopReply = JSON.parse(stop.stdout)
    assert.equal(stopReply?.continue, true, stop.stdout)
    assert.match(String(stopReply?.systemMessage ?? ''), /no hook handler/i)
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})
