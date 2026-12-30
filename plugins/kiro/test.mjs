import test, { describe } from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import { spawn } from 'node:child_process'
import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  rmSync,
  writeFileSync
} from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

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
    res.setHeader('Content-Type', 'application/json')
    res.end(
      JSON.stringify({
        jsonrpc: '2.0',
        id: rpc ? rpc.id : 1,
        result: handler(rpc, calls)
      })
    )
  })
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      resolve({
        calls,
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        close: () => new Promise((r) => server.close(r))
      })
    })
  })
}

function textRpc(payload) {
  return { content: [{ type: 'text', text: JSON.stringify(payload) }] }
}

function runRunner(event, { endpoint, projectDir, hookEvent, hookEventArg }) {
  return new Promise((resolve, reject) => {
    const runnerDir = join(projectDir, '.NeuroStrata', 'plugins', 'kiro')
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
      JSON.stringify({ id: 'neurostrata-kiro', namespace: 'TestNS' })
    )
    const fetchShim = join(runnerDir, 'fetch-shim.mjs')
    writeFileSync(
      fetchShim,
      'const realFetch = globalThis.fetch.bind(globalThis);\n' +
        `globalThis.fetch = (_url, opts) => realFetch(${JSON.stringify(endpoint)}, opts);\n`
    )
    const args = [
      '--import',
      pathToFileURL(fetchShim).href,
      join(runnerDir, 'cli-hook.mjs')
    ]
    if (hookEventArg) args.push('--event', hookEventArg)
    const child = spawn(process.execPath, args, {
      cwd: projectDir,
      env: {
        ...process.env,
        NEUROSTRATA_NAMESPACE: 'TestNS',
        ...(hookEvent ? { NEUROSTRATA_HOOK_EVENT: hookEvent } : {})
      },
      stdio: ['pipe', 'pipe', 'pipe']
    })
    let stdout = ''
    let stderr = ''
    child.stdout.on('data', (d) => (stdout += d))
    child.stderr.on('data', (d) => (stderr += d))
    child.on('error', reject)
    child.on('close', (code) => resolve({ code, stderr, stdout }))
    child.stdin.end(JSON.stringify(event))
  })
}

describe('@neurostrata/kiro-plugin cli-hook contract', () => {
  test('preToolUse exits 2 with stderr reason on unguarded execute_bash', async () => {
    const daemon = await startMockDaemon((rpc) => {
      if (rpc?.params?.name === 'neurostrata_guard_validate') {
        return textRpc({
          verdict: {
            bucket: 'DeterministicReject',
            reasons: ['Claim a task first'],
            constraints: []
          }
        })
      }
      return textRpc({})
    })
    const dir = mkdtempSync(join(tmpdir(), 'ns-kiro-'))
    try {
      const res = await runRunner(
        {
          session_id: 'kiro-1',
          cwd: dir,
          tool_name: 'execute_bash',
          tool_input: { command: 'rm -rf ./tmp' }
        },
        { endpoint: daemon.endpoint, projectDir: dir, hookEvent: 'preToolUse' }
      )
      assert.equal(res.code, 2)
      assert.match(res.stderr, /Claim a task first/)
      const guard = daemon.calls.find(
        (c) => c?.params?.name === 'neurostrata_guard_validate'
      )
      assert.equal(guard.params.arguments.action_type, 'bash')
      assert.equal(guard.params.arguments.is_mutating, true)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('preToolUse classifies read-only execute_bash as non-mutating and allows with exit 0', async () => {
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
    const dir = mkdtempSync(join(tmpdir(), 'ns-kiro-'))
    try {
      const res = await runRunner(
        {
          session_id: 'kiro-2',
          cwd: dir,
          tool_name: 'execute_bash',
          tool_input: { command: 'git status' }
        },
        { endpoint: daemon.endpoint, projectDir: dir, hookEvent: 'preToolUse' }
      )
      assert.equal(res.code, 0)
      const guard = daemon.calls.find(
        (c) => c?.params?.name === 'neurostrata_guard_validate'
      )
      assert.equal(guard.params.arguments.is_mutating, false)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('agentSpawn emits Golden Rules on stdout', async () => {
    const daemon = await startMockDaemon(() => textRpc({ ok: true }))
    const dir = mkdtempSync(join(tmpdir(), 'ns-kiro-'))
    try {
      mkdirSync(join(dir, '.NeuroStrata'), { recursive: true })
      writeFileSync(
        join(dir, '.NeuroStrata', 'active_session.json'),
        JSON.stringify({
          namespace: 'TestNS',
          golden_rules: ['[rule] k1: Kiro Golden Rule']
        })
      )
      const res = await runRunner(
        { session_id: 'kiro-3', cwd: dir },
        { endpoint: daemon.endpoint, projectDir: dir, hookEvent: 'agentSpawn' }
      )
      assert.equal(res.code, 0)
      assert.match(res.stdout, /Kiro Golden Rule/)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('eventName prefers --event CLI arg over NEUROSTRATA_HOOK_EVENT env', async () => {
    const daemon = await startMockDaemon(() => textRpc({ ok: true }))
    const dir = mkdtempSync(join(tmpdir(), 'ns-kiro-'))
    try {
      mkdirSync(join(dir, '.NeuroStrata'), { recursive: true })
      writeFileSync(
        join(dir, '.NeuroStrata', 'active_session.json'),
        JSON.stringify({
          namespace: 'TestNS',
          golden_rules: ['[rule] k1: CLI arg wins']
        })
      )
      const res = await runRunner(
        { session_id: 'kiro-4', cwd: dir },
        {
          endpoint: daemon.endpoint,
          projectDir: dir,
          hookEvent: 'stop',
          hookEventArg: 'agentSpawn'
        }
      )
      assert.equal(res.code, 0)
      assert.match(res.stdout, /CLI arg wins/)
      assert.doesNotMatch(res.stdout, /"decision":"block"/)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })
})
