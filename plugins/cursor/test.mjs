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

/** `handler` with a daemon that has this Golden Rule. */
function servingRule(id, text, handler) {
  const rules = trackedRules([{ id, text }])
  return (rpc, calls) =>
    rpc?.params?.arguments?.trigger === 'golden_rules'
      ? textRpc(rules.answer(rpc.params.arguments))
      : handler(rpc, calls)
}

function runRunner(event, { endpoint, projectDir }) {
  return new Promise((resolve, reject) => {
    const runnerDir = join(projectDir, '.NeuroStrata', 'plugins', 'cursor')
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
      JSON.stringify({ id: 'neurostrata-cursor', namespace: 'TestNS' })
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
      resolve({
        code,
        stderr,
        stdout,
        json: stdout.trim() ? JSON.parse(stdout) : null
      })
    })
    child.stdin.end(JSON.stringify(event))
  })
}

describe('@neurostrata/cursor-plugin cli-hook contract', () => {
  test('preToolUse denies unguarded Edit with Cursor permission: deny + agent_message', async () => {
    const daemon = await startMockDaemon((rpc) => {
      if (rpc?.params?.name === 'neurostrata_guard_validate') {
        return textRpc({
          verdict: {
            bucket: 'DeterministicReject',
            reasons: ['No active task claimed'],
            constraints: []
          }
        })
      }
      return textRpc({})
    })
    const dir = mkdtempSync(join(tmpdir(), 'ns-cursor-'))
    try {
      const res = await runRunner(
        {
          hook_event_name: 'preToolUse',
          session_id: 'cur-1',
          cwd: dir,
          tool_name: 'Edit',
          tool_input: { file_path: join(dir, 'a.ts'), content: 'x' }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(res.code, 0)
      assert.equal(res.json.permission, 'deny')
      assert.match(res.json.agent_message, /No active task claimed/)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('preToolUse stamps session_id and worktree via updated_input on neurostrata_task_claim', async () => {
    const daemon = await startMockDaemon(() => textRpc({}))
    const dir = mkdtempSync(join(tmpdir(), 'ns-cursor-'))
    try {
      const res = await runRunner(
        {
          hook_event_name: 'preToolUse',
          session_id: 'cur-2',
          cwd: dir,
          tool_name: 'mcp__neurostrata__neurostrata_task_claim',
          tool_input: { namespace: 'TestNS', id: 'ns-7' }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(res.code, 0)
      assert.equal(res.json.permission, 'allow')
      assert.equal(res.json.updated_input?.session_id, 'cur-2')
      assert.equal(typeof res.json.updated_input?.worktree, 'string')
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('sessionStart returns additional_context with Golden Rules', async () => {
    const daemon = await startMockDaemon(
      servingRule('c1', 'Claim before editing', () => textRpc({ ok: true }))
    )
    const dir = mkdtempSync(join(tmpdir(), 'ns-cursor-'))
    try {
      mkdirSync(join(dir, '.NeuroStrata'), { recursive: true })
      writeFileSync(
        join(dir, '.NeuroStrata', 'active_session.json'),
        JSON.stringify({
          namespace: 'TestNS',
          golden_rules: ['[rule] c1: Claim before editing']
        })
      )
      const res = await runRunner(
        { hook_event_name: 'sessionStart', session_id: 'cur-3', cwd: dir },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(res.code, 0)
      assert.match(res.json.additional_context ?? '', /Claim before editing/)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('beforeReadFile fails closed with permission deny on runner error', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'ns-cursor-'))
    try {
      const runnerDir = join(dir, '.NeuroStrata', 'plugins', 'cursor')
      mkdirSync(join(runnerDir, 'dist'), { recursive: true })
      writeFileSync(
        join(runnerDir, 'dist', 'index.js'),
        [
          'export function initialize(){ throw new Error("boom"); }',
          'export function readHarnessConfig(){ return {}; }',
          'export function resolveHookProjectDir(){ return process.cwd(); }',
          'export function usableNamespace(v){ return v; }',
          'export function isSubagentEvent(){ return false; }',
          'export default function(){}'
        ].join('\n')
      )
      copyFileSync(join(HERE, 'cli-hook.mjs'), join(runnerDir, 'cli-hook.mjs'))
      writeFileSync(
        join(runnerDir, 'package.json'),
        JSON.stringify({ type: 'module' })
      )
      writeFileSync(
        join(runnerDir, 'neurostrata.json'),
        JSON.stringify({ id: 'neurostrata-cursor', namespace: 'TestNS' })
      )
      const res = await new Promise((resolve, reject) => {
        const child = spawn(
          process.execPath,
          [join(runnerDir, 'cli-hook.mjs')],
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
          resolve({
            code,
            stderr,
            stdout,
            json: stdout.trim() ? JSON.parse(stdout) : null
          })
        })
        child.stdin.end(
          JSON.stringify({
            hook_event_name: 'beforeReadFile',
            session_id: 'cur-read-1',
            cwd: dir,
            tool_name: 'Read',
            tool_input: { file_path: join(dir, 'README.md') }
          })
        )
      })
      assert.equal(res.code, 0)
      assert.equal(res.json.permission, 'deny')
      assert.match(res.json.agent_message, /NeuroStrata hook runner failed/)
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })
})

adapterRulesTests({
  label: 'cursor',
  runner: () => join(HERE, 'cli-hook.mjs'),
  // Only the session hooks have a session_id.
  event: (hook_event_name) => ({
    hook_event_name,
    conversation_id: 'ses-cursor',
    ...(/^session/.test(hook_event_name) ? { session_id: 'ses-cursor' } : {}),
    prompt: 'go on',
    command: 'npm test',
    file_path: 'a.txt',
    tool_name: 'Shell',
    tool_input: { command: 'npm test' }
  }),
  text: (reply) => reply.additional_context ?? '',
  start: 'sessionStart',
  startIsTracked: false,
  later: ['postToolUse'],
  silent: ['beforeSubmitPrompt', 'afterShellExecution', 'afterFileEdit'],
  compact: 'preCompact'
})
