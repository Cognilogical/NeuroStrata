import { adapterRulesTests } from '../../../tests/fixtures/adapter-rules-tests.mjs'
import {
  hookRunnerHost,
  trackedRules
} from '../../../tests/fixtures/golden-rules-daemon.mjs'
import test, { describe } from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync
} from 'node:fs'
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

  test('omitted strictMode defaults to fail-closed block on guard deny', async () => {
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
    const dir = mkdtempSync(join(tmpdir(), 'ns-hermes-bridge-default-strict-'))
    try {
      const out = await runBridge({
        v: 1,
        op: 'before_tool',
        hook: 'pre_tool_call',
        payload: {
          tool_name: 'write',
          tool_input: { path: join(dir, 'a.ts'), content: 'x' },
          namespace: 'TestNS'
        },
        config: { endpoint: daemon.endpoint },
        projectRoot: dir,
        sessionId: 'hermes-ses-default'
      })
      assert.equal(out.ok, true)
      assert.equal(out.result.decision, 'block')
      assert.match(String(out.result.message), /No active task claimed/)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })
})

const HERE = dirname(fileURLToPath(import.meta.url))
/** What the shim sends for each Hermes hook, from its own table. */
const HERMES_HOOKS = Object.fromEntries(
  [
    ...readFileSync(join(HERE, '..', '__init__.py'), 'utf8').matchAll(
      /^ {4}\("(\w+)", "(\w+)", "(\w+)", (?:True|False)\),/gm
    )
  ].map(([, name, op, hook]) => [name, [op, hook]])
)
HERMES_HOOKS['first pre_llm_call'] = HERMES_HOOKS.pre_llm_call
const hermesRules = {
  label: 'hermes',
  runner: () => join(HERE, '..', 'dist', 'bridge.mjs'),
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
  silent: [
    'on_session_start',
    'pre_tool_call',
    'post_tool_call',
    'post_llm_call'
  ],
  reportsAt: 'on_session_start',
  ownTool: {
    payload: {
      tool_name: 'mcp__neurostrata__neurostrata_get_snapshot',
      tool_input: { namespace: 'hook-rules' },
      event: {}
    }
  },
  limit: 10_000,
  compact: 'post_compaction'
}
adapterRulesTests(hermesRules)

const { runner, event, text } = hermesRules
const withHooks = hookRunnerHost({ runner, event })

/** Four rules too long for one prompt, and a claimed task: after an end the
 *  daemon records nothing until the session's next start. */
function claimedWithLongRules(state) {
  state.holdsClaim = true
  state.rules = [1, 2, 3, 4].map((k) => ({
    id: `rule-${k}`,
    text: `long ${k} ${'x'.repeat(4000)}`
  }))
}

test('a resumed session goes on where it was: owed and corrected rules come once', () =>
  withHooks(async ({ state, hook }) => {
    claimedWithLongRules(state)
    await hook('on_session_start')
    let shown = text(await hook('first pre_llm_call'))
    shown += text(await hook('pre_llm_call'))
    await hook('on_session_finalize')
    // Hermes calls no on_session_start for `-c`; the shim marks the prompt.
    const payload = { resumed: true, event: { is_first_turn: false } }
    shown += text(await hook('pre_llm_call', { payload }))
    const { kind, reason } = state.reports.at(-1)
    assert.deepEqual([kind, reason], ['start', 'resume'])
    for (let k = 0; k < 2; k++) shown += text(await hook('pre_llm_call'))
    for (const rule of state.rules)
      assert.equal(shown.split(rule.text).length - 1, 1, rule.id)
    state.rules[2] = { id: 'rule-3', text: `new 3 ${'y'.repeat(4000)}` }
    shown = text(await hook('pre_llm_call')) + text(await hook('pre_llm_call'))
    assert.equal(shown.split(state.rules[2].text).length - 1, 1)
  }))

test('a file that a tool read is in the working set of the next prompt, once', () =>
  withHooks(async ({ hook, sessionFile }) => {
    writeFileSync(
      sessionFile,
      JSON.stringify({
        namespace: 'hook-rules',
        session_id: 'ses-hermes',
        task_id: 'task-1',
        status: 'in_progress'
      })
    )
    await hook('on_session_start')
    await hook('first pre_llm_call')
    const payload = {
      tool_name: 'read_file',
      tool_input: { path: 'src/seen.rs' },
      tool_response: 'ok'
    }
    await hook('post_tool_call', { payload })
    const shown = []
    for (let k = 0; k < 2; k++)
      shown.push(text(await hook('pre_llm_call')).includes('src/seen.rs'))
    assert.deepEqual(shown, [true, false])
  }))

test('without saved rules a start waits for a daemon that is starting', () =>
  withHooks(async ({ daemon, hook }) => {
    await daemon.stop()
    daemon.startIn(1500)
    await hook('on_session_start')
    assert.match(text(await hook('first pre_llm_call')), /claim a task first/)
  }))

test('with saved rules a start waits for nothing', () =>
  withHooks(async ({ daemon, hook, sessionFile }) => {
    const golden_rules = ['[rule] rule-1: the saved rule']
    writeFileSync(
      sessionFile,
      JSON.stringify({ namespace: 'hook-rules', golden_rules })
    )
    await daemon.stop()
    const began = performance.now()
    await hook('on_session_start')
    const took = performance.now() - began
    assert.ok(took < 4000, `${took} ms`)
    assert.match(text(await hook('first pre_llm_call')), /the saved rule/)
  }))

test('with a claimed task, rules too long for one prompt all come with later prompts', () =>
  withHooks(async ({ state, hook }) => {
    claimedWithLongRules(state)
    await hook('on_session_start')
    let shown = ''
    for (let prompt = 0; prompt < 5; prompt++) {
      shown += text(await hook(prompt ? 'pre_llm_call' : 'first pre_llm_call'))
      await hook('post_llm_call')
      // Hermes calls it after every prompt.
      if (HERMES_HOOKS.on_session_end) await hook('on_session_end')
    }
    for (const rule of state.rules)
      assert.equal(shown.split(rule.text).length - 1, 1, rule.id)
    assert.ok(!state.reports.some(({ kind }) => kind === 'end'))
    await hook('on_session_finalize')
    assert.equal(state.reports.at(-1).kind, 'end')
  }))

test('notes too long for a prompt are named, below the rules and within the limit', () =>
  withHooks(async ({ state, hook }) => {
    state.reportReply = {
      ok: true,
      handoffs: Array.from({ length: 20 }, (_, k) => ({
        task_id: `t-${k}`,
        note: 'n'.repeat(600)
      }))
    }
    const start_context = text(await hook('on_session_start'))
    const payload = { start_context, event: { is_first_turn: true } }
    const shown = text(await hook('first pre_llm_call', { payload }))
    assert.ok(shown.length <= 10_000, `${shown.length} characters`)
    assert.match(shown, /claim a task first[^]*t-0, .*t-19[^]*Active Context/)
  }))
