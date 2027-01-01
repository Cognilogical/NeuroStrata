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
        return textRpc({ verdict: { bucket: 'SandboxPassHighFidelity' } })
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
