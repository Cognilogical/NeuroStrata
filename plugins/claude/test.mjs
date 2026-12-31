import { hookRunnerRulesTests } from '../../tests/fixtures/golden-rules-daemon.mjs'
import test from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import { spawnSync } from 'node:child_process'
import {
  copyFileSync,
  mkdirSync,
  readFileSync,
  rmSync,
  writeFileSync
} from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  buildLayout,
  canonicalTempDir,
  under,
  writeMarker
} from '../../tests/fixtures/root-marker-layout.mjs'
import {
  assertLeanPreToolUse,
  runHookAgainstRecordingDaemon,
  sessionReportCall,
  sessionReportReply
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

// ── The Claude hook runner's namespace (spec 6.3) ─────────────────────────
// The runner is spawned as Claude Code runs it: a new process per event,
// event JSON on stdin. The plugin logs its resolved namespace to stderr at
// initialize; the endpoint points at a closed port so no daemon is reached.

const RUNNER = fileURLToPath(new URL('./cli-hook.mjs', import.meta.url))

function runnerEnv(extra) {
  const env = { ...process.env }
  delete env.CLAUDE_PROJECT_DIR
  delete env.NEUROSTRATA_NAMESPACE
  return { ...env, ...extra }
}

function runClaudeHook(event, cwd, env) {
  const run = spawnSync(process.execPath, [RUNNER], {
    input: JSON.stringify(event),
    cwd,
    env,
    encoding: 'utf8',
    timeout: 30000
  })
  return run.stderr ?? ''
}

function namespaceIn(stderr) {
  const match = /plugin initialized[\s\S]*?namespace: '([^']*)'/.exec(stderr)
  return match ? match[1] : `(none in stderr: ${stderr.slice(0, 300)})`
}

/** repo (outer marker) with a split subfolder packages/api (inner marker). */
function splitProject() {
  const base = canonicalTempDir('ns-claude-runner-')
  buildLayout(base, [
    'repo git-dir',
    'repo marker:example-outer',
    'repo/packages/api marker:example-inner'
  ])
  const repo = under(base, 'repo')
  for (const dir of [repo, under(base, 'repo/packages/api')]) {
    writeFileSync(
      join(dir, '.NeuroStrata', 'neurostrata-plugin.json'),
      JSON.stringify({ endpoint: 'http://127.0.0.1:1/mcp' })
    )
  }
  return { base, repo, api: under(base, 'repo/packages/api') }
}

const stopEvent = (cwd, extra = {}) => ({
  hook_event_name: 'Stop',
  session_id: 'runner-namespace-test',
  cwd,
  ...extra
})

test('claude runner uses CLAUDE_PROJECT_DIR not cwd', () => {
  const { base, repo, api } = splitProject()
  try {
    const top = runClaudeHook(
      stopEvent(api),
      api,
      runnerEnv({ CLAUDE_PROJECT_DIR: repo })
    )
    assert.equal(namespaceIn(top), 'example-outer')
    // A session started inside the split subfolder uses the inner namespace.
    const inner = runClaudeHook(
      stopEvent(api),
      api,
      runnerEnv({ CLAUDE_PROJECT_DIR: api })
    )
    assert.equal(namespaceIn(inner), 'example-inner')
  } finally {
    rmSync(base, { recursive: true, force: true })
  }
})

test('claude runner falls back to SessionStart folder when CLAUDE_PROJECT_DIR is unset', () => {
  const { base, repo, api } = splitProject()
  try {
    const env = runnerEnv({})
    const start = runClaudeHook(
      stopEvent(repo, { hook_event_name: 'SessionStart' }),
      repo,
      env
    )
    assert.equal(namespaceIn(start), 'example-outer')
    const later = runClaudeHook(stopEvent(api), api, env)
    assert.equal(namespaceIn(later), 'example-outer')
    // Another session with no recorded start follows its own folder.
    const other = runClaudeHook(
      stopEvent(api, { session_id: 'another' }),
      api,
      env
    )
    assert.equal(namespaceIn(other), 'example-inner')
  } finally {
    rmSync(base, { recursive: true, force: true })
  }
})

test('cli hook passes harness config, not env, as config', () => {
  const base = canonicalTempDir('ns-claude-runner-')
  try {
    buildLayout(base, ['repo git-dir', 'repo neurostrata-dir'])
    const repo = under(base, 'repo')
    writeFileSync(
      join(repo, '.NeuroStrata', 'neurostrata-plugin.json'),
      JSON.stringify({ endpoint: 'http://127.0.0.1:1/mcp' })
    )
    const configFile = join(
      repo,
      '.NeuroStrata',
      'plugins',
      'claude',
      'neurostrata.json'
    )
    mkdirSync(dirname(configFile), { recursive: true })
    writeFileSync(
      configFile,
      JSON.stringify({ id: 'neurostrata-claude', namespace: 'from-config' })
    )
    const env = runnerEnv({
      CLAUDE_PROJECT_DIR: repo,
      NEUROSTRATA_NAMESPACE: 'from-env'
    })
    assert.equal(
      namespaceIn(runClaudeHook(stopEvent(repo), repo, env)),
      'from-config'
    )
    rmSync(configFile)
    assert.equal(
      namespaceIn(runClaudeHook(stopEvent(repo), repo, env)),
      'from-env'
    )
    // The project marker outranks both.
    writeMarker(repo, 'from-marker')
    assert.equal(
      namespaceIn(runClaudeHook(stopEvent(repo), repo, env)),
      'from-marker'
    )
  } finally {
    rmSync(base, { recursive: true, force: true })
  }
  const source = readFileSync(RUNNER, 'utf8')
  const envIndex = source.indexOf('...envConfig')
  const configIndex = source.indexOf('...readHarnessConfig(')
  assert.ok(
    envIndex >= 0 && configIndex >= 0 && envIndex < configIndex,
    'the harness config must be spread after the env namespace so it wins'
  )
})

// The runner Claude Code actually runs is the one the installer embeds
// (CLI_HOOK_RUNNER_MJS) and writes to <root>/.NeuroStrata/plugins/claude/;
// it takes its harness from that folder's name.
test('installed claude runner: config over env, and CLAUDE_PROJECT_DIR', () => {
  const embedded = readFileSync(
    new URL('../../src/task/harness_plugins.rs', import.meta.url),
    'utf8'
  ).match(/const CLI_HOOK_RUNNER_MJS: &str = r#"([\s\S]*?)"#;/)
  assert.ok(embedded, 'CLI_HOOK_RUNNER_MJS must be extractable')
  const base = canonicalTempDir('ns-claude-installed-')
  try {
    buildLayout(base, ['repo git-dir', 'repo neurostrata-dir', 'repo/sub'])
    const repo = under(base, 'repo')
    const pluginDir = join(repo, '.NeuroStrata', 'plugins', 'claude')
    mkdirSync(join(pluginDir, 'dist'), { recursive: true })
    copyFileSync(
      fileURLToPath(new URL('./dist/index.js', import.meta.url)),
      join(pluginDir, 'dist', 'index.js')
    )
    writeFileSync(
      join(pluginDir, 'package.json'),
      JSON.stringify({ type: 'module' })
    )
    const runner = join(pluginDir, 'cli-hook.mjs')
    writeFileSync(runner, embedded[1])
    writeFileSync(
      join(pluginDir, 'neurostrata.json'),
      JSON.stringify({ id: 'neurostrata-claude', namespace: 'from-config' })
    )
    const closedPort = JSON.stringify({ endpoint: 'http://127.0.0.1:1/mcp' })
    writeFileSync(
      join(repo, '.NeuroStrata', 'neurostrata-plugin.json'),
      closedPort
    )
    const run = (cwd, env) =>
      namespaceIn(
        spawnSync(process.execPath, [runner], {
          input: JSON.stringify(stopEvent(cwd)),
          cwd,
          env,
          encoding: 'utf8',
          timeout: 30000
        }).stderr ?? ''
      )
    const sub = under(base, 'repo/sub')
    assert.equal(
      run(
        sub,
        runnerEnv({
          CLAUDE_PROJECT_DIR: repo,
          NEUROSTRATA_NAMESPACE: 'from-env'
        })
      ),
      'from-config'
    )

    // Markers: the session's folder decides, not the event's cwd.
    writeMarker(repo, 'example-outer')
    const api = under(base, 'repo/packages/api')
    writeMarker(api, 'example-inner')
    writeFileSync(
      join(api, '.NeuroStrata', 'neurostrata-plugin.json'),
      closedPort
    )
    assert.equal(
      run(api, runnerEnv({ CLAUDE_PROJECT_DIR: repo })),
      'example-outer'
    )
    assert.equal(
      run(api, runnerEnv({ CLAUDE_PROJECT_DIR: api })),
      'example-inner'
    )
  } finally {
    rmSync(base, { recursive: true, force: true })
  }
})

function writeClaudeWorkingSetParent(
  root,
  goldenRule = 'claim before editing'
) {
  writeMarker(root, 'gc-claude')
  writeFileSync(
    join(root, '.NeuroStrata', 'neurostrata-plugin.json'),
    JSON.stringify({ endpoint: 'http://127.0.0.1:1/mcp', requestTimeoutMs: 50 })
  )
  writeFileSync(
    join(root, '.NeuroStrata', 'active_session.json'),
    JSON.stringify({
      namespace: 'gc-claude',
      session_id: 'ses-claude-gc',
      task_id: 'task-claude-gc',
      status: 'in_progress',
      golden_rules: [goldenRule]
    })
  )
}

function runClaudeReply(event, root) {
  const run = runFailingRunner(event, root)
  assert.equal(run.status, 0, run.stderr)
  return JSON.parse(run.stdout)
}

test('working-set GC PostToolUse adds context and leaves the result whole', () => {
  const root = canonicalTempDir('ns-claude-ws-result-')
  try {
    writeClaudeWorkingSetParent(root)
    const raw = `HEAD${'x'.repeat(4000)}TAIL`
    const out = runClaudeReply(
      {
        hook_event_name: 'PostToolUse',
        session_id: 'ses-claude-gc',
        tool_name: 'Read',
        tool_use_id: 'tool-claude-1',
        tool_input: { file_path: 'src/a.ts' },
        tool_response: raw,
        cwd: root
      },
      root
    )
    assert.deepEqual(Object.keys(out), ['hookSpecificOutput'])
    assert.deepEqual(Object.keys(out.hookSpecificOutput).sort(), [
      'additionalContext',
      'hookEventName'
    ])
    assert.equal(out.hookSpecificOutput.hookEventName, 'PostToolUse')
    // Claude Code rejects the whole reply unless additionalContext is a string.
    assert.equal(typeof out.hookSpecificOutput.additionalContext, 'string')
    assert.match(
      out.hookSpecificOutput.additionalContext,
      /task:task-claude-gc/
    )

    const mixed = runClaudeReply(
      {
        hook_event_name: 'PostToolUse',
        session_id: 'ses-claude-gc',
        tool_name: 'Read',
        tool_use_id: 'tool-claude-mixed',
        tool_input: { file_path: 'src/mixed.ts' },
        tool_response: {
          content: [
            { type: 'image', url: 'image' },
            { type: 'text', text: raw }
          ]
        },
        cwd: root
      },
      root
    )
    assert.deepEqual(Object.keys(mixed.hookSpecificOutput).sort(), [
      'additionalContext',
      'hookEventName'
    ])
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('a subagent PostToolUse gets a changed frame but the main agent still does too', () => {
  const root = canonicalTempDir('ns-claude-gr-sub-')
  try {
    writeClaudeWorkingSetParent(root, 'claim before editing')
    runClaudeReply(
      {
        hook_event_name: 'SessionStart',
        session_id: 'ses-claude-gc',
        source: 'startup',
        cwd: root
      },
      root
    )
    const touch = (id, file, extra = {}) =>
      runClaudeReply(
        {
          hook_event_name: 'PostToolUse',
          session_id: 'ses-claude-gc',
          tool_name: 'Read',
          tool_use_id: id,
          tool_input: { file_path: file },
          tool_response: 'ok',
          cwd: root,
          ...extra
        },
        root
      )
    const sub = touch('s1', 'src/s.ts', {
      agent_id: 'agent-1',
      agent_type: 'general-purpose'
    })
    assert.match(sub.hookSpecificOutput.additionalContext, /src\/s\.ts/)
    // A host that names the parent call but no agent id is still a subagent:
    // if it were classified as main, the assertion below would lose the frame.
    const subByParent = touch('s2', 'src/s2.ts', {
      parent_tool_use_id: 'call-9'
    })
    assert.match(
      subByParent.hookSpecificOutput.additionalContext,
      /src\/s2\.ts/
    )
    const main = touch('m1', 'src/s2.ts')
    assert.match(main.hookSpecificOutput.additionalContext, /src\/s2\.ts/)
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('working-set GC SessionStart and Stop emit native shapes', () => {
  const root = canonicalTempDir('ns-claude-ws-boundary-')
  try {
    writeClaudeWorkingSetParent(root)
    const start = runClaudeReply(
      {
        hook_event_name: 'SessionStart',
        session_id: 'ses-claude-gc',
        cwd: root
      },
      root
    )
    assert.deepEqual(Object.keys(start), ['hookSpecificOutput'])
    assert.deepEqual(Object.keys(start.hookSpecificOutput).sort(), [
      'additionalContext',
      'hookEventName'
    ])
    assert.equal(start.hookSpecificOutput.hookEventName, 'SessionStart')
    assert.equal(typeof start.hookSpecificOutput.additionalContext, 'string')
    assert.ok(start.hookSpecificOutput.additionalContext.length > 0)

    // Claude Code turns Stop additionalContext into a new model turn, so a
    // changed frame must wait for the next tool call instead of waking the
    // agent with no user message. Only the note changes: the working set
    // written by SessionStart stays, as in a real session.
    const sessionFile = join(root, '.NeuroStrata', 'active_session.json')
    const session = JSON.parse(readFileSync(sessionFile, 'utf8'))
    const injectedAtStart = session.working_set.last_injected_fingerprint
    session.handoff_note = 'changed claude note'
    writeFileSync(sessionFile, JSON.stringify(session))
    const stop = runClaudeReply(
      { hook_event_name: 'Stop', session_id: 'ses-claude-gc', cwd: root },
      root
    )
    assert.deepEqual(stop, { continue: true })
    // Claude's Stop input has no turn or event id, so the boundary leaves the
    // stored frame alone and nothing is marked as sent.
    const afterStop = JSON.parse(readFileSync(sessionFile, 'utf8')).working_set
    assert.equal(
      afterStop.frame_fingerprint,
      session.working_set.frame_fingerprint
    )
    assert.equal(afterStop.last_injected_fingerprint, injectedAtStart)
    // A Bash call touches no file; its reply must still carry the changed
    // frame the agent has not seen.
    const next = runClaudeReply(
      {
        hook_event_name: 'PostToolUse',
        session_id: 'ses-claude-gc',
        tool_name: 'Bash',
        tool_use_id: 'tool-after-stop',
        tool_input: { command: 'true' },
        tool_response: 'ok',
        cwd: root
      },
      root
    )
    assert.match(
      next.hookSpecificOutput.additionalContext ?? '',
      /changed claude note/
    )

    // Even when Stop carries a turn/event id that advances the turn boundary
    // while the note changed, both fingerprints stay unchanged and the next tool
    // call still delivers the changed frame (#668 acceptance criteria).
    const session2 = JSON.parse(readFileSync(sessionFile, 'utf8'))
    const injectedBeforeTurnStop =
      session2.working_set.last_injected_fingerprint
    session2.handoff_note = 'second changed claude note'
    writeFileSync(sessionFile, JSON.stringify(session2))
    const stopWithTurn = runClaudeReply(
      {
        hook_event_name: 'Stop',
        session_id: 'ses-claude-gc',
        turn_id: 'turn-with-stop',
        event_id: 'stop-evt-1',
        cwd: root
      },
      root
    )
    assert.deepEqual(stopWithTurn, { continue: true })
    const afterTurnStop = JSON.parse(
      readFileSync(sessionFile, 'utf8')
    ).working_set
    assert.equal(
      afterTurnStop.last_injected_fingerprint,
      injectedBeforeTurnStop
    )
    assert.equal(
      afterTurnStop.frame_fingerprint,
      session2.working_set.frame_fingerprint
    )
    const nextAfterTurnStop = runClaudeReply(
      {
        hook_event_name: 'PostToolUse',
        session_id: 'ses-claude-gc',
        tool_name: 'Bash',
        tool_use_id: 'tool-after-turn-stop',
        tool_input: { command: 'true' },
        tool_response: 'ok',
        cwd: root
      },
      root
    )
    assert.match(
      nextAfterTurnStop.hookSpecificOutput.additionalContext ?? '',
      /second changed claude note/
    )

    const subagent = runClaudeReply(
      {
        hook_event_name: 'SubagentStop',
        session_id: 'ses-claude-gc',
        cwd: root
      },
      root
    )
    assert.deepEqual(subagent, { continue: true })
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('Stop replies are normalized to the documented shape (no wake-up fields)', () => {
  // The shipped handler answers Stop with { continue: true }; a stub bundle
  // that re-exports the real one stands in for a handler that returns a frame
  // plus other fields a future handler might add. Only the user-facing
  // systemMessage and a documented block decision may pass; everything else,
  // top-level or nested, is dropped.
  const root = canonicalTempDir('ns-claude-ws-stop-strip-')
  try {
    writeClaudeWorkingSetParent(root)
    const runnerDir = join(root, 'runner')
    mkdirSync(join(runnerDir, 'dist'), { recursive: true })
    copyFileSync(RUNNER, join(runnerDir, 'cli-hook.mjs'))
    const real = new URL('./dist/index.js', import.meta.url).href
    writeFileSync(
      join(runnerDir, 'dist', 'index.js'),
      [
        `export * from '${real}'`,
        `import real from '${real}'`,
        'export default {',
        '  ...real,',
        '  handleHookEvent: async () => ({',
        '    continue: true,',
        "    systemMessage: 'kept',",
        '    suppressOutput: true,',
        "    stopReason: 'handler stop',",
        "    decision: 'block',",
        "    reason: 'keep working',",
        "    hookSpecificOutput: { hookEventName: 'Stop', additionalContext: 'WAKE', systemMessage: 'nested wake' }",
        '  })',
        '}'
      ].join('\n')
    )
    // Both Stop and SubagentStop share the reply-shape contract: the hook
    // process must never leak wake-up context to the model on either.
    for (const hook_event_name of ['Stop', 'SubagentStop']) {
      const run = spawnSync(
        process.execPath,
        [join(runnerDir, 'cli-hook.mjs')],
        {
          input: JSON.stringify({
            hook_event_name,
            session_id: 'ses-claude-gc',
            cwd: root
          }),
          cwd: root,
          env: { ...process.env, CLAUDE_PROJECT_DIR: root },
          encoding: 'utf8',
          timeout: 30000
        }
      )
      assert.equal(run.status, 0, run.stderr)
      assert.deepEqual(
        JSON.parse(run.stdout),
        {
          continue: true,
          systemMessage: 'kept',
          // A bounded stopReason is part of the documented Stop shape; the
          // wake-up fields (hookSpecificOutput, suppressOutput) are not.
          stopReason: 'handler stop',
          decision: 'block',
          reason: 'keep working'
        },
        hook_event_name
      )
    }
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('Stop replies are normalized in the stand-in bundle path too', () => {
  // A bundle without working-set helpers takes the runner's stand-in path.
  // Stop's reply shape is still the runner's contract, not the bundle's.
  const root = canonicalTempDir('ns-claude-ws-stop-standin-')
  try {
    const runnerDir = join(root, 'runner')
    mkdirSync(join(runnerDir, 'dist'), { recursive: true })
    copyFileSync(RUNNER, join(runnerDir, 'cli-hook.mjs'))
    writeFileSync(
      join(runnerDir, 'dist', 'index.js'),
      [
        'export const initialize = async () => {}',
        'export const readHarnessConfig = () => ({})',
        'export const resolveHookProjectDir = () => process.env.CLAUDE_PROJECT_DIR',
        'export const usableNamespace = (value) => value',
        'export default {',
        '  handleHookEvent: async () => ({',
        '    continue: true,',
        "    systemMessage: 'kept',",
        "    decision: 'block',",
        "    reason: 'keep working',",
        "    hookSpecificOutput: { hookEventName: 'Stop', additionalContext: 'WAKE' }",
        '  })',
        '}'
      ].join('\n')
    )
    const run = spawnSync(process.execPath, [join(runnerDir, 'cli-hook.mjs')], {
      input: JSON.stringify({
        hook_event_name: 'Stop',
        session_id: 'ses-claude-gc',
        cwd: root
      }),
      cwd: root,
      env: { ...process.env, CLAUDE_PROJECT_DIR: root },
      encoding: 'utf8',
      timeout: 30000
    })
    assert.equal(run.status, 0, run.stderr)
    assert.deepEqual(JSON.parse(run.stdout), {
      continue: true,
      systemMessage: 'kept',
      decision: 'block',
      reason: 'keep working'
    })
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('Stop reply shaping keeps only the documented fields, per branch (K3)', () => {
  const root = canonicalTempDir('ns-claude-stop-branches-')
  try {
    const runnerDir = join(root, 'runner')
    mkdirSync(join(runnerDir, 'dist'), { recursive: true })
    copyFileSync(RUNNER, join(runnerDir, 'cli-hook.mjs'))
    writeFileSync(
      join(runnerDir, 'dist', 'index.js'),
      [
        'export const initialize = async () => {}',
        'export const readHarnessConfig = () => ({})',
        'export const resolveHookProjectDir = () => process.env.CLAUDE_PROJECT_DIR',
        'export const usableNamespace = (value) => value',
        'export default {',
        '  handleHookEvent: async () => JSON.parse(process.env.STOP_REPLY)',
        '}'
      ].join('\n')
    )
    const runStop = (reply) => {
      const run = spawnSync(
        process.execPath,
        [join(runnerDir, 'cli-hook.mjs')],
        {
          input: JSON.stringify({
            hook_event_name: 'Stop',
            session_id: 'ses-claude-gc',
            cwd: root
          }),
          cwd: root,
          env: {
            ...process.env,
            CLAUDE_PROJECT_DIR: root,
            STOP_REPLY: JSON.stringify(reply)
          },
          encoding: 'utf8',
          timeout: 30000
        }
      )
      assert.equal(run.status, 0, run.stderr)
      return JSON.parse(run.stdout)
    }
    // block keeps its reason ...
    assert.deepEqual(runStop({ decision: 'block', reason: 'keep working' }), {
      continue: true,
      decision: 'block',
      reason: 'keep working'
    })
    // ... and a block without one still carries a default reason, so the
    // block never reaches Claude as a reasonless decision.
    assert.deepEqual(runStop({ decision: 'block' }), {
      continue: true,
      decision: 'block',
      reason: 'Blocked by NeuroStrata hook'
    })
    // A reason with no block decision controls nothing and is dropped.
    assert.deepEqual(runStop({ reason: 'orphan' }), { continue: true })
    // Non-object replies shape to the bare continuation.
    for (const reply of ['a string', 42, null, [1, 2]]) {
      assert.deepEqual(runStop(reply), { continue: true }, String(reply))
    }
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('Stop drops hookSpecificOutput and preserves both injection marks when a frame is pending (C-N2)', () => {
  const root = canonicalTempDir('ns-claude-stop-strip-')
  try {
    writeClaudeWorkingSetParent(root)
    runClaudeReply(
      {
        hook_event_name: 'SessionStart',
        session_id: 'ses-claude-strip',
        cwd: root
      },
      root
    )
    // Make a pending frame change so the boundary has something it could emit.
    const sessionFile = join(root, '.NeuroStrata', 'active_session.json')
    const session = JSON.parse(readFileSync(sessionFile, 'utf8'))
    session.golden_rules = ['strip-me rule']
    writeFileSync(sessionFile, JSON.stringify(session))
    const before = JSON.parse(readFileSync(sessionFile, 'utf8')).working_set

    const stop = runClaudeReply(
      {
        hook_event_name: 'Stop',
        session_id: 'ses-claude-strip',
        turn_id: 'turn-strip',
        event_id: 'stop-strip-1',
        cwd: root
      },
      root
    )
    // Stop must not feed additionalContext back to Claude (would wake model).
    assert.deepEqual(stop, { continue: true })
    assert.equal(
      Object.prototype.hasOwnProperty.call(stop, 'hookSpecificOutput'),
      false
    )
    // The mechanism, not just the reply shape: the boundary preserved both
    // marks, so the next tool call still sees the frame as uninjected.
    const after = JSON.parse(readFileSync(sessionFile, 'utf8')).working_set
    assert.equal(after.frame_fingerprint, before.frame_fingerprint)
    assert.equal(
      after.last_injected_fingerprint,
      before.last_injected_fingerprint
    )
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('working-set GC SessionEnd and PreCompact reply without hookSpecificOutput', () => {
  // Claude Code rejects hookSpecificOutput on these events ("hookEventName:
  // expected one of ..."), so their no-op reply must be empty.
  const root = canonicalTempDir('ns-claude-ws-noop-')
  try {
    writeClaudeWorkingSetParent(root)
    for (const name of ['SessionEnd', 'PreCompact']) {
      const reply = runClaudeReply(
        { hook_event_name: name, session_id: 'ses-claude-gc', cwd: root },
        root
      )
      assert.deepEqual(reply, {}, name)
    }
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('UserPromptSubmit activates typed-edge neighbors before the model call', () => {
  const root = canonicalTempDir('ns-claude-ws-prompt-')
  try {
    writeClaudeWorkingSetParent(root)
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
      namespace: 'gc-claude',
      session_id: 'ses-claude-gc',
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
    const reply = runClaudeReply(
      {
        hook_event_name: 'UserPromptSubmit',
        session_id: 'ses-claude-gc',
        prompt: 'inspect file:src/a.ts',
        cwd: root
      },
      root
    )
    assert.equal(reply.hookSpecificOutput.hookEventName, 'UserPromptSubmit')
    assert.equal(typeof reply.hookSpecificOutput.additionalContext, 'string')
    assert.match(
      reply.hookSpecificOutput.additionalContext,
      /task:task-claude-gc/
    )
    assert.match(reply.hookSpecificOutput.additionalContext, /mem:r1/)
    const persisted = JSON.parse(readFileSync(path, 'utf8')).working_set
    assert.equal(persisted.turn_seq, 1)
    assert.equal(
      persisted.young_gen.find((node) => node.id === 'mem:r1')
        .last_touched_turn,
      1
    )
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

test('working-set GC non-pretool failures return neutral success', () => {
  const root = canonicalTempDir('ns-claude-ws-failure-')
  try {
    mkdirSync(join(root, '.NeuroStrata', 'plugins', 'claude'), {
      recursive: true
    })
    writeFileSync(
      join(root, '.NeuroStrata', 'plugins', 'claude', 'neurostrata.json'),
      '{'
    )
    // A failed hook answers `{}` for every event but PreToolUse; a failed
    // Stop additionally blocks the turn with exit code 2 (#425).
    for (const hook_event_name of [
      'PostToolUse',
      'SessionStart',
      'UnknownEvent'
    ]) {
      assert.deepEqual(runClaudeReply({ hook_event_name, cwd: root }, root), {})
    }
    const stop = runFailingRunner(stopEvent(root), root)
    assert.equal(stop.status, 2, stop.stderr)
    assert.equal(stop.stdout.trim(), '{}')
    const sub = runFailingRunner(
      { hook_event_name: 'SubagentStop', cwd: root },
      root
    )
    assert.equal(sub.status, 0, sub.stderr)
    assert.deepEqual(JSON.parse(sub.stdout), {})
  } finally {
    resetModuleState()
    rmSync(root, { recursive: true, force: true })
  }
})

// ── PR #400: event-specific hook failure replies ────────────────────────
function runFailingRunner(event, projectDir) {
  const env = { ...process.env }
  delete env.CLAUDE_PROJECT_DIR
  delete env.NEUROSTRATA_NAMESPACE
  delete env.NEUROSTRATA_HOOK_EVENT
  return spawnSync(process.execPath, [RUNNER], {
    input: JSON.stringify(event),
    cwd: projectDir,
    env: { ...env, CLAUDE_PROJECT_DIR: projectDir },
    encoding: 'utf8',
    timeout: 30000
  })
}

test('hook runner replies in the shape of the failing event (#400)', () => {
  const base = canonicalTempDir('ns-claude-hookfail-')
  try {
    buildLayout(base, ['repo neurostrata-dir'])
    const repo = under(base, 'repo')
    const config = join(
      repo,
      '.NeuroStrata',
      'plugins',
      'claude',
      'neurostrata.json'
    )
    mkdirSync(dirname(config), { recursive: true })
    writeFileSync(config, '{ broken json')

    const stop = runFailingRunner(stopEvent(repo), repo)
    assert.equal(
      stop.status,
      2,
      `Stop must block the turn; stderr=${stop.stderr.slice(0, 200)}`
    )
    assert.equal(stop.stdout.trim(), '{}')

    const pre = runFailingRunner(
      {
        hook_event_name: 'PreToolUse',
        cwd: repo,
        tool_name: 'Write',
        tool_input: {}
      },
      repo
    )
    assert.equal(pre.status, 0)
    const reply = JSON.parse(pre.stdout)
    assert.equal(reply.hookSpecificOutput.hookEventName, 'PreToolUse')
    assert.equal(reply.hookSpecificOutput.permissionDecision, 'deny')

    // An event without a permission decision answers {}, whether the bundle
    // lacks its handler or the hook fails on the broken config (Claude's
    // SessionStart always goes to the plugin).
    for (const name of [
      'SessionStart',
      'SessionEnd',
      'PreCompact',
      'PostToolUse'
    ]) {
      const quiet = runFailingRunner(
        { hook_event_name: name, cwd: repo, session_id: 'failing' },
        repo
      )
      assert.equal(quiet.status, 0, name)
      assert.deepEqual(JSON.parse(quiet.stdout), {}, name)
    }
  } finally {
    rmSync(base, { recursive: true, force: true })
  }
})

test('cli hook ignores an invalid NEUROSTRATA_NAMESPACE (#400)', () => {
  const base = canonicalTempDir('ns-claude-badenv-')
  try {
    buildLayout(base, ['repo neurostrata-dir'])
    const repo = under(base, 'repo')
    writeFileSync(
      join(repo, '.NeuroStrata', 'neurostrata-plugin.json'),
      JSON.stringify({ endpoint: 'http://127.0.0.1:1/mcp' })
    )
    const env = runnerEnv({
      CLAUDE_PROJECT_DIR: repo,
      NEUROSTRATA_NAMESPACE: '$NS; rm -rf /'
    })
    const ns = namespaceIn(runClaudeHook(stopEvent(repo), repo, env))
    assert.notEqual(ns, '$NS; rm -rf /')
  } finally {
    rmSync(base, { recursive: true, force: true })
  }
})

// ── Session lifecycle reports (session ownership plan 4) ────────────────
import { spawn as spawnAsync } from 'node:child_process'

/** Runs the hook runner without blocking this process's event loop, so a
 *  daemon stand-in in this process can answer it. */
function runHookAsync(event, cwd, env) {
  return new Promise((done) => {
    const started = Date.now()
    const child = spawnAsync(process.execPath, [RUNNER], { cwd, env })
    let stdout = ''
    let stderr = ''
    child.stdout.on('data', (c) => (stdout += c))
    child.stderr.on('data', (c) => (stderr += c))
    child.on('close', (status) =>
      done({ status, stdout, stderr, ms: Date.now() - started })
    )
    child.stdin.end(JSON.stringify(event))
  })
}

/** mode: 'down' (nothing listens), a status code, 'hang', or a JSON reply. */
function lifecycleStandIn(mode) {
  if (mode === 'down')
    return Promise.resolve({ endpoint: 'http://127.0.0.1:1/mcp', close() {} })
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      const call = sessionReportCall(body)
      if (call) {
        if (mode === 'hang') return
        if (typeof mode === 'number') {
          res.writeHead(mode)
          res.end()
          return
        }
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify(sessionReportReply(call.id, mode)))
        return
      }
      res.writeHead(503)
      res.end()
    })
  })
  return new Promise((done) =>
    server.listen(0, '127.0.0.1', () =>
      done({
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        close() {
          server.closeAllConnections?.()
          server.close()
        }
      })
    )
  )
}

function lifecycleRepo(endpoint) {
  const base = canonicalTempDir('ns-claude-lifecycle-')
  buildLayout(base, ['repo neurostrata-dir'])
  const repo = under(base, 'repo')
  writeFileSync(
    join(repo, '.NeuroStrata', 'neurostrata-plugin.json'),
    JSON.stringify({ endpoint, namespace: 'LifecycleNs' })
  )
  return { base, repo }
}

test('lifecycle report never blocks the hook', async () => {
  for (const mode of ['down', 404, 'hang']) {
    const daemon = await lifecycleStandIn(mode)
    const { base, repo } = lifecycleRepo(daemon.endpoint)
    try {
      const env = runnerEnv({ CLAUDE_PROJECT_DIR: repo, CLAUDE_PID: '4242' })
      for (const [name, extra] of [
        ['SessionEnd', { reason: 'clear' }],
        ['PreCompact', { trigger: 'manual' }]
      ]) {
        const run = await runHookAsync(
          { hook_event_name: name, session_id: 'ses-a', cwd: repo, ...extra },
          repo,
          env
        )
        assert.equal(run.status, 0, `${mode} ${name}: ${run.stderr}`)
        assert.deepEqual(JSON.parse(run.stdout), {}, `${mode} ${name}`)
        assert.ok(run.ms < 3000, `${mode} ${name} took ${run.ms} ms`)
      }
      const start = await runHookAsync(
        {
          hook_event_name: 'SessionStart',
          session_id: 'ses-b',
          source: 'clear',
          cwd: repo
        },
        repo,
        env
      )
      assert.equal(start.status, 0, `${mode} SessionStart: ${start.stderr}`)
      assert.equal(
        JSON.parse(start.stdout).hookSpecificOutput.hookEventName,
        'SessionStart'
      )
    } finally {
      daemon.close()
      rmSync(base, { recursive: true, force: true })
    }
  }
})

test('the working-set session start frame lists them too', async () => {
  const daemon = await lifecycleStandIn({
    ok: true,
    did: [],
    skipped: null,
    handoffs: [
      {
        task_id: 'neurostrata-t1',
        title: 'Parser',
        reason: 'clear',
        note: 'handoff (clear, 2026-12-08T10:00:00Z): status in_progress.'
      }
    ]
  })
  const { base, repo } = lifecycleRepo(daemon.endpoint)
  try {
    const run = await runHookAsync(
      {
        hook_event_name: 'SessionStart',
        session_id: 'ses-b',
        source: 'startup',
        cwd: repo
      },
      repo,
      runnerEnv({ CLAUDE_PROJECT_DIR: repo })
    )
    assert.equal(run.status, 0, run.stderr)
    const context = JSON.parse(run.stdout).hookSpecificOutput.additionalContext
    assert.match(context, /\[NeuroStrata Handoffs\]/)
    assert.match(context, /neurostrata-t1 \(Parser\): handoff \(clear, /)
  } finally {
    daemon.close()
    rmSync(base, { recursive: true, force: true })
  }
})

test("a pending report goes out before the agent's own prefixed MCP call", async () => {
  const seen = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', () => {
      const call = sessionReportCall(body)
      seen.push(call ? call.report : req.url)
      if (call) {
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(
          JSON.stringify(
            sessionReportReply(call.id, { ok: true, did: [], skipped: null })
          )
        )
        return
      }
      res.writeHead(503)
      res.end()
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const endpoint = `http://127.0.0.1:${server.address().port}/mcp`
  const { base, repo } = lifecycleRepo(endpoint)
  try {
    const now = Date.now()
    writeFileSync(
      join(repo, '.NeuroStrata', 'active_session.json'),
      JSON.stringify({
        pending_events: [
          {
            id: 'pending-1',
            at: now - 1000,
            body: {
              namespace: 'LifecycleNs',
              session_id: 'ses-a',
              folder: repo,
              kind: 'end',
              reason: 'clear'
            }
          }
        ]
      })
    )
    const run = await runHookAsync(
      {
        hook_event_name: 'PreToolUse',
        session_id: 'ses-b',
        cwd: repo,
        tool_name: 'mcp__neurostrata__neurostrata_task_claim',
        tool_input: { id: 't-1', namespace: 'LifecycleNs' }
      },
      repo,
      // Isolate from a developer's ~/.config/neurostrata/daemon.token so this
      // legacy no-token client is deterministically tokenless.
      runnerEnv({
        CLAUDE_PROJECT_DIR: repo,
        NEUROSTRATA_TOKEN_DIR: join(base, 'no-token')
      })
    )
    assert.equal(run.status, 0, run.stderr)
    const reports = seen.filter((s) => typeof s === 'object')
    assert.deepEqual(
      reports.map((r) => [r.kind, r.session_id]),
      [['end', 'ses-a']],
      `seen: ${JSON.stringify(seen)}`
    )
    const file = JSON.parse(
      readFileSync(join(repo, '.NeuroStrata', 'active_session.json'), 'utf8')
    )
    assert.deepEqual(file.pending_events ?? [], [])
  } finally {
    server.closeAllConnections?.()
    server.close()
    rmSync(base, { recursive: true, force: true })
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

test('a PreToolUse through the runner, in the Claude Code spelling, skips the task listing and the capability probe', async () => {
  // One process per event: the guard resolves the session's task itself.
  const run = await runHookAgainstRecordingDaemon({
    runner: RUNNER,
    event: (root) => ({
      hook_event_name: 'PreToolUse',
      session_id: 'ses-claude-lean',
      cwd: root,
      tool_name: 'Bash',
      tool_input: { command: 'cargo build' }
    }),
    env: (root) => ({ CLAUDE_PROJECT_DIR: root })
  })
  assertLeanPreToolUse(assert, run, 'ses-claude-lean')
})

const withHooks = hookRunnerRulesTests({
  label: 'claude',
  launch: true,
  waitsForStart: true,
  oneDeadline: true,
  runner: () => RUNNER,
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

// The last release whose hooks took the rules from the session file and marked
// there what they had sent.
const OLD_RELEASE = '4309338d508792e666a9e2f93b6ce7fda8648e35'
const oldPart = (rel) =>
  spawnSync('git', ['show', `${OLD_RELEASE}:plugins/claude/${rel}`], {
    cwd: dirname(RUNNER),
    maxBuffer: 1 << 26
  })
const hasOldRelease = oldPart('cli-hook.mjs').status === 0

for (const newFirst of [false, true])
  test(
    `claude: an old and a new bundle taking turns lose no rule, the ${newFirst ? 'new' : 'old'} one first`,
    { skip: !hasOldRelease && 'this clone does not hold the old release' },
    () =>
      withHooks(async ({ state, hook, sessionFile, root }) => {
        const dir = join(root, '.NeuroStrata', 'plugins', 'claude')
        mkdirSync(join(dir, 'dist'), { recursive: true })
        for (const rel of ['cli-hook.mjs', 'dist/index.js'])
          writeFileSync(join(dir, rel), oldPart(rel).stdout)
        const oldRunner = join(dir, 'cli-hook.mjs')
        // The daemon keeps the file's list for windows that run an old bundle.
        const setRules = (rules) => {
          state.rules = rules
          let session = { namespace: 'hook-rules' }
          try {
            session = JSON.parse(readFileSync(sessionFile, 'utf8'))
          } catch {}
          session.golden_rules = rules.map(
            ({ id, text }) => `[rule] ${id}: ${text}`
          )
          writeFileSync(sessionFile, JSON.stringify(session))
        }
        const shownBy = async (isNew, name, extra) =>
          (await hook(name, extra, isNew ? {} : { use: oldRunner }))
            .hookSpecificOutput?.additionalContext ?? ''
        const first = [
          { id: 'rule-1', text: 'claim a task first' },
          { id: 'rule-2', text: 'never force-push' }
        ]
        const changed = [
          { id: 'rule-1', text: 'claim a task, then edit' },
          first[1],
          { id: 'rule-3', text: 'run the tests' }
        ]
        for (const source of ['startup', 'compact']) {
          for (const rules of [first, changed]) {
            setRules(rules)
            const shown = { old: '', new: '' }
            // Only the first pass opens the context.
            const start = rules === first
            for (let turn = 0; turn < 4; turn++) {
              const isNew = (turn % 2 === 0) === newFirst
              shown[isNew ? 'new' : 'old'] += await shownBy(
                isNew,
                start && turn === 0 ? 'SessionStart' : 'PostToolUse',
                start && turn === 0 ? { source } : {}
              )
            }
            const owed = start ? rules : [rules[0], rules[2]]
            for (const { text } of owed)
              assert.ok(
                shown.new.includes(`| ${text}\n`),
                `${source}: ${text}\n${JSON.stringify(shown, null, 1)}`
              )
            if (start && !newFirst)
              for (const { text } of owed)
                assert.ok(shown.old.includes(text), shown.old)
          }
        }
        assert.deepEqual(
          state.givenBack.filter((id) => id !== '*'),
          []
        )
      })
  )

test("claude: another session's failing report leaves the rules of the others tracked", () =>
  withHooks(async ({ state, hook }) => {
    state.rules = ['r1', 'r2'].map((id) => ({ id, text: id.repeat(3000) }))
    const shows = async (name, extra) => {
      const reply = await hook(name, extra)
      const text = reply.hookSpecificOutput?.additionalContext ?? ''
      return state.rules
        .filter((rule) => text.includes(rule.text))
        .map(({ id }) => id)
        .join()
    }
    state.failing = new Set(['ses-a'])
    await shows('SessionStart', { source: 'compact', session_id: 'ses-a' })
    // Running before the failure, and starting during it.
    for (const start of [false, true]) {
      const own = { session_id: `ses-${start}` }
      const first = start
        ? await shows('SessionStart', { source: 'startup', ...own })
        : await shows('PostToolUse', own)
      assert.equal(first, 'r1')
      assert.equal(await shows('PostToolUse', own), 'r2')
      assert.equal(await shows('PostToolUse', own), '')
    }
    assert.ok(
      state.reports.some((r) => r.session_id === 'ses-true'),
      'the new session is reported'
    )
    const failing = { session_id: 'ses-a' }
    assert.equal(await shows('PostToolUse', failing), 'r1')
    assert.equal(await shows('PostToolUse', failing), 'r1')
    state.failing = null
    assert.equal(await shows('PostToolUse', failing), 'r1')
    assert.equal(await shows('PostToolUse', failing), 'r2')
  }))

test("claude: another session's hanging report leaves the rules of the others tracked", () =>
  withHooks(async ({ state, hook }) => {
    state.rules = ['r1', 'r2'].map((id) => ({ id, text: id.repeat(3000) }))
    const shows = async (session_id, name = 'PostToolUse', extra = {}) => {
      const reply = await hook(name, { session_id, ...extra })
      const text = reply.hookSpecificOutput?.additionalContext ?? ''
      return state.rules
        .filter((rule) => text.includes(rule.text))
        .map(({ id }) => id)
        .join()
    }
    state.stallReports = true
    await shows('ses-a', 'SessionStart', { source: 'compact' })
    assert.equal(await shows('ses-b'), 'r1')
    assert.equal(await shows('ses-b'), 'r2')
    assert.equal(await shows('ses-b'), '')
    // Its own reset hangs, then waits behind the other session's.
    assert.equal(await shows('ses-a'), 'r1')
    assert.equal(await shows('ses-a'), 'r1')
    await shows('ses-b', 'SessionStart', { source: 'compact' })
    assert.equal(await shows('ses-b'), 'r1')
    assert.equal(await shows('ses-b'), 'r1')
    state.stallReports = false
    assert.equal(await shows('ses-b'), 'r1')
    assert.equal(await shows('ses-b'), 'r2')
  }))

for (const [count, ms] of [
  [9, 100],
  [3, 400]
])
  test(`claude: ${count} sessions whose reports fail after ${ms} ms cost another session one of them per hook`, () =>
    withHooks(async ({ state, hook, sessionFile }) => {
      state.rules = ['r1', 'r2'].map((id) => ({ id, text: id.repeat(3000) }))
      const failing = Array.from({ length: count }, (_, i) => `ses-${i}`)
      state.failing = new Set(failing)
      for (const session_id of failing) await hook('PreCompact', { session_id })
      const { pending_events } = JSON.parse(readFileSync(sessionFile, 'utf8'))
      assert.equal(pending_events.length, count)
      state.failsAfterMs = ms
      const own = { session_id: 'ses-own' }
      for (const [name, id] of [
        ['SessionStart', 'r1'],
        ['PostToolUse', 'r2']
      ]) {
        state.reports.length = 0
        const reply = await hook(name, own)
        const shown = reply.hookSpecificOutput?.additionalContext ?? ''
        const text = state.rules.find((rule) => rule.id === id).text
        assert.ok(shown.includes(text), `${name}: ${shown.slice(0, 200)}`)
        const others = state.reports.filter((r) => r.session_id !== 'ses-own')
        assert.equal(others.length, 1, name)
      }
    }))
