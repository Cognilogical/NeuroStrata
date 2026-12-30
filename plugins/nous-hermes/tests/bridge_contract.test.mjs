import { adapterRulesTests } from '../../../tests/fixtures/adapter-rules-tests.mjs'
import { trackedRules } from '../../../tests/fixtures/golden-rules-daemon.mjs'
import test, { describe } from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { runBridge } from '../dist/bridge.mjs'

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

describe('nous-hermes canonical bridge contract', () => {
  test('guard deny from daemon maps to block in strictMode and allow-with-warning when non-strict', async () => {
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
    const dir = mkdtempSync(join(tmpdir(), 'ns-hermes-bridge-'))
    try {
      const strictOut = await runBridge({
        v: 1,
        op: 'before_tool',
        hook: 'pre_tool_call',
        payload: {
          tool_name: 'write',
          tool_input: { path: join(dir, 'a.ts'), content: 'x' },
          namespace: 'TestNS'
        },
        config: { strictMode: true, endpoint: daemon.endpoint },
        projectRoot: dir,
        sessionId: 'hermes-ses-1'
      })
      assert.equal(strictOut.ok, true)
      assert.equal(strictOut.result.decision, 'block')
      assert.match(String(strictOut.result.message), /No active task claimed/)

      const warnOut = await runBridge({
        v: 1,
        op: 'before_tool',
        hook: 'pre_tool_call',
        payload: {
          tool_name: 'write',
          tool_input: { path: join(dir, 'a.ts'), content: 'x' },
          namespace: 'TestNS'
        },
        config: { strictMode: false, endpoint: daemon.endpoint },
        projectRoot: dir,
        sessionId: 'hermes-ses-1'
      })
      assert.equal(warnOut.ok, true)
      assert.equal(warnOut.result.decision, 'allow')
      assert.match(String(warnOut.result.warning), /No active task claimed/)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('neurostrata_task_claim is NEVER deadlocked in strictMode and gets session_id + worktree stamped', async () => {
    const daemon = await startMockDaemon(() => textRpc({}))
    const dir = mkdtempSync(join(tmpdir(), 'ns-hermes-bridge-'))
    try {
      const out = await runBridge({
        v: 1,
        op: 'before_tool',
        hook: 'pre_tool_call',
        payload: {
          tool_name: 'neurostrata_task_claim',
          tool_input: { namespace: 'TestNS', id: 'ns-42' },
          namespace: 'TestNS'
        },
        config: { strictMode: true, endpoint: daemon.endpoint },
        projectRoot: dir,
        sessionId: 'hermes-ses-2'
      })
      assert.equal(out.ok, true)
      assert.equal(out.result.decision, 'allow')
      assert.equal(out.result.modifiedArgs?.session_id, 'hermes-ses-2')
      assert.equal(typeof out.result.modifiedArgs?.worktree, 'string')
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('guard allow from daemon permits mutating write in strictMode', async () => {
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
    const dir = mkdtempSync(join(tmpdir(), 'ns-hermes-bridge-'))
    try {
      const out = await runBridge({
        v: 1,
        op: 'before_tool',
        hook: 'pre_tool_call',
        payload: {
          tool_name: 'write',
          tool_input: { path: join(dir, 'ok.ts'), content: 'ok' },
          namespace: 'TestNS'
        },
        config: { strictMode: true, endpoint: daemon.endpoint },
        projectRoot: dir,
        sessionId: 'hermes-ses-3'
      })
      assert.equal(out.ok, true)
      assert.equal(out.result.decision, 'allow')
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('the first pre_llm_call delivers the Golden Rules and the start text, subagent_start its brief', async () => {
    const golden =
      '### NeuroStrata Task & Graph Context\n- [rule] Never skip tests'
    const daemon = await startMockDaemon(
      servingRule('r1', 'Never skip tests', (rpc) => {
        if (rpc?.params?.name === 'neurostrata_task_list') {
          return textRpc({ tasks: [], golden_rules_prompt: golden })
        }
        if (rpc?.params?.name === 'neurostrata_session_report') {
          return textRpc({
            ok: true,
            handoffs: [{ task_id: 'ns-7', note: 'Carry on' }]
          })
        }
        return textRpc({})
      })
    )
    const dir = mkdtempSync(join(tmpdir(), 'ns-hermes-bridge-'))
    try {
      mkdirSync(join(dir, '.NeuroStrata'), { recursive: true })
      writeFileSync(
        join(dir, '.NeuroStrata', 'active_session.json'),
        JSON.stringify({
          namespace: 'TestNS',
          golden_rules: ['[rule] r1: Never skip tests']
        })
      )
      const startOut = await runBridge({
        v: 1,
        op: 'session_start',
        hook: 'session_start',
        payload: { namespace: 'TestNS' },
        config: { strictMode: true, endpoint: daemon.endpoint },
        projectRoot: dir,
        sessionId: 'hermes-ses-4'
      })
      assert.equal(startOut.ok, true)
      // Hermes ignores this reply; the shim holds its text for pre_llm_call.
      assert.match(String(startOut.result.context), /Carry on/)
      assert.doesNotMatch(startOut.result.context, /Never skip tests/)
      const promptOut = await runBridge({
        v: 1,
        op: 'before_tool',
        hook: 'pre_llm_call',
        payload: {
          namespace: 'TestNS',
          start_context: startOut.result.context
        },
        config: { strictMode: true, endpoint: daemon.endpoint },
        projectRoot: dir,
        sessionId: 'hermes-ses-4'
      })
      assert.match(promptOut.result.context, /Never skip tests/)
      assert.match(promptOut.result.context, /Carry on/)

      const subOut = await runBridge({
        v: 1,
        op: 'before_tool',
        hook: 'subagent_start',
        payload: { namespace: 'TestNS' },
        config: { strictMode: true, endpoint: daemon.endpoint },
        projectRoot: dir,
        sessionId: 'hermes-ses-4'
      })
      assert.equal(subOut.ok, true)
      assert.match(String(subOut.result.context ?? ''), /Never skip tests/)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('invalid protocol version returns structured INVALID_VERSION error', async () => {
    const out = await runBridge({
      v: 99,
      op: 'before_tool',
      hook: 'pre_tool_call',
      payload: {},
      config: {},
      projectRoot: '/tmp/p'
    })
    assert.equal(out.ok, false)
    assert.equal(out.error.code, 'INVALID_VERSION')
  })
})

const HERMES_HOOKS = {
  on_session_start: ['session_start', 'session_start'],
  post_compaction: ['session_end', 'post_compaction'],
  'first pre_llm_call': ['before_tool', 'pre_llm_call'],
  pre_llm_call: ['before_tool', 'pre_llm_call'],
  post_tool_call: ['after_tool', 'post_tool_call'],
  post_llm_call: ['after_tool', 'post_llm_call']
}
adapterRulesTests({
  label: 'hermes',
  runner: () =>
    join(dirname(fileURLToPath(import.meta.url)), '..', 'dist', 'bridge.mjs'),
  event: (name, root) => ({
    v: 1,
    op: HERMES_HOOKS[name][0],
    hook: HERMES_HOOKS[name][1],
    payload: {
      tool_name: 'terminal',
      tool_input: { command: 'npm test' },
      event: { is_first_turn: name.startsWith('first') }
    },
    config: {},
    projectRoot: root,
    sessionId: 'ses-hermes'
  }),
  text: (reply) => reply.result.context ?? '',
  start: 'first pre_llm_call',
  later: ['pre_llm_call'],
  silent: ['on_session_start', 'post_tool_call', 'post_llm_call'],
  limit: 10_000,
  compact: 'post_compaction'
})
