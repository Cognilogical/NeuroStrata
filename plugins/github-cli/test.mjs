import { hookRunnerRulesTests } from '../../tests/fixtures/golden-rules-daemon.mjs'
import test from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import { spawnSync } from 'node:child_process'
import { mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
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
  injectSubagentPrompt
} from './dist/index.js'

function resetModuleState() {
  resetClientForTesting()
}

const GITHUB_RUNNER = fileURLToPath(new URL('./cli-hook.mjs', import.meta.url))

function writeGithubWorkingSetParent(root) {
  writeMarker(root, 'gc-github')
  writeFileSync(
    join(root, '.NeuroStrata', 'neurostrata-plugin.json'),
    JSON.stringify({ endpoint: 'http://127.0.0.1:1/mcp', requestTimeoutMs: 50 })
  )
  writeFileSync(
    join(root, '.NeuroStrata', 'active_session.json'),
    JSON.stringify({
      namespace: 'gc-github',
      session_id: 'ses-github-gc',
      task_id: 'task-github-gc',
      status: 'in_progress',
      golden_rules: ['claim before editing']
    })
  )
}

function runGithubReply(event, eventName, root, extraEnv = {}) {
  const env = { ...process.env }
  delete env.NEUROSTRATA_NAMESPACE
  delete env.CLAUDE_PROJECT_DIR
  const run = spawnSync(process.execPath, [GITHUB_RUNNER], {
    input: JSON.stringify(event),
    cwd: root,
    env: { ...env, NEUROSTRATA_HOOK_EVENT: eventName, ...extraEnv },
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

test('working-set GC postToolUse normalizes camelCase and leaves the result whole', () => {
  const root = canonicalTempDir('ns-github-ws-result-')
  try {
    writeGithubWorkingSetParent(root)
    const raw = `HEAD${'x'.repeat(4000)}TAIL`
    const { reply, stdout } = runGithubReply(
      {
        sessionId: 'ses-github-gc',
        toolCallId: 'tool-github-1',
        toolName: 'read',
        toolArgs: { path: 'src/a.ts' },
        toolResult: { resultType: 'success', textResultForLlm: raw }
      },
      'postToolUse',
      root
    )
    assert.deepEqual(Object.keys(reply), ['additionalContext'])
    assert.ok(!stdout.includes(raw))
    assert.match(reply.additionalContext, /task:task-github-gc/)
    const state = JSON.parse(
      readFileSync(join(root, '.NeuroStrata', 'active_session.json'), 'utf8')
    ).working_set
    assert.equal(state.tool_output_digests.length, 1)
    assert.equal(state.turn_seq, 0)
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('working-set GC postToolUse parses JSON-string toolArgs (#830)', () => {
  const root = canonicalTempDir('ns-github-ws-json-')
  try {
    writeGithubWorkingSetParent(root)
    const { reply } = runGithubReply(
      {
        sessionId: 'ses-github-gc',
        toolCallId: 'tool-github-json',
        toolName: 'read',
        toolArgs: JSON.stringify({ path: 'src/json-args.ts' }),
        toolResult: { resultType: 'success', textResultForLlm: 'ok' }
      },
      'postToolUse',
      root
    )
    assert.deepEqual(Object.keys(reply), ['additionalContext'])
    const state = JSON.parse(
      readFileSync(join(root, '.NeuroStrata', 'active_session.json'), 'utf8')
    ).working_set
    const nodes = [...(state.roots ?? []), ...(state.young_gen ?? [])]
    // The parsed path reaches the cycle: a raw string would be discarded.
    assert.ok(
      nodes.some((node) => String(node.path ?? '').endsWith('src/json-args.ts'))
    )
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('working-set GC sessionStart preToolUse and agentStop preserve native shapes', () => {
  const root = canonicalTempDir('ns-github-ws-native-')
  try {
    writeGithubWorkingSetParent(root)
    const start = runGithubReply(
      { sessionId: 'ses-github-gc' },
      'sessionStart',
      root
    ).reply
    assert.deepEqual(Object.keys(start), ['additionalContext'])
    assert.match(start.additionalContext, /task:task-github-gc/)

    const args = { id: 'task-github-gc', project_root: root }
    const pre = runGithubReply(
      {
        sessionId: 'ses-github-gc',
        toolName: 'neurostrata_task_claim',
        toolArgs: args
      },
      'preToolUse',
      root
    ).reply
    assert.deepEqual(Object.keys(pre).sort(), [
      'modifiedArgs',
      'permissionDecision'
    ])
    assert.equal(pre.permissionDecision, 'allow')
    // A claim records the harness's own session id.
    assert.deepEqual(pre.modifiedArgs, { ...args, session_id: 'ses-github-gc' })

    const denied = runGithubReply(
      {
        sessionId: 'ses-github-gc',
        toolName: 'write',
        toolArgs: { path: 'src/a.ts', content: 'x' }
      },
      'preToolUse',
      root
    ).reply
    assert.equal(denied.permissionDecision, 'deny')
    assert.equal(typeof denied.permissionDecisionReason, 'string')
    assert.equal(denied.modifiedArgs, undefined)

    assert.deepEqual(
      runGithubReply(
        { sessionId: 'ses-github-gc', turnId: 'turn-github-1' },
        'agentStop',
        root
      ).reply,
      {}
    )
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('a subagent PostToolUse gets a changed frame and never marks it sent (F0588)', () => {
  const root = canonicalTempDir('ns-github-gr-sub-')
  try {
    writeGithubWorkingSetParent(root)
    const path = join(root, '.NeuroStrata', 'active_session.json')
    const read = () => JSON.parse(readFileSync(path, 'utf8')).working_set
    const start = runGithubReply(
      { sessionId: 'ses-github-gc' },
      'sessionStart',
      root
    ).reply
    assert.match(start.additionalContext, /task:task-github-gc/)
    const before = read()
    const touch = (id, extra = {}) =>
      runGithubReply(
        {
          sessionId: 'ses-github-gc',
          toolCallId: id,
          toolName: 'read',
          toolArgs: { path: `src/${id}.ts` },
          toolResult: { resultType: 'success', textResultForLlm: 'ok' },
          ...extra
        },
        'postToolUse',
        root
      ).reply
    // An event that names only the parent call is still a subagent's.
    const sub = touch('s1', { parentToolUseId: 'call-9' })
    assert.match(sub.additionalContext, /src\/s1\.ts/)
    const after = read()
    assert.equal(
      after.last_injected_fingerprint,
      before.last_injected_fingerprint
    )
    // The main agent still owes the frame the subagent took.
    const main = touch('m1')
    assert.match(main.additionalContext, /src\/s1\.ts/)
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('preToolUse keeps JSON-string tool arguments and sends only changed input (#830)', () => {
  const root = canonicalTempDir('ns-github-830-')
  try {
    writeGithubWorkingSetParent(root)
    const cases = [
      {
        tool: 'neurostrata_task_claim',
        args: { id: 'task-github-gc', project_root: root }
      },
      {
        tool: 'neurostrata_action',
        args: {
          operation: 'validate',
          action_type: 'deploy',
          parameters: { env: 'prod' }
        }
      },
      {
        tool: 'neurostrata_scenario',
        args: { operation: 'list', namespace: 'gc-github' }
      }
    ]
    for (const { tool, args } of cases) {
      for (const form of ['string', 'object']) {
        const toolArgs = form === 'string' ? JSON.stringify(args) : args
        const pre = runGithubReply(
          { sessionId: 'ses-github-gc', toolName: tool, toolArgs },
          'preToolUse',
          root
        ).reply
        assert.equal(pre.permissionDecision, 'allow', `${tool} ${form}`)
        // Every argument survives; the stamp is the only addition.
        assert.deepEqual(
          pre.modifiedArgs,
          { ...args, session_id: 'ses-github-gc' },
          `${tool} ${form}`
        )
      }
    }
    // Nothing stamped or scoped: the host's input is unchanged, so no
    // modifiedArgs replaces it, whatever form it arrived in.
    for (const form of ['string', 'object']) {
      const toolArgs =
        form === 'string'
          ? JSON.stringify({ path: 'src/a.ts' })
          : { path: 'src/a.ts' }
      const unchanged = runGithubReply(
        { sessionId: 'ses-github-gc', toolName: 'read', toolArgs },
        'preToolUse',
        root
      ).reply
      assert.equal(unchanged.permissionDecision, 'allow', form)
      assert.equal(unchanged.modifiedArgs, undefined, form)
    }
    // The capital PreToolUse path keeps its Claude-shaped reply: JSON-string
    // args are parsed and stamped, and an unchanged input leaves updatedInput
    // out.
    const capitalArgs = {
      operation: 'apply',
      action_type: 'deploy',
      parameters: { env: 'prod' }
    }
    const capital = runGithubReply(
      {
        hook_event_name: 'PreToolUse',
        sessionId: 'ses-github-gc',
        toolName: 'neurostrata_action',
        toolArgs: JSON.stringify(capitalArgs)
      },
      'PreToolUse',
      root
    ).reply
    assert.equal(capital.hookSpecificOutput.permissionDecision, 'allow')
    assert.deepEqual(capital.hookSpecificOutput.updatedInput, {
      ...capitalArgs,
      session_id: 'ses-github-gc'
    })
    const capitalRead = runGithubReply(
      {
        hook_event_name: 'PreToolUse',
        sessionId: 'ses-github-gc',
        toolName: 'read',
        toolArgs: JSON.stringify({ path: 'src/b.ts' })
      },
      'PreToolUse',
      root
    ).reply
    assert.equal(capitalRead.hookSpecificOutput.permissionDecision, 'allow')
    assert.equal(capitalRead.hookSpecificOutput.updatedInput, undefined)
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('a Stop reply is allowlisted whatever the handler returns (F0475)', () => {
  const root = canonicalTempDir('ns-github-stop-allowlist-')
  try {
    writeGithubWorkingSetParent(root)
    // The handler answers as it would for the event it was given (a
    // PreToolUse, whose reply carries hookSpecificOutput). At Stop none of
    // that may reach the host: it would wake the agent as a new turn.
    const { reply } = runGithubReply(
      {
        sessionId: 'ses-github-gc',
        hook_event_name: 'PreToolUse',
        toolName: 'read',
        toolArgs: { path: 'a.ts' }
      },
      'Stop',
      root
    )
    assert.deepEqual(reply, { continue: true })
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
  const base = mkdtempSync(join(tmpdir(), 'ns-400-gh-runner-'))
  try {
    const config = join(
      base,
      '.NeuroStrata',
      'plugins',
      'github-cli',
      'copilot-extension.json'
    )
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
    // Copilot names its event only in NEUROSTRATA_HOOK_EVENT. An event
    // without a permission decision answers {}, whether the bundle lacks its
    // handler or the hook failed; preToolUse gets Copilot's top-level deny.
    const copilot = (name) =>
      spawnSync(process.execPath, [runner], {
        input: JSON.stringify({ cwd: base, toolName: 'bash', toolArgs: '{}' }),
        cwd: base,
        env: { ...env, NEUROSTRATA_HOOK_EVENT: name },
        encoding: 'utf8',
        timeout: 30000
      })
    for (const name of [
      'sessionStart',
      'postToolUse',
      'subagentStart',
      'sessionEnd',
      'preCompact'
    ]) {
      const quiet = copilot(name)
      assert.equal(quiet.status, 0, name)
      assert.deepEqual(JSON.parse(quiet.stdout), {}, name)
    }
    const copilotPre = JSON.parse(copilot('preToolUse').stdout)
    assert.equal(copilotPre.permissionDecision, 'deny')
    assert.equal(copilotPre.hookSpecificOutput, undefined)
  } finally {
    rmSync(base, { recursive: true, force: true })
  }
})

test('subagentStart reaches the launch context instead of a no-op', () => {
  const root = canonicalTempDir('ns-github-subagent-start-')
  try {
    writeGithubWorkingSetParent(root)
    const { reply } = runGithubReply(
      { cwd: root, sessionId: 'ses-github-gc' },
      'subagentStart',
      root
    )
    // The daemon is unreachable: the fail-closed advisory still proves the
    // event reached the plugin handler rather than the no-op reply.
    assert.match(
      reply.additionalContext ?? '',
      /task context unavailable for subagent/
    )
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
})

test('cli-hook truncation cuts on grapheme clusters (F0229)', () => {
  const src = readFileSync(
    fileURLToPath(new URL('./cli-hook.mjs', import.meta.url)),
    'utf8'
  )
  const start = src.indexOf('const MAX_HOOK_TOOL_OUTPUT_BYTES')
  const end = src.indexOf('function canonicalEventId')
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

test('a PreToolUse through the runner, in the Copilot CLI spelling, skips the task listing and the capability probe', async () => {
  // One process per event: the guard resolves the session's task itself.
  const run = await runHookAgainstRecordingDaemon({
    runner: GITHUB_RUNNER,
    event: (root) => ({
      sessionId: 'ses-github-lean',
      cwd: root,
      toolName: 'bash',
      toolArgs: JSON.stringify({ command: 'cargo build' })
    }),
    env: { NEUROSTRATA_HOOK_EVENT: 'preToolUse' }
  })
  assertLeanPreToolUse(assert, run, 'ses-github-lean')
})

test('session start, compact and end through the runner each post one neurostrata_session_report', async () => {
  for (const [hook, kind] of [
    ['sessionStart', 'start'],
    ['preCompact', 'compact'],
    ['sessionEnd', 'end']
  ]) {
    const run = await runHookAgainstRecordingDaemon({
      runner: GITHUB_RUNNER,
      event: (root) => ({ sessionId: 'ses-lc', cwd: root }),
      env: { NEUROSTRATA_HOOK_EVENT: hook }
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

const copilotHooks = hookRunnerRulesTests({
  label: 'github-cli',
  launch: true,
  waitsForStart: true,
  resumeKeepsText: false,
  runner: () => GITHUB_RUNNER,
  env: (name) => ({
    NEUROSTRATA_HOOK_EVENT: name[0].toLowerCase() + name.slice(1)
  }),
  event: (name) => ({
    sessionId: 'ses-rules',
    ...(name === 'SessionStart'
      ? { source: 'startup' }
      : {
          toolName: 'bash',
          toolArgs: '{"command":"npm test"}',
          toolResult: { resultType: 'success', textResultForLlm: 'ok' }
        })
  }),
  text: (reply) => reply.additionalContext ?? '',
  prompt: false,
  preTool: false
})

// Copilot CLI reports a compaction with preCompact alone, and its sessions
// normally hold no claim. An older daemon starts nothing over for that report.
for (const oldCompact of [false, true])
  test(`github-cli: after a compaction without a claim the rule ${oldCompact ? 'stays away with an older daemon' : 'is shown again'}`, () =>
    copilotHooks(async ({ state, hook }) => {
      state.oldCompact = oldCompact
      const shows = async () =>
        (await hook('PostToolUse')).additionalContext?.includes(
          'claim a task first'
        ) ?? false
      assert.equal(await shows(), true)
      assert.equal(await shows(), false)
      await hook('PreCompact')
      assert.equal(state.reports.at(-1).kind, 'compact')
      assert.equal(await shows(), !oldCompact)
    }))

// The fields of Copilot CLI 1.0.129: a subagent's tools and its compaction
// name the subagent's own session, and no other hook runs after it.
test('github-cli: a compaction inside a subagent brings its rules again', () =>
  copilotHooks(async ({ state, hook }) => {
    const agentId = 'fe3f1d27-9121-425c-b977-691358a1ed24'
    const subagent = {
      sessionId: agentId,
      agentId,
      agentType: 'explore',
      parentAgentId: 'ses-rules'
    }
    const shows = async () =>
      (await hook('PostToolUse', subagent)).additionalContext?.includes(
        'claim a task first'
      ) ?? false
    assert.equal(await shows(), true)
    assert.equal(await shows(), false)
    await hook('PreCompact', {
      ...subagent,
      trigger: 'auto',
      customInstructions: ''
    })
    assert.equal(await shows(), true)
    assert.equal(await shows(), false)
  }))
