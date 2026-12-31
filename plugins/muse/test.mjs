import {
  hookRunnerHost,
  trackedRules
} from '../../tests/fixtures/golden-rules-daemon.mjs'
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
    const runnerDir = join(projectDir, '.NeuroStrata', 'plugins', 'muse')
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
      JSON.stringify({ id: 'neurostrata-muse', namespace: 'TestNS' })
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

describe('@neurostrata/muse-plugin cli-hook contract', () => {
  test('PreToolUse denies unguarded Bash with Claude-compatible hookSpecificOutput', async () => {
    const daemon = await startMockDaemon((rpc) => {
      if (rpc?.params?.name === 'neurostrata_guard_validate') {
        return textRpc({
          verdict: {
            bucket: 'DeterministicReject',
            reasons: ['No active task in Muse'],
            constraints: []
          }
        })
      }
      return textRpc({})
    })
    const dir = mkdtempSync(join(tmpdir(), 'ns-muse-'))
    try {
      const res = await runRunner(
        {
          hook_event_name: 'PreToolUse',
          session_id: 'muse-1',
          cwd: dir,
          tool_name: 'Bash',
          tool_input: { command: 'rm -rf ./out' }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(res.code, 0)
      assert.equal(res.json.hookSpecificOutput?.permissionDecision, 'deny')
      assert.match(
        res.json.hookSpecificOutput?.permissionDecisionReason ?? '',
        /No active task in Muse/
      )
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('SessionStart injects Golden Rules into hookSpecificOutput.additionalContext', async () => {
    const daemon = await startMockDaemon(
      servingRule('m1', 'Muse Golden Rule', () => textRpc({ ok: true }))
    )
    const dir = mkdtempSync(join(tmpdir(), 'ns-muse-'))
    try {
      mkdirSync(join(dir, '.NeuroStrata'), { recursive: true })
      writeFileSync(
        join(dir, '.NeuroStrata', 'active_session.json'),
        JSON.stringify({
          namespace: 'TestNS',
          golden_rules: ['[rule] m1: Muse Golden Rule']
        })
      )
      const res = await runRunner(
        { hook_event_name: 'SessionStart', session_id: 'muse-2', cwd: dir },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(res.code, 0)
      assert.match(
        res.json.hookSpecificOutput?.additionalContext ?? '',
        /Muse Golden Rule/
      )
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })
})

const parse = (stdout) => ({ ...JSON.parse(stdout), stdout })
const museRules = {
  label: 'muse',
  runner: () => join(HERE, 'cli-hook.mjs'),
  event: (hook_event_name) => ({
    hook_event_name,
    session_id: 'ses-muse',
    source: 'startup',
    tool_name: 'Bash',
    tool_input: { command: 'npm test' },
    tool_response: 'ok'
  }),
  text: (reply) => reply.hookSpecificOutput?.additionalContext ?? '',
  start: 'SessionStart',
  later: ['PostToolUse'],
  silent: ['PreToolUse', 'Stop'],
  launch: 'SubagentStart',
  ownTool: {
    tool_name: 'mcp__neurostrata__neurostrata_get_snapshot',
    tool_input: { namespace: 'hook-rules' }
  },
  parse,
  limit: 16_384,
  measure: ({ stdout }) => Buffer.byteLength(stdout),
  compact: 'PreCompact'
}
adapterRulesTests(museRules)

const { runner, event, text } = museRules
const withHooks = hookRunnerHost({ runner, event, parse })
const shows = (reply) => text(reply).split('claim a task first').length - 1

test('a resume brings every rule again, for its text replaces the old start', () =>
  withHooks(async ({ hook }) => {
    assert.equal(shows(await hook('SessionStart')), 1)
    assert.equal(shows(await hook('SessionStart', { source: 'resume' })), 1)
    assert.equal(shows(await hook('PostToolUse')), 0)
  }))

test("a subagent's own ids keep its rules apart, and goal-reminder gets nothing", () =>
  withHooks(async ({ state, hook }) => {
    const helper = { subagent_id: 'goal-reminder', child_session_id: 'child-1' }
    const reply = await hook('SubagentStart', helper)
    assert.equal(reply.stdout, '{}')
    assert.deepEqual(state.calls, [])
    assert.equal(shows(await hook('SessionStart')), 1)
    for (const child_session_id of ['child-2', 'child-3']) {
      const agent = { subagent_id: 'worker', child_session_id }
      assert.equal(shows(await hook('SubagentStart', agent)), 1)
    }
    assert.equal(shows(await hook('PostToolUse')), 0)
  }))

test('a corrected rule reaches each of two subagents of one kind', () =>
  withHooks(async ({ state, hook }) => {
    const agents = ['child-2', 'child-3'].map((child_session_id) => ({
      subagent_id: 'worker',
      child_session_id
    }))
    for (const agent of agents) await hook('SubagentStart', agent)
    state.rules = [{ id: 'rule-1', text: 'claim a task first, corrected' }]
    for (const agent of agents)
      assert.equal(shows(await hook('PostToolUse', agent)), 1)
  }))

test('a start with twenty long notes stays within 16,384 bytes', () =>
  withHooks(async ({ state, hook }) => {
    state.reportReply = {
      ok: true,
      handoffs: Array.from({ length: 20 }, (_, k) => ({
        task_id: `t-${k}`,
        note: '\u00e9"'.repeat(500)
      }))
    }
    const reply = await hook('SessionStart')
    assert.equal(shows(reply), 1)
    assert.match(text(reply), /t-0, .*t-19/)
    assert.ok(museRules.measure(reply) <= 16_384)
  }))

test('a launch brief too long for the hook has the rules first and names what is left out', () =>
  withHooks(async ({ state, hook }) => {
    const agent = { subagent_id: 'worker', child_session_id: 'child-2' }
    const row = (k) =>
      `  - [rule] \`row-${k}\` (src/a.rs): ${'\u00e9"'.repeat(150)}`
    const rows = Array.from({ length: 40 }, (_, k) => row(k))
    const golden = '  - [GOLDEN rule] `rule-1`: claim a task first'
    const head = '### NeuroStrata Task\n- Namespace: `n` | Task ID: `t-1`'
    const brief = (lines) => [head, golden, ...lines, '- Last line'].join('\n')
    state.listing = { tasks: [], golden_rules_prompt: brief(rows) }
    const reply = await hook('SubagentStart', agent)
    const size = museRules.measure(reply)
    assert.ok(size <= 16_384 && size > 15_000, `${size} bytes`)
    const shown = text(reply)
    assert.equal(shows(reply), 1)
    assert.ok(shown.indexOf('claim a task first') < shown.indexOf(head))
    assert.match(shown, /- Last line/)
    const whole = rows.filter((each) => shown.includes(each))
    assert.ok(whole.length > 5)
    for (const [k] of rows.entries())
      assert.match(shown, new RegExp(`\\brow-${k}\\b`))
    // One that fits stays as it is.
    state.listing = { tasks: [], golden_rules_prompt: brief(rows.slice(0, 3)) }
    const next = { subagent_id: 'worker', child_session_id: 'child-3' }
    const short = text(await hook('SubagentStart', next))
    assert.equal(short, brief(rows.slice(0, 3)))
    // Without an answer to the rules call, the rules of the brief stay.
    state.listing = { tasks: [], golden_rules_prompt: brief(rows) }
    state.answer = () => ({ ok: false, trigger: 'golden_rules' })
    const last = { subagent_id: 'worker', child_session_id: 'child-4' }
    assert.match(text(await hook('SubagentStart', last)), /`rule-1`: claim a/)
  }))

test('the limit counts bytes: a rule of two-byte letters over it is named, not sent', () =>
  withHooks(async ({ state, hook }) => {
    state.rules.push({ id: 'wide', text: '\u00e9'.repeat(9000) })
    for (const name of ['SessionStart', 'PostToolUse']) {
      const reply = await hook(name)
      assert.ok(museRules.measure(reply) <= 16_384)
      assert.match(text(reply), /Not Shown\][^\n]*wide/)
    }
  }))
