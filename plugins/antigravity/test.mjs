import { trackedRules } from '../../tests/fixtures/golden-rules-daemon.mjs'
import { adapterRulesTests } from '../../tests/fixtures/adapter-rules-tests.mjs'
import test, { describe } from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import { spawn } from 'node:child_process'
import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  rmSync,
  symlinkSync,
  writeFileSync
} from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { buildOverwrite } from './cli-hook.mjs'

const HERE = dirname(fileURLToPath(import.meta.url))

function startMockDaemon(handler) {
  const calls = []
  const server = http.createServer(async (req, res) => {
    let body = ''
    for await (const chunk of req) body += chunk
    let rpc = null
    try {
      rpc = JSON.parse(body)
    } catch {
      rpc = null
    }
    if (rpc) calls.push(rpc)
    const result = handler(rpc, calls)
    res.setHeader('Content-Type', 'application/json')
    res.end(
      JSON.stringify({
        jsonrpc: '2.0',
        id: rpc ? rpc.id : 1,
        result
      })
    )
  })
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      const addr = server.address()
      resolve({
        calls,
        endpoint: `http://127.0.0.1:${addr.port}/mcp`,
        close: () => new Promise((r) => server.close(r))
      })
    })
  })
}

function runCliHook(event, { endpoint, projectDir }) {
  return new Promise((resolve, reject) => {
    const runnerDir = join(projectDir, '.NeuroStrata', 'plugins', 'antigravity')
    mkdirSync(join(runnerDir, 'dist'), { recursive: true })
    copyFileSync(
      join(HERE, 'dist', 'index.js'),
      join(runnerDir, 'dist', 'index.js')
    )
    copyFileSync(join(HERE, 'cli-hook.mjs'), join(runnerDir, 'cli-hook.mjs'))
    writeFileSync(
      join(runnerDir, 'package.json'),
      JSON.stringify({ type: 'module' })
    )
    writeFileSync(
      join(runnerDir, 'neurostrata.json'),
      JSON.stringify({ id: 'neurostrata-antigravity', namespace: 'TestNS' })
    )
    const fetchShim = join(runnerDir, 'fetch-shim.mjs')
    writeFileSync(
      fetchShim,
      'const realFetch = globalThis.fetch.bind(globalThis);\n' +
        `globalThis.fetch = (_url, opts) => realFetch(${JSON.stringify(endpoint)}, opts);\n`
    )
    const child = spawn(
      process.execPath,
      [
        '--import',
        pathToFileURL(fetchShim).href,
        join(runnerDir, 'cli-hook.mjs')
      ],
      {
        cwd: projectDir,
        env: { ...process.env, NEUROSTRATA_NAMESPACE: 'TestNS' },
        stdio: ['pipe', 'pipe', 'pipe']
      }
    )
    let stdout = ''
    let stderr = ''
    child.stdout.on('data', (d) => (stdout += d))
    child.stderr.on('data', (d) => (stderr += d))
    child.on('error', reject)
    child.on('close', (code) => {
      try {
        resolve({
          code,
          stderr,
          stdout,
          json: stdout.trim() ? JSON.parse(stdout) : null
        })
      } catch (e) {
        reject(
          new Error(`invalid stdout JSON (${e}): ${stdout}\nstderr: ${stderr}`)
        )
      }
    })
    child.stdin.end(JSON.stringify(event))
  })
}

function textRpc(payload) {
  return { content: [{ type: 'text', text: JSON.stringify(payload) }] }
}

/** `handler` with a daemon that has this Golden Rule. */
function servingRule(id, text, handler) {
  const rules = trackedRules([{ id, text }])
  return (rpc, calls) =>
    rpc?.params?.arguments?.trigger === 'golden_rules'
      ? textRpc(rules.answer(rpc.params.arguments))
      : handler(rpc, calls)
}

describe('@neurostrata/antigravity-plugin cli-hook contract', () => {
  test('PreToolUse denies mutating run_command with strict protojson', async () => {
    const daemon = await startMockDaemon((rpc) => {
      if (rpc?.params?.name === 'neurostrata_guard_validate') {
        return textRpc({
          verdict: {
            bucket: 'DeterministicReject',
            reasons: ['No active task claimed for mutation'],
            constraints: []
          }
        })
      }
      return textRpc({})
    })
    const dir = mkdtempSync(join(tmpdir(), 'ns-agy-test-'))
    try {
      const res = await runCliHook(
        {
          hookEventName: 'PreToolUse',
          conversationId: 'agy-conv-1',
          cwd: dir,
          stepIdx: 1,
          toolCall: {
            id: 'tc-1',
            name: 'run_command',
            args: { CommandLine: 'rm -rf ./build' }
          }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(res.code, 0)
      assert.equal(res.json.decision, 'deny')
      assert.match(res.json.reason, /No active task claimed/)
      assert.equal('hookSpecificOutput' in res.json, false)
      const guardCall = daemon.calls.find(
        (c) => c?.params?.name === 'neurostrata_guard_validate'
      )
      assert.ok(guardCall, 'must call neurostrata_guard_validate')
      assert.equal(guardCall.params.arguments.action_type, 'bash')
      assert.equal(guardCall.params.arguments.is_mutating, true)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('PreToolUse marks read-only run_command as shell-exempt (is_mutating: false)', async () => {
    const daemon = await startMockDaemon((rpc) => {
      if (rpc?.params?.name === 'neurostrata_guard_validate') {
        return textRpc({
          verdict: {
            bucket: 'DeterministicAllow',
            reasons: [],
            constraints: []
          }
        })
      }
      return textRpc({})
    })
    const dir = mkdtempSync(join(tmpdir(), 'ns-agy-test-'))
    try {
      const res = await runCliHook(
        {
          hookEventName: 'PreToolUse',
          conversationId: 'agy-conv-2',
          cwd: dir,
          toolCall: {
            id: 'tc-2',
            name: 'run_command',
            args: { CommandLine: 'git status' }
          }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(res.code, 0)
      assert.equal(res.json.decision, 'allow')
      assert.equal('overwrite' in res.json, false)
      const guardCall = daemon.calls.find(
        (c) => c?.params?.name === 'neurostrata_guard_validate'
      )
      assert.ok(guardCall)
      assert.equal(guardCall.params.arguments.is_mutating, false)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('PreToolUse stamps session_id and worktree onto mcp_neurostrata_neurostrata_task_claim via overwrite', async () => {
    const daemon = await startMockDaemon(() => textRpc({}))
    const dir = mkdtempSync(join(tmpdir(), 'ns-agy-test-'))
    try {
      const res = await runCliHook(
        {
          hookEventName: 'PreToolUse',
          conversationId: 'agy-conv-3',
          cwd: dir,
          toolCall: {
            id: 'tc-3',
            name: 'mcp_neurostrata_neurostrata_task_claim',
            args: { namespace: 'TestNS', id: 'ns-123' }
          }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(res.code, 0)
      assert.equal(res.json.decision, 'allow')
      assert.equal(res.json.overwrite?.session_id, 'agy-conv-3')
      assert.equal(typeof res.json.overwrite?.worktree, 'string')
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('PreToolUse injects subagent_prompt_injection into invoke_subagent Prompt and delegate_task task', async () => {
    const injection =
      '### NeuroStrata Task & Graph Context (PASTE INTO ALL SUBAGENT PROMPTS)\n- Task ID: `ns-99`'
    const daemon = await startMockDaemon((rpc) => {
      if (rpc?.params?.name === 'neurostrata_task_list') {
        return textRpc({
          tasks: [
            {
              id: 'ns-99',
              status: 'in_progress',
              session_id: 'agy-conv-4',
              subagent_prompt_injection: injection
            }
          ],
          golden_rules_prompt: injection
        })
      }
      return textRpc({})
    })
    const dir = mkdtempSync(join(tmpdir(), 'ns-agy-test-'))
    try {
      const subRes = await runCliHook(
        {
          hookEventName: 'PreToolUse',
          conversationId: 'agy-conv-4',
          cwd: dir,
          toolCall: {
            id: 'tc-4',
            name: 'invoke_subagent',
            args: {
              TypeName: 'research',
              Role: 'Scout',
              Prompt: 'Inspect repo'
            }
          }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(subRes.code, 0)
      assert.equal(subRes.json.decision, 'allow')
      assert.ok(
        subRes.json.overwrite?.Prompt?.includes(
          '### NeuroStrata Task & Graph Context'
        )
      )
      assert.ok(subRes.json.overwrite?.Prompt?.includes('Inspect repo'))
      assert.equal('prompt' in (subRes.json.overwrite ?? {}), false)

      const delRes = await runCliHook(
        {
          hookEventName: 'PreToolUse',
          conversationId: 'agy-conv-4',
          cwd: dir,
          toolCall: {
            id: 'tc-5',
            name: 'mcp_t3-code_delegate_task',
            args: { task: 'Review diff', toolSummary: 'Review' }
          }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(delRes.code, 0)
      assert.equal(delRes.json.decision, 'allow')
      assert.ok(
        delRes.json.overwrite?.task?.includes(
          '### NeuroStrata Task & Graph Context'
        )
      )
      assert.ok(delRes.json.overwrite?.task?.includes('Review diff'))
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('SessionStart emits injectSteps systemMessage with handoffs and Golden Rules', async () => {
    const daemon = await startMockDaemon(
      servingRule('r1', 'Always verify before push', (rpc) => {
        if (rpc?.params?.name === 'neurostrata_session_report') {
          return textRpc({
            ok: true,
            handoffs: [{ task_id: 'ns-42', note: 'Finished step 1' }]
          })
        }
        return textRpc({})
      })
    )
    const dir = mkdtempSync(join(tmpdir(), 'ns-agy-test-'))
    try {
      mkdirSync(join(dir, '.NeuroStrata'), { recursive: true })
      writeFileSync(
        join(dir, '.NeuroStrata', 'active_session.json'),
        JSON.stringify({
          namespace: 'TestNS',
          golden_rules: ['[rule] r1: Always verify before push']
        })
      )
      const res = await runCliHook(
        {
          hookEventName: 'SessionStart',
          conversationId: 'agy-conv-5',
          cwd: dir,
          workspacePaths: [dir]
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(res.code, 0)
      assert.ok(Array.isArray(res.json.injectSteps))
      const msg = res.json.injectSteps[0]?.systemMessage?.systemMessage ?? ''
      assert.match(msg, /Always verify before push/)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('PostToolUse returns {} without overwriteResult and Stop returns {} on normal completion', async () => {
    const daemon = await startMockDaemon(() => textRpc({}))
    const dir = mkdtempSync(join(tmpdir(), 'ns-agy-test-'))
    try {
      const postRes = await runCliHook(
        {
          hookEventName: 'PostToolUse',
          conversationId: 'agy-conv-6',
          cwd: dir,
          stepIdx: 2,
          toolCall: {
            id: 'tc-6',
            name: 'read_file',
            args: { Path: join(dir, 'README.md') }
          }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(postRes.code, 0)
      assert.deepEqual(postRes.json, {})

      const stopRes = await runCliHook(
        {
          hookEventName: 'Stop',
          conversationId: 'agy-conv-6',
          cwd: dir,
          executionNum: 1,
          terminationReason: 'NO_TOOL_CALL',
          continuationActive: false
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(stopRes.code, 0)
      assert.deepEqual(stopRes.json, {})
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('buildOverwrite maps updated command to Antigravity CommandLine', () => {
    const out = buildOverwrite(
      { CommandLine: 'echo hi', Cwd: '/tmp' },
      { command: 'echo safe', Cwd: '/tmp' },
      undefined
    )
    assert.deepEqual(out, { CommandLine: 'echo safe' })
  })

  test('symlinked cli-hook.mjs entrypoint executes main and emits valid JSON', async () => {
    const daemon = await startMockDaemon(() => textRpc({}))
    const dir = mkdtempSync(join(tmpdir(), 'ns-agy-sym-'))
    try {
      const runnerDir = join(dir, '.NeuroStrata', 'plugins', 'antigravity')
      mkdirSync(join(runnerDir, 'dist'), { recursive: true })
      copyFileSync(
        join(HERE, 'dist', 'index.js'),
        join(runnerDir, 'dist', 'index.js')
      )
      copyFileSync(join(HERE, 'cli-hook.mjs'), join(runnerDir, 'cli-hook.mjs'))
      writeFileSync(
        join(runnerDir, 'package.json'),
        JSON.stringify({ type: 'module' })
      )
      writeFileSync(
        join(runnerDir, 'neurostrata.json'),
        JSON.stringify({ id: 'neurostrata-antigravity', namespace: 'TestNS' })
      )
      const fetchShim = join(runnerDir, 'fetch-shim.mjs')
      writeFileSync(
        fetchShim,
        'const realFetch = globalThis.fetch.bind(globalThis);\n' +
          `globalThis.fetch = (_url, opts) => realFetch(${JSON.stringify(daemon.endpoint)}, opts);\n`
      )

      const symlinkRoot = join(dir, 'symlink-root')
      symlinkSync(join(dir, '.NeuroStrata'), symlinkRoot, 'dir')
      const symlinkRunner = join(
        symlinkRoot,
        'plugins',
        'antigravity',
        'cli-hook.mjs'
      )

      const res = await new Promise((resolve, reject) => {
        const child = spawn(
          process.execPath,
          ['--import', pathToFileURL(fetchShim).href, symlinkRunner],
          {
            cwd: dir,
            env: { ...process.env, NEUROSTRATA_NAMESPACE: 'TestNS' },
            stdio: ['pipe', 'pipe', 'pipe']
          }
        )
        let stdout = ''
        let stderr = ''
        child.stdout.on('data', (d) => (stdout += d))
        child.stderr.on('data', (d) => (stderr += d))
        child.on('error', reject)
        child.on('close', (code) => {
          try {
            resolve({
              code,
              stderr,
              stdout,
              json: stdout.trim() ? JSON.parse(stdout) : null
            })
          } catch (e) {
            reject(
              new Error(
                `invalid stdout JSON (${e}): ${stdout}\nstderr: ${stderr}`
              )
            )
          }
        })
        child.stdin.end(
          JSON.stringify({
            hookEventName: 'PostToolUse',
            conversationId: 'agy-symlink-1',
            cwd: dir,
            toolCall: {
              id: 'tc-sym-1',
              name: 'read_file',
              args: { Path: join(dir, 'README.md') }
            }
          })
        )
      })

      assert.equal(res.code, 0)
      assert.deepEqual(res.json, {})
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })
})

adapterRulesTests({
  label: 'antigravity',
  runner: () => join(HERE, 'cli-hook.mjs'),
  event: (name, root) => ({
    hookEventName: name.split(' ')[0],
    conversationId: 'ses-antigravity',
    workspacePaths: [root],
    ...(name.startsWith('PreInvocation')
      ? { invocationNum: Number(name.split(' ')[1]) }
      : {}),
    toolCall: { name: 'run_command', args: { CommandLine: 'npm test' } }
  }),
  text: (reply) =>
    (reply.injectSteps ?? [])
      .map((step) => step.systemMessage.systemMessage)
      .join(''),
  start: 'SessionStart',
  later: ['PreInvocation 0', 'PreInvocation 3'],
  silent: ['PreToolUse', 'PostToolUse', 'Stop'],
  ownTool: {
    toolCall: {
      name: 'mcp__neurostrata__neurostrata_get_snapshot',
      args: { namespace: 'hook-rules' }
    }
  }
})
