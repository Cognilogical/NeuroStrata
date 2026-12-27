import http from 'node:http'
import {
  sessionReportCall,
  sessionReportReply
} from '../../tests/fixtures/hook-runner-daemon.mjs'
import plugin, { resetClientForTesting } from './dist/index.js'

export function resetModuleState() {
  resetClientForTesting()
}

export async function settle(reports, count) {
  for (let i = 0; i < 100 && reports.length < count; i++)
    await new Promise((r) => setTimeout(r, 20))
}

/** A daemon that answers each start with the note current at that time: a
 *  compaction writes a new one, as the real daemon does. */
export async function handoffDaemon({ delay = 0, state = { delay } } = {}) {
  const reports = []
  let note = 'handoff (end): BEFORE'
  let compactions = 0
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (c) => (body += c))
    req.on('end', async () => {
      const call = sessionReportCall(body)
      const report = call?.report
      let named
      if (report && state.refuses?.(report)) {
        res.writeHead(503)
        res.end()
        return
      }
      if (report) {
        reports.push(report)
        if (state.hang) return
        named = note
        await state.holds?.(report)
        if (state.delay) await new Promise((r) => setTimeout(r, state.delay))
        if (report.kind === 'compact')
          note = `handoff (compact): AFTER ${++compactions}`
      }
      const handoffs =
        report?.kind === 'start' ? [{ task_id: 'task-h', note: named }] : []
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(
        JSON.stringify(
          call
            ? sessionReportReply(call.id, {
                ok: true,
                did: [],
                skipped: null,
                handoffs
              })
            : { jsonrpc: '2.0', id: 1, result: { tools: [] } }
        )
      )
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  return {
    reports,
    endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
    close: () => {
      server.closeAllConnections?.()
      server.close()
    }
  }
}

/** An open event stream a test feeds, and a session's context as the model
 *  gets it. */
export async function openStreamSession(daemon, root, session = {}) {
  const sessionHooks = new Map()
  const queue = []
  let wake = () => {}
  let closed = false
  await plugin.setup({
    directory: root,
    session: { hook: (name, fn) => sessionHooks.set(name, fn), ...session },
    tool: { hook() {} },
    config: {
      endpoint: daemon.endpoint,
      namespace: 'LifecycleNs',
      bearerToken: 't'
    },
    event: {
      subscribe: () => ({
        async *[Symbol.asyncIterator]() {
          while (!closed) {
            while (queue.length) yield queue.shift()
            await new Promise((r) => (wake = r))
          }
        }
      })
    }
  })
  return {
    send: (type, data) => {
      queue.push({
        type,
        data: { location: { directory: root }, ...data }
      })
      wake()
    },
    compacting: (sessionID) => sessionHooks.get('compaction')({ sessionID }),
    context: async (sessionID) => {
      const event = { sessionID, system: [], messages: [] }
      await sessionHooks.get('context')(event)
      return JSON.stringify(event.system)
    },
    // The plugin notes the stream's end a moment later; a test that did not
    // wait would hand that to the next one.
    close: async () => {
      closed = true
      wake()
      await new Promise((r) => setTimeout(r, 50))
    }
  }
}
