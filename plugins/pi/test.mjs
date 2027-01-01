import {
  hookRunnerHost,
  trackedRules,
  wholeListHostTests
} from '../../tests/fixtures/golden-rules-daemon.mjs'
import test, { describe } from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync
} from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'
import neurostrataPiExtension from './pi-extension.mjs'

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

/** The event as Pi 1.12.0 passes it: `systemPrompt` has only a getter. */
const piPrompt = () => ({
  prompt: 'go on',
  get systemPrompt() {
    return 'host text'
  }
})

/** `handler` with a daemon that has this Golden Rule. */
function servingRule(id, text, handler) {
  const rules = trackedRules([{ id, text }])
  return (rpc, calls) =>
    rpc?.params?.arguments?.trigger === 'golden_rules'
      ? textRpc(rules.answer(rpc.params.arguments))
      : handler(rpc, calls)
}

function makeFakePi() {
  const handlers = new Map()
  return {
    handlers,
    on(event, fn) {
      handlers.set(event, fn)
    }
  }
}

describe('@neurostrata/pi-plugin native extension contract', () => {
  test('registers session_start, before_agent_start, tool_call, tool_result, agent_end, session_shutdown and blocks unguarded bash', async () => {
    const daemon = await startMockDaemon((rpc) => {
      if (rpc?.params?.name === 'neurostrata_guard_validate') {
        return textRpc({
          verdict: {
            bucket: 'DeterministicReject',
            reasons: ['No active task in Pi'],
            constraints: []
          }
        })
      }
      return textRpc({})
    })
    const dir = mkdtempSync(join(tmpdir(), 'ns-pi-'))
    try {
      const pi = makeFakePi()
      neurostrataPiExtension(pi, {
        namespace: 'TestNS',
        endpoint: daemon.endpoint
      })
      for (const ev of [
        'session_start',
        'before_agent_start',
        'tool_call',
        'tool_result',
        'agent_end',
        'session_shutdown'
      ]) {
        assert.ok(pi.handlers.has(ev), `missing Pi handler ${ev}`)
      }

      const blockResult = await pi.handlers.get('tool_call')(
        { toolName: 'bash', input: { command: 'rm -rf ./tmp' } },
        { cwd: dir, sessionId: 'pi-ses-1' }
      )
      assert.equal(blockResult?.block, true)
      assert.match(blockResult?.reason ?? '', /No active task in Pi/)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('tool_call mutates event.input in place to stamp session_id and worktree on neurostrata_task_claim', async () => {
    const daemon = await startMockDaemon(() => textRpc({}))
    const dir = mkdtempSync(join(tmpdir(), 'ns-pi-'))
    try {
      const pi = makeFakePi()
      neurostrataPiExtension(pi, {
        namespace: 'TestNS',
        endpoint: daemon.endpoint
      })
      const event = {
        toolName: 'neurostrata_task_claim',
        input: { namespace: 'TestNS', id: 'ns-55' }
      }
      const res = await pi.handlers.get('tool_call')(event, {
        cwd: dir,
        sessionId: 'pi-ses-2'
      })
      assert.equal(res, undefined)
      assert.equal(event.input.session_id, 'pi-ses-2')
      assert.equal(typeof event.input.worktree, 'string')
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('the first prompt gets the Golden Rules in systemPrompt and the start text in message', async () => {
    const daemon = await startMockDaemon(
      servingRule('p1', 'Pi Golden Rule', (rpc) =>
        textRpc(
          rpc?.params?.name === 'neurostrata_session_report'
            ? { ok: true, handoffs: [{ task_id: 'ns-7', note: 'Carry on' }] }
            : { ok: true }
        )
      )
    )
    const dir = mkdtempSync(join(tmpdir(), 'ns-pi-'))
    try {
      const pi = makeFakePi()
      neurostrataPiExtension(pi, {
        namespace: 'TestNS',
        endpoint: daemon.endpoint
      })
      const run = (name, event) =>
        pi.handlers.get(name)(event, { cwd: dir, sessionId: 'pi-ses-3' })
      const asked = () =>
        daemon.calls
          .splice(0)
          .map((rpc) => rpc.params?.arguments ?? {})
          .filter(({ trigger }) => trigger === 'golden_rules')
      // Pi reads no reply of session_start.
      assert.equal(await run('session_start', { reason: 'startup' }), undefined)
      assert.deepEqual(asked(), [])
      const first = await run('before_agent_start', piPrompt())
      assert.match(first.systemPrompt, /^host text\n\n[^]*Pi Golden Rule/)
      assert.equal(first.message.customType, 'neurostrata')
      assert.match(first.message.content, /Carry on/)
      assert.deepEqual(Object.keys(first).sort(), ['message', 'systemPrompt'])
      const next = await run('before_agent_start', piPrompt())
      assert.equal(next.systemPrompt, first.systemPrompt)
      assert.doesNotMatch(next.message?.content ?? '', /Carry on/)
      const calls = asked()
      assert.equal(calls.length, 2)
      assert.ok(calls.every(({ stateless }) => stateless))
      assert.equal(
        await run('tool_result', { toolName: 'bash', input: {} }),
        undefined
      )
      await run('agent_end', {})
      assert.deepEqual(asked(), [])
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('agent_end invokes Stop hook and working-set turn boundary cleanly', async () => {
    const daemon = await startMockDaemon((rpc) => {
      if (rpc?.params?.name === 'neurostrata_guard_validate') {
        return textRpc({ verdict: { bucket: 'DeterministicAllow' } })
      }
      return textRpc({ ok: true })
    })
    const dir = mkdtempSync(join(tmpdir(), 'ns-pi-'))
    const errs = []
    const origErr = console.error
    console.error = (...args) => {
      errs.push(args.join(' '))
      return origErr(...args)
    }
    try {
      mkdirSync(join(dir, '.NeuroStrata'), { recursive: true })
      writeFileSync(
        join(dir, '.NeuroStrata', 'active_session.json'),
        JSON.stringify({ namespace: 'TestNS' })
      )
      const pi = makeFakePi()
      neurostrataPiExtension(pi, {
        namespace: 'TestNS',
        endpoint: daemon.endpoint
      })
      const res = await pi.handlers.get('agent_end')(
        {
          turn_id: 'turn-1',
          event_id: 'evt-1',
          transcript: 'TODO: follow up on Pi turn end handling'
        },
        { cwd: dir, sessionId: 'pi-ses-stop-1' }
      )
      assert.equal(res, undefined)

      // (a) handler(Stop) ran -> core onTurnEnd detected deferred-work transcript.
      assert.ok(
        errs.some((l) => l.includes('Task intent detected')),
        `expected Stop/onTurnEnd task-intent stderr, got: ${errs.join('\n')}`
      )

      // (b) runWorkingSetTurnBoundary persisted working set state.
      const raw = JSON.parse(
        readFileSync(join(dir, '.NeuroStrata', 'active_session.json'), 'utf8')
      )
      const ws = raw.working_set ?? raw.sessions?.['pi-ses-stop-1']?.working_set
      assert.ok(ws, 'working set state must exist')
      assert.equal(ws.active_turn_id, 'turn-1')
      assert.ok(
        Array.isArray(ws.recent_event_ids) &&
          ws.recent_event_ids.some(
            (id) => id === 'pi:stop:evt-1' || id === 'pi:stop:turn-1'
          ),
        `recent_event_ids must include pi:stop event id, got ${JSON.stringify(ws?.recent_event_ids)}`
      )
    } finally {
      console.error = origErr
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })
})

wholeListHostTests(
  test,
  ({ root, url, namespace, sessionId }) => {
    const pi = makeFakePi()
    neurostrataPiExtension(pi, { namespace, endpoint: url, bearerToken: 'tok' })
    return async () => {
      const reply = await pi.handlers.get('before_agent_start')(piPrompt(), {
        cwd: root,
        sessionId
      })
      return `${reply?.systemPrompt ?? 'host text'}\n${reply?.message?.content ?? ''}`
    }
  },
  { promptIsTurn: true }
)

const withDaemon = hookRunnerHost({ runner: () => '', event: () => ({}) })
/** Pi's hooks in the project of `withDaemon`. */
const piIn = ({ root }, extension = neurostrataPiExtension) => {
  const pi = makeFakePi()
  const marker = join(root, '.NeuroStrata', 'neurostrata-plugin.json')
  const { endpoint, bearerToken } = JSON.parse(readFileSync(marker, 'utf8'))
  extension(pi, { namespace: 'hook-rules', endpoint, bearerToken })
  return (name, event, sessionId = 'pi-late') =>
    pi.handlers.get(name)(event, { cwd: root, sessionId })
}

test('a start answered late has its handoff note shown once, with the next prompt', () =>
  withDaemon(async (host) => {
    const { state, daemon, sessionFile } = host
    const golden_rules = ['[rule] rule-1: the saved rule']
    writeFileSync(
      sessionFile,
      JSON.stringify({ namespace: 'hook-rules', golden_rules })
    )
    const handoffs = [{ task_id: 't-1', note: 'Carry on' }]
    state.reportReply = { ok: true, handoffs }
    const run = piIn(host)
    await daemon.stop()
    await run('session_start', { reason: 'startup' })
    const asked = await run('before_agent_start', piPrompt())
    assert.doesNotMatch(asked.message?.content ?? '', /Carry on/)
    await daemon.listen()
    await run('tool_call', {
      toolName: 'mcp__neurostrata__neurostrata_get_snapshot',
      input: { namespace: 'hook-rules' }
    })
    const shown = []
    for (let k = 0; k < 2; k++) {
      const reply = await run('before_agent_start', piPrompt())
      shown.push((reply.message?.content ?? '').split('Carry on').length - 1)
    }
    assert.deepEqual(shown, [1, 0])
  }))

test('the extension beside a bundle from before it still shows its text', () =>
  withDaemon(async (host) => {
    const dir = join(host.root, 'old')
    mkdirSync(join(dir, 'dist'), { recursive: true })
    const at = (path) => new URL(path, import.meta.url)
    writeFileSync(join(dir, 'package.json'), '{"type":"module"}')
    copyFileSync(at('./pi-extension.mjs'), join(dir, 'pi-extension.mjs'))
    const real = at('./dist/index.js').href
    writeFileSync(
      join(dir, 'dist', 'index.js'),
      `export * from '${real}'
export { default } from '${real}'
export const workingSetFrameHasContent = undefined
export const lateStartHandoffs = undefined
`
    )
    const old = await import(pathToFileURL(join(dir, 'pi-extension.mjs')).href)
    const run = piIn(host, old.default)
    await run('session_start', {})
    const reply = await run('before_agent_start', piPrompt())
    assert.match(reply.message.content, /NeuroStrata Active Context/)
  }))

test('a start report that hangs holds up one prompt at most, and its note still comes', () =>
  withDaemon(async (host) => {
    const { state, sessionFile } = host
    const golden_rules = ['[rule] rule-1: the saved rule']
    writeFileSync(
      sessionFile,
      JSON.stringify({ namespace: 'hook-rules', golden_rules })
    )
    const handoffs = [{ task_id: 't-1', note: 'Carry on' }]
    state.reportReply = { ok: true, handoffs }
    state.stallReports = true
    const run = piIn(host)
    await run('session_start', { reason: 'startup' })
    await run('before_agent_start', piPrompt())
    const began = performance.now()
    const second = await run('before_agent_start', piPrompt())
    const took = performance.now() - began
    assert.ok(took < 700, `${took} ms`)
    assert.match(second.systemPrompt, /claim a task first/)
    state.stallReports = false
    let shown = ''
    for (let k = 0; k < 4; k++) {
      await new Promise((done) => setTimeout(done, 500))
      const reply = await run('before_agent_start', piPrompt())
      shown += reply.message?.content ?? ''
    }
    assert.equal(shown.split('Carry on').length - 1, 1)
  }))

test('two sessions that start before either prompt each get their own note', () =>
  withDaemon(async (host) => {
    const { state } = host
    const run = piIn(host)
    for (const id of ['a', 'b']) {
      const handoffs = [{ task_id: `t-${id}`, note: `note of ${id}` }]
      state.reportReply = { ok: true, handoffs }
      await run('session_start', { reason: 'startup' }, id)
    }
    state.reportReply = undefined
    const notes = []
    for (const id of ['a', 'b', 'a']) {
      const reply = await run('before_agent_start', piPrompt(), id)
      notes.push((reply.message?.content ?? '').match(/note of \w/g))
    }
    assert.deepEqual(notes, [['note of a'], ['note of b'], null])
  }))

test('tool_call takes a made-up agent_id out of a call to our tools', () =>
  withDaemon(async (host) => {
    const input = { id: 't-1', session_id: 'pi-late', agent_id: 'me' }
    const toolName = 'mcp__neurostrata__neurostrata_task_get'
    await piIn(host)('tool_call', { toolName, input })
    assert.deepEqual(input, { id: 't-1', session_id: 'pi-late' })
  }))
