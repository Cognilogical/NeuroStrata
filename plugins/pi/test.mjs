import test, { describe } from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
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

  test('session_start returns Golden Rules context', async () => {
    const daemon = await startMockDaemon(() => textRpc({ ok: true }))
    const dir = mkdtempSync(join(tmpdir(), 'ns-pi-'))
    try {
      mkdirSync(join(dir, '.NeuroStrata'), { recursive: true })
      writeFileSync(
        join(dir, '.NeuroStrata', 'active_session.json'),
        JSON.stringify({
          namespace: 'TestNS',
          golden_rules: ['[rule] p1: Pi Golden Rule']
        })
      )
      const pi = makeFakePi()
      neurostrataPiExtension(pi, {
        namespace: 'TestNS',
        endpoint: daemon.endpoint
      })
      const res = await pi.handlers.get('session_start')(
        {},
        { cwd: dir, sessionId: 'pi-ses-3' }
      )
      assert.match(res?.additionalContext ?? '', /Pi Golden Rule/)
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
    try {
      const pi = makeFakePi()
      neurostrataPiExtension(pi, {
        namespace: 'TestNS',
        endpoint: daemon.endpoint
      })
      const res = await pi.handlers.get('agent_end')(
        { turn_id: 'turn-1', event_id: 'evt-1' },
        { cwd: dir, sessionId: 'pi-ses-stop-1' }
      )
      assert.equal(res, undefined)
      // Handler should have been invoked as Stop (no throw) and turn boundary ran cleanly.
      // Guard/other daemon calls may occur; the key contract is clean completion.
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })
})
