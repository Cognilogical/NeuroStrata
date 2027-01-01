import { describe, it, mock } from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import {
  readFileSync,
  mkdirSync,
  writeFileSync,
  rmSync,
  mkdtempSync
} from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import fsModule from 'node:fs'
import { syncBuiltinESMExports } from 'node:module'
import {
  NeuroStrataMCPClient as LifecycleClient,
  deferHookReplyConfirmation,
  queuePendingSessionEvent,
  sessionEventAuthBinding,
  SESSION_EVENT_PENDING_MAX,
  SESSION_EVENT_PENDING_TTL_MS,
  SESSION_EVENT_START_PENDING_TTL_MS
} from './dist/index.js'
import {
  sessionReportCall,
  sessionReportReply
} from '../../tests/fixtures/hook-runner-daemon.mjs'

describe('pending lifecycle reports stay until the daemon takes them', () => {
  /** Records each report; `state.status` answers it ('hang' never does). */
  function daemon(status = 200) {
    const reports = []
    const state = { status }
    const server = http.createServer((req, res) => {
      let text = ''
      req.on('data', (c) => (text += c))
      req.on('end', () => {
        const call = sessionReportCall(text)
        if (!call) {
          res.writeHead(503)
          res.end()
          return
        }
        if (state.body !== undefined) {
          // Headers arrive; the body stalls, is cut off, or is no JSON.
          res.writeHead(200, { 'Content-Type': 'application/json' })
          res.write(state.body)
          if (state.then === 'cut') setTimeout(() => res.destroy(), 50)
          if (state.then === 'end') res.end()
          return
        }
        if (state.status === 'hang' || state.hanging === call.report.session_id)
          return
        reports.push(call.report)
        const reply = {
          handoffs: state.handoffs,
          ok: state.status === 200,
          did: [],
          skipped: null,
          ...(state.failing === call.report.session_id
            ? { ok: false, error: 'busy' }
            : {})
        }
        const answer = () => {
          res.writeHead(state.status, { 'Content-Type': 'application/json' })
          res.end(
            JSON.stringify(
              state.status === 200 ? sessionReportReply(call.id, reply) : reply
            )
          )
        }
        if (state.takesMs) setTimeout(answer, state.takesMs)
        else answer()
      })
    })
    return new Promise((done) =>
      server.listen(0, '127.0.0.1', () =>
        done({
          reports,
          state,
          endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
          close() {
            server.closeAllConnections?.()
            server.close()
          }
        })
      )
    )
  }

  function folder() {
    const root = mkdtempSync(join(tmpdir(), 'ns-pending-'))
    mkdirSync(join(root, '.git'))
    mkdirSync(join(root, '.NeuroStrata'))
    return root
  }

  const pendingOf = (root) =>
    JSON.parse(
      readFileSync(join(root, '.NeuroStrata', 'active_session.json'), 'utf8')
    ).pending_events ?? []

  const report = (kind, session) => ({
    namespace: 'LifecycleNs',
    session_id: session,
    folder: '/repo',
    kind
  })

  it('a report in flight stays in the file, so a killed runner loses nothing', async () => {
    const d = await daemon('hang')
    const root = folder()
    try {
      queuePendingSessionEvent(root, report('end', 'ses-a'))
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      const flushing = client.flushSessionEvents(root)
      await new Promise((r) => setTimeout(r, 200))
      assert.equal(pendingOf(root).length, 1, 'still on disk while posting')
      assert.equal(await flushing, false)
      const [kept] = pendingOf(root)
      assert.equal(kept.body.kind, 'end')
      assert.equal(typeof kept.id, 'string')
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('saves an end report before posting so a killed hook leaves it for the next start (neurostrata-a6q2)', async () => {
    const reports = []
    const state = { mode: 'hang-once' }
    const server = http.createServer((req, res) => {
      let text = ''
      req.on('data', (c) => (text += c))
      req.on('end', () => {
        const call = sessionReportCall(text)
        if (!call) {
          res.writeHead(503)
          res.end()
          return
        }
        if (state.mode === 'hang-once') {
          state.mode = 'ok'
          return // never answer: simulates a hook killed mid-request
        }
        reports.push(call.report)
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(
          JSON.stringify(
            sessionReportReply(call.id, { ok: true, did: [], skipped: null })
          )
        )
      })
    })
    await new Promise((done) => server.listen(0, '127.0.0.1', done))
    const endpoint = `http://127.0.0.1:${server.address().port}/mcp`
    const root = folder()
    try {
      const client = new LifecycleClient({
        endpoint,
        token: null,
        timeoutMs: 5000
      })
      const sending = client.sendSessionEvent(report('end', 'ses-a'), root)
      // The POST is in flight (server accepted and never answers).
      await new Promise((r) => setTimeout(r, 200))
      const pending = pendingOf(root)
      assert.equal(pending.length, 1, 'end report is saved before the answer')
      assert.equal(pending[0].body.kind, 'end')
      assert.equal(pending[0].body.session_id, 'ses-a')
      assert.equal(typeof pending[0].id, 'string')
      // The in-flight request times out; the queued entry stays.
      const result = await sending
      assert.deepEqual(result, { ok: false, status: 0 })
      assert.equal(
        pendingOf(root).length,
        1,
        'killed hook leaves the report queued'
      )

      // Next start flushes the pending end first (issue #767 acceptance).
      const next = new LifecycleClient({
        endpoint,
        token: null,
        timeoutMs: 5000
      })
      const started = await next.sendSessionEvent(
        report('start', 'ses-b'),
        root
      )
      assert.equal(started.ok, true)
      assert.deepEqual(
        reports.map((r) => [r.kind, r.session_id]),
        [
          ['end', 'ses-a'],
          ['start', 'ses-b']
        ]
      )
      assert.deepEqual(pendingOf(root), [])
    } finally {
      server.closeAllConnections?.()
      server.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('removes the queued end report after a successful answer (neurostrata-a6q2)', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      const result = await client.sendSessionEvent(report('end', 'ses-a'), root)
      assert.deepEqual(result, { ok: true, status: 200 })
      assert.deepEqual(
        d.reports.map((r) => [r.kind, r.session_id]),
        [['end', 'ses-a']]
      )
      assert.deepEqual(pendingOf(root), [])
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('drops the queued entry on a non-retriable 404 answer (neurostrata-a6q2)', async () => {
    const d = await daemon(404)
    const root = folder()
    try {
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      const result = await client.sendSessionEvent(report('end', 'ses-a'), root)
      assert.deepEqual(result, { ok: false, status: 404 })
      assert.equal(d.reports.length, 1)
      assert.equal(d.reports[0].kind, 'end')
      assert.equal(d.reports[0].session_id, 'ses-a')
      assert.equal(typeof d.reports[0].occurred_at, 'string')
      assert.deepEqual(pendingOf(root), [])
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a new report does not evict a queued report when the daemon is back (neurostrata-a6q2)', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      const now = Date.now()
      for (let i = 0; i < 10; i++)
        queuePendingSessionEvent(
          root,
          report('end', `ses-${i}`),
          now - 1000 + i
        )
      assert.equal(pendingOf(root).length, 10)
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      const result = await client.sendSessionEvent(
        report('end', 'ses-new'),
        root
      )
      assert.deepEqual(result, { ok: true, status: 200 })
      assert.deepEqual(
        d.reports.map((r) => r.session_id),
        [...Array.from({ length: 10 }, (_, i) => `ses-${i}`), 'ses-new']
      )
      assert.deepEqual(pendingOf(root), [])
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a full queue of reports bound to another token is not evicted by a new report (neurostrata-a6q2)', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      const binding = sessionEventAuthBinding(d.endpoint, 'token-a')
      const now = Date.now()
      for (let i = 0; i < 10; i++)
        queuePendingSessionEvent(
          root,
          report('end', `ses-${i}`),
          now - 1000 + i,
          undefined,
          binding
        )
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: 'token-b',
        timeoutMs: 5000
      })
      const result = await client.sendSessionEvent(
        report('end', 'ses-new'),
        root
      )
      assert.deepEqual(result, { ok: true, status: 200 })
      assert.deepEqual(
        d.reports.map((r) => r.session_id),
        ['ses-new']
      )
      assert.deepEqual(
        pendingOf(root).map((e) => e.body.session_id),
        Array.from({ length: 10 }, (_, i) => `ses-${i}`),
        'reports the active token cannot flush stay queued'
      )
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a report sent under an id another binding queued leaves that report queued', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      queuePendingSessionEvent(
        root,
        { ...report('end', 'ses-a'), event_id: 'evt-1' },
        Date.now() - 1000,
        undefined,
        sessionEventAuthBinding(d.endpoint, 'token-a')
      )
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: 'token-b',
        timeoutMs: 5000
      })
      const result = await client.sendSessionEvent(
        { ...report('end', 'ses-b'), event_id: 'evt-1' },
        root
      )
      assert.deepEqual(result, { ok: true, status: 200 })
      assert.deepEqual(
        d.reports.map((r) => r.session_id),
        ['ses-b']
      )
      assert.deepEqual(
        pendingOf(root).map((e) => [e.id, e.body.session_id]),
        [['evt-1', 'ses-a']],
        "B's queueing and drop under the same id keep A's unsent report"
      )
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a drop after a non-retriable answer does not prune foreign-bound reports (neurostrata-a6q2)', async () => {
    const d = await daemon(404)
    const root = folder()
    try {
      const now = Date.now()
      const names = []
      for (let i = 0; i < 10; i++) {
        names.push(`a-${i}`)
        queuePendingSessionEvent(
          root,
          report('end', `a-${i}`),
          now - 2000 + i,
          undefined,
          sessionEventAuthBinding(d.endpoint, 'token-a')
        )
      }
      for (let i = 0; i < 3; i++) {
        const token = `token-${'bcd'[i]}`
        const id = `${token}-report`
        names.push(id)
        queuePendingSessionEvent(
          root,
          report('end', id),
          now - 1000 + i,
          undefined,
          sessionEventAuthBinding(d.endpoint, token)
        )
      }
      assert.equal(pendingOf(root).length, 13)
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: 'token-e',
        timeoutMs: 5000
      })
      const result = await client.sendSessionEvent(
        report('end', 'ses-new'),
        root
      )
      assert.deepEqual(result, { ok: false, status: 404 })
      assert.deepEqual(
        d.reports.map((r) => r.session_id),
        ['ses-new']
      )
      assert.deepEqual(
        pendingOf(root).map((e) => e.body.session_id),
        names,
        'a drop never prunes reports bound to another token'
      )
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a report is persisted before posting even when the queue is full of foreign-bound entries (neurostrata-a6q2)', async () => {
    const d = await daemon('hang')
    const root = folder()
    try {
      const binding = sessionEventAuthBinding(d.endpoint, 'token-a')
      const now = Date.now()
      for (let i = 0; i < 10; i++)
        queuePendingSessionEvent(
          root,
          report('end', `ses-${i}`),
          now - 1000 + i,
          undefined,
          binding
        )
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: 'token-b',
        timeoutMs: 5000
      })
      const sending = client.sendSessionEvent(report('end', 'ses-new'), root)
      await new Promise((r) => setTimeout(r, 200))
      const pending = pendingOf(root)
      assert.equal(pending.length, 11, 'new report persisted over the cap')
      assert.ok(
        pending.some((e) => e.body.session_id === 'ses-new'),
        'new report is on disk while posting'
      )
      assert.deepEqual(
        pending
          .filter((e) => e.body.session_id !== 'ses-new')
          .map((e) => e.body.session_id),
        Array.from({ length: 10 }, (_, i) => `ses-${i}`),
        'reports the active token cannot flush stay queued'
      )
      assert.deepEqual(await sending, { ok: false, status: 0 })
      const after = pendingOf(root)
      assert.ok(
        after.some((e) => e.body.session_id === 'ses-new'),
        'timed-out report stays queued for the next start'
      )
      assert.equal(after.length, 11)
      // A second report while the daemon is away keeps both own reports
      // queued; it never evicts a foreign-bound or earlier own report.
      const second = await client.sendSessionEvent(
        report('end', 'ses-new2'),
        root
      )
      assert.deepEqual(second, { ok: false, status: 0 })
      const capped = pendingOf(root)
      assert.equal(
        capped.length,
        12,
        'both own reports are kept alongside foreign-bound ones'
      )
      assert.deepEqual(
        capped
          .filter((e) => /^ses-\d+$/.test(e.body.session_id))
          .map((e) => e.body.session_id),
        Array.from({ length: 10 }, (_, i) => `ses-${i}`),
        'foreign-bound reports stay queued'
      )
      assert.deepEqual(
        capped
          .filter(
            (e) =>
              e.body.session_id === 'ses-new' ||
              e.body.session_id === 'ses-new2'
          )
          .map((e) => e.body.session_id),
        ['ses-new', 'ses-new2'],
        'neither deliverable own report is evicted'
      )
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a flush delivers the active client own report past the cap (neurostrata-a6q2)', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      const now = Date.now()
      queuePendingSessionEvent(
        root,
        report('end', 'own-oldest'),
        now - 3000,
        undefined,
        sessionEventAuthBinding(d.endpoint, 'token-own')
      )
      for (let i = 0; i < 11; i++) {
        queuePendingSessionEvent(
          root,
          report('end', `foreign-${i}`),
          now - 2000 + i,
          undefined,
          sessionEventAuthBinding(d.endpoint, `token-foreign-${i}`)
        )
      }
      assert.equal(pendingOf(root).length, 12)
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: 'token-own',
        timeoutMs: 5000
      })
      assert.equal(await client.flushSessionEvents(root), true)
      assert.deepEqual(
        d.reports.map((r) => r.session_id),
        ['own-oldest']
      )
      assert.equal(
        pendingOf(root).length,
        11,
        'foreign-bound reports stay queued'
      )
      assert.ok(
        pendingOf(root).every((e) => e.body.session_id.startsWith('foreign-')),
        'the own report was delivered and removed'
      )
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('enqueueing own reports keeps them when foreign-bound reports exceed the cap (neurostrata-a6q2)', () => {
    const root = folder()
    try {
      const endpoint = 'http://127.0.0.1:1/mcp'
      const now = Date.now()
      for (let i = 0; i < 12; i++) {
        queuePendingSessionEvent(
          root,
          report('end', `foreign-${i}`),
          now - 3000 + i,
          undefined,
          sessionEventAuthBinding(endpoint, `token-foreign-${i}`)
        )
      }
      const own = sessionEventAuthBinding(endpoint, 'token-own')
      queuePendingSessionEvent(
        root,
        report('end', 'own-1'),
        now - 1000,
        undefined,
        own
      )
      queuePendingSessionEvent(
        root,
        report('end', 'own-2'),
        now - 500,
        undefined,
        own
      )
      const pending = pendingOf(root)
      assert.equal(pending.length, 14)
      assert.deepEqual(
        pending
          .filter((e) => e.body.session_id.startsWith('own-'))
          .map((e) => e.body.session_id),
        ['own-1', 'own-2'],
        'both deliverable own reports are kept'
      )
      assert.equal(
        pending.filter((e) => e.body.session_id.startsWith('foreign-')).length,
        12,
        'foreign-bound reports stay queued'
      )
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a future-dated queued report does not let a new report be evicted (neurostrata-a6q2)', async () => {
    const d = await daemon('hang')
    const root = folder()
    try {
      const foreign = sessionEventAuthBinding(d.endpoint, 'token-a')
      const own = sessionEventAuthBinding(d.endpoint, 'token-b')
      const now = Date.now()
      for (let i = 0; i < 9; i++)
        queuePendingSessionEvent(
          root,
          report('end', `foreign-${i}`),
          now - 1000 + i,
          undefined,
          foreign
        )
      queuePendingSessionEvent(
        root,
        report('end', 'foreign-future'),
        now + 30000,
        undefined,
        foreign
      )
      queuePendingSessionEvent(
        root,
        report('end', 'own-old'),
        now - 500,
        undefined,
        own
      )
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: 'token-b',
        timeoutMs: 300
      })
      const result = await client.sendSessionEvent(
        report('end', 'ses-new'),
        root
      )
      assert.deepEqual(result, { ok: false, status: 0 })
      const pending = pendingOf(root)
      assert.ok(
        pending.some((e) => e.body.session_id === 'ses-new'),
        'the new report stays persisted despite the future-dated entry'
      )
      assert.equal(
        pending.filter((e) => e.body.session_id.startsWith('foreign-')).length,
        10,
        'foreign-bound reports stay queued'
      )
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('reports go out oldest first and each leaves the file once taken', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      const now = Date.now()
      // Appended out of order, as a re-queue after a concurrent report was.
      queuePendingSessionEvent(root, report('compact', 'ses-b'), now - 1000)
      queuePendingSessionEvent(root, report('end', 'ses-a'), now - 2000)
      const ids = pendingOf(root).map((e) => e.id)
      assert.equal(new Set(ids).size, 2, `distinct ids: ${ids}`)
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      assert.equal(await client.flushSessionEvents(root), true)
      assert.deepEqual(
        d.reports.map((r) => r.kind),
        ['end', 'compact']
      )
      assert.deepEqual(pendingOf(root), [])
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('at the cap, an end and the start that replaces it outlast later compactions', () => {
    const root = folder()
    try {
      const now = Date.now()
      queuePendingSessionEvent(root, report('end', 'ses-a'), now - 30000)
      queuePendingSessionEvent(
        root,
        { ...report('start', 'ses-b'), replaces: 'ses-a' },
        now - 29000
      )
      for (let i = 0; i < 9; i++)
        queuePendingSessionEvent(
          root,
          report('compact', 'ses-b'),
          now - 20000 + i
        )
      const kinds = pendingOf(root).map((e) => e.body.kind)
      assert.equal(kinds.length, 10)
      assert.deepEqual(kinds.slice(0, 2), ['end', 'start'], `${kinds}`)
      // Orphan ends (no queued start replaces them) are expendable before
      // the pair is ever touched (#672 PR #631 P3-20): each new end drops
      // the oldest compactions first, then the oldest orphan ends. The
      // pair survives whole — never one half while the other stays — and
      // so does the session's last compaction.
      for (let i = 0; i < 10; i++)
        queuePendingSessionEvent(
          root,
          report('end', `ses-${i}`),
          now - 10000 + i
        )
      const sessions = pendingOf(root).map((e) => e.body.session_id)
      assert.deepEqual(sessions, [
        'ses-a',
        'ses-b',
        'ses-b',
        ...Array.from({ length: 7 }, (_, i) => `ses-${i + 3}`)
      ])
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('at the cap, a report that empties no context goes before a compaction', () => {
    const root = folder()
    try {
      queuePendingSessionEvent(root, report('compact', 'ses-first'))
      for (let i = 0; i < SESSION_EVENT_PENDING_MAX; i++)
        queuePendingSessionEvent(root, report('end', `ses-${i}`))
      const ids = pendingOf(root).map((e) => e.body.session_id)
      assert.equal(ids.length, SESSION_EVENT_PENDING_MAX)
      assert.ok(ids.includes('ses-first'), ids.join())
      assert.ok(!ids.includes('ses-0'), ids.join())
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  // OpenCode queues each report at once and sends them one after another.
  for (const kind of ['compact', 'end'])
    it(`16 ${kind} reports waiting in one process all arrive, once each and in order`, async () => {
      const d = await daemon(200)
      const root = folder()
      try {
        d.state.takesMs = 200
        const client = new LifecycleClient({
          endpoint: d.endpoint,
          token: null,
          timeoutMs: 5000
        })
        const sessions = Array.from({ length: 16 }, (_, i) => `ses-${i}`)
        const sends = sessions.map((id) =>
          client.queueSessionEvent(report(kind, id), root)
        )
        for (const send of sends) assert.equal((await send()).ok, true)
        assert.deepEqual(
          d.reports.map((r) => r.session_id),
          sessions
        )
        assert.deepEqual(pendingOf(root), [])
      } finally {
        d.close()
        rmSync(root, { recursive: true, force: true })
      }
    })

  it('a failed send trims the queue, but never a report that still waits here', async () => {
    const d = await daemon(503)
    const root = folder()
    try {
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      const sends = Array.from({ length: 16 }, (_, i) =>
        client.queueSessionEvent(report('compact', `ses-${i}`), root)
      )
      assert.equal((await sends[0]()).ok, false)
      assert.equal(await client.recallEpochUnsure('ses-1'), true)
      for (const send of sends.slice(1)) await send()
      assert.equal(pendingOf(root).length, SESSION_EVENT_PENDING_MAX)
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('the epoch stays unsure for a waiting reset that another process trimmed', async () => {
    const d = await daemon(503)
    const root = folder()
    try {
      const [client, other] = [0, 1].map(
        () =>
          new LifecycleClient({
            endpoint: d.endpoint,
            token: null,
            timeoutMs: 5000
          })
      )
      const sends = ['compact', 'end', ...Array(12).fill('compact')].map(
        (kind, i) => client.queueSessionEvent(report(kind, `ses-${i}`), root)
      )
      await other.sendSessionEvent(report('end', 'ses-other'), root)
      const left = pendingOf(root).map((e) => e.body.session_id)
      assert.ok(!left.includes('ses-0') && !left.includes('ses-1'))
      assert.equal(await client.recallEpochUnsure('ses-0'), true)
      assert.equal(await client.recallEpochUnsure('ses-1'), false, 'an end')
      assert.equal(await client.recallEpochUnsure('ses-free'), false)
      d.state.status = 200
      client.retryOtherReports()
      for (const send of sends) assert.equal((await send()).ok, true)
      assert.equal(await client.recallEpochUnsure('ses-0'), false)
      assert.equal(await client.recallEpochUnsure(), false)
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('30 waiting reports cost one time limit when nothing answers, not one each', async () => {
    const d = await daemon('hang')
    const root = folder()
    try {
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      const sends = Array.from({ length: 30 }, (_, i) =>
        client.queueSessionEvent(report('compact', `ses-${i}`), root)
      )
      const started = performance.now()
      for (const send of sends) assert.equal((await send()).ok, false)
      const took = performance.now() - started
      assert.ok(took < 3500, `took ${took} ms`)
      assert.equal(pendingOf(root).length, SESSION_EVENT_PENDING_MAX)
      d.state.status = 200
      assert.equal(await client.flushSessionEvents(root), true)
      assert.equal(d.reports.length, SESSION_EVENT_PENDING_MAX)
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  for (const status of [503, 'hang'])
    it(`a new end goes out at once when the daemon is back after two failures (${status})`, async () => {
      const d = await daemon(status)
      const root = folder()
      try {
        const client = new LifecycleClient({
          endpoint: d.endpoint,
          token: null,
          timeoutMs: 5000
        })
        for (const id of ['ses-a', 'ses-c'])
          await client.sendSessionEvent(report('compact', id), root)
        d.state.status = 200
        d.reports.length = 0
        const sent = await client.sendSessionEvent(report('end', 'ses-b'), root)
        assert.equal(sent.ok, true)
        assert.deepEqual(
          d.reports.map((r) => r.session_id),
          ['ses-a', 'ses-c', 'ses-b']
        )
        assert.deepEqual(pendingOf(root), [])
      } finally {
        d.close()
        rmSync(root, { recursive: true, force: true })
      }
    })

  it('a reset that another process trimmed during its failed send is queued again', async () => {
    const d = await daemon('hang')
    const root = folder()
    try {
      const [client, other] = [0, 1].map(
        () =>
          new LifecycleClient({
            endpoint: d.endpoint,
            token: null,
            timeoutMs: 5000
          })
      )
      const sending = client.sendSessionEvent(
        report('compact', 'ses-own'),
        root
      )
      const queued = () => pendingOf(root).map((e) => e.body.session_id)
      assert.deepEqual(queued(), ['ses-own'])
      await new Promise((r) => setTimeout(r, 200))
      d.state.status = 503
      for (let i = 0; i < SESSION_EVENT_PENDING_MAX; i++)
        await other.sendSessionEvent(report('compact', `ses-${i}`), root)
      assert.ok(!queued().includes('ses-own'), 'trimmed')
      assert.equal((await sending).ok, false)
      assert.equal(queued().filter((id) => id === 'ses-own').length, 1)
      assert.equal(queued().length, SESSION_EVENT_PENDING_MAX)
      assert.equal(await client.recallEpochUnsure('ses-own'), true)
      d.state.status = 200
      assert.equal(await client.flushSessionEvents(root), true)
      assert.ok(d.reports.some((r) => r.session_id === 'ses-own'))
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  for (const [how, damage] of [
    ['is no list', (queue) => ({ first: queue[0] })],
    ['has an entry without a time', ([first]) => [{ ...first, at: 'x' }]],
    ['has an entry without a report', ([first]) => [{ ...first, body: null }]],
    ...['namespace', 'folder', 'kind'].map((field) => [
      `has an entry without a ${field}`,
      ([first]) => [{ ...first, body: { ...first.body, [field]: undefined } }]
    ]),
    [
      'has an entry of an unknown kind',
      ([first]) => [{ ...first, body: { ...first.body, kind: 'pause' } }]
    ],
    [
      "has a damaged entry beside another session's end",
      ([first]) => [
        { ...first, at: 'x' },
        {
          ...first,
          id: 'e-c',
          body: { ...first.body, ...report('end', 'ses-c') }
        }
      ]
    ]
  ])
    it(`a queue that ${how} leaves it open whether a reset waits, until a report writes it anew`, async () => {
      const d = await daemon()
      const root = folder()
      try {
        queuePendingSessionEvent(root, report('compact', 'ses-a'))
        const file = join(root, '.NeuroStrata', 'active_session.json')
        const state = JSON.parse(readFileSync(file, 'utf8'))
        state.pending_events = damage(state.pending_events)
        writeFileSync(file, JSON.stringify(state))
        const client = new LifecycleClient({
          endpoint: d.endpoint,
          token: null,
          timeoutMs: 5000
        })
        client.watchPendingSessionEvents(root)
        for (let call = 0; call < 2; call++)
          assert.equal(await client.recallEpochUnsure('ses-a'), true)
        await client.sendSessionEvent(report('compact', 'ses-a'), root)
        assert.equal(await client.recallEpochUnsure('ses-a'), false)
      } finally {
        d.close()
        rmSync(root, { recursive: true, force: true })
      }
    })

  it("behind another session's hanging report, a healthy session's own goes out with its next call", async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      d.state.hanging = 'ses-hung'
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      const sends = ['ses-hung', 'ses-a', 'ses-b'].map((id) =>
        client.queueSessionEvent(report('compact', id), root)
      )
      for (const send of sends) await send()
      assert.deepEqual(d.reports, [], 'each waits behind the hanging one')
      for (const id of ['ses-a', 'ses-b'])
        assert.equal(await client.recallEpochUnsure(id), false)
      assert.deepEqual(
        d.reports.map((r) => r.session_id),
        ['ses-a', 'ses-b']
      )
      assert.equal(await client.recallEpochUnsure('ses-hung'), true)
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  for (const [then, kept] of [
    ['stall', true],
    ['cut', true],
    ['end', false]
  ])
    for (const how of ['sent directly', 'sent from the queue'])
      it(`a reset whose answer has ${then === 'end' ? 'a body that is no JSON leaves' : `a body that ends in a ${then} stays in`} the queue: ${how}`, async () => {
        const d = await daemon(200)
        const root = folder()
        try {
          d.state.body = '{"jsonrpc":'
          d.state.then = then
          const client = new LifecycleClient({
            endpoint: d.endpoint,
            token: null,
            timeoutMs: 5000
          })
          if (how === 'sent directly')
            await client.sendSessionEvent(report('compact', 'ses-a'), root)
          else {
            queuePendingSessionEvent(root, report('compact', 'ses-a'))
            await client.flushSessionEvents(root)
          }
          assert.equal(client.hangs, then === 'stall')
          assert.equal(pendingOf(root).length, kept ? 1 : 0)
          delete d.state.body
          assert.equal(await client.flushSessionEvents(root), true)
          assert.equal(d.reports.length, kept ? 1 : 0)
        } finally {
          d.close()
          rmSync(root, { recursive: true, force: true })
        }
      })

  it('a reset waiting behind a report that hangs is unsure at the time limit, another session is not', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      d.state.hanging = 'ses-hung'
      queuePendingSessionEvent(root, report('compact', 'ses-hung'))
      const make = () =>
        new LifecycleClient({
          endpoint: d.endpoint,
          token: null,
          timeoutMs: 5000
        })
      const client = make()
      const sending = client.sendSessionEvent(report('compact', 'ses-a'), root)
      assert.equal(await client.recallEpochUnsure('ses-a', null, 100), true)
      const other = make()
      other.watchPendingSessionEvents(root)
      assert.equal(await other.recallEpochUnsure('ses-free', null, 100), false)
      const hung = make()
      hung.watchPendingSessionEvents(root)
      assert.equal(await hung.recallEpochUnsure('ses-hung', null, 100), true)
      await sending
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a start reason counts as a reset the way the daemon reads it', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      const at = Date.now() - 11 * 60 * 1000
      for (const reason of [' Compact ', 'Resume'])
        queuePendingSessionEvent(
          root,
          { ...report('start', reason), reason },
          at
        )
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      assert.equal(await client.flushSessionEvents(root), true)
      assert.deepEqual(
        d.reports.map((r) => [r.reason, r.recall_only]),
        [[' Compact ', true]]
      )
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a waiting start gets its handoffs, whichever process sent it first', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      d.state.handoffs = [{ task_id: 'task-1', note: 'stopped here' }]
      const make = () =>
        new LifecycleClient({
          endpoint: d.endpoint,
          token: null,
          timeoutMs: 5000
        })
      const client = make()
      for (const [sender, times] of [
        [make(), 2],
        [client, 1]
      ]) {
        d.reports.length = 0
        const send = client.queueSessionEvent(report('start', 'ses-a'), root)
        assert.equal(await sender.flushSessionEvents(root, 'ses-a'), true)
        const result = await send()
        assert.equal(result.handoffs?.[0].note, 'stopped here')
        assert.equal(d.reports.length, times)
        // The daemon knows a repeat by its id.
        assert.equal(new Set(d.reports.map((r) => r.event_id)).size, 1)
        assert.deepEqual(pendingOf(root), [])
      }
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  for (const waiting of [1, SESSION_EVENT_PENDING_MAX])
    it(`the epoch is unsure while a new reset waits behind ${waiting} queued report(s)`, async () => {
      const d = await daemon('hang')
      const root = folder()
      try {
        for (let i = 0; i < waiting; i++)
          queuePendingSessionEvent(root, report('compact', `ses-${i}`))
        const client = new LifecycleClient({
          endpoint: d.endpoint,
          token: null,
          timeoutMs: 5000
        })
        const sent = client.sendSessionEvent(report('compact', 'ses-own'), root)
        assert.equal(await client.recallEpochUnsure('ses-own'), true)
        assert.equal(await client.recallEpochUnsure('ses-free'), false)
        await sent
        assert.ok(pendingOf(root).some((e) => e.body.session_id === 'ses-own'))
      } finally {
        d.close()
        rmSync(root, { recursive: true, force: true })
      }
    })

  it('a flush sends the own session and its pair first, then others up to the first failure, once', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      d.state.failing = 'ses-a'
      queuePendingSessionEvent(root, report('end', 'ses-a'))
      queuePendingSessionEvent(root, report('compact', 'ses-b'))
      queuePendingSessionEvent(root, {
        ...report('start', 'ses-c'),
        replaces: 'ses-a'
      })
      queuePendingSessionEvent(root, report('compact', 'ses-c'))
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      const sent = () => d.reports.splice(0).map((r) => r.session_id)
      const first = await client.sendSessionEvent(report('end', 'ses-d'), root)
      assert.equal(first.ok, true)
      assert.deepEqual(sent(), ['ses-a', 'ses-d'])
      const own = await client.sendSessionEvent(report('end', 'ses-c'), root)
      assert.equal(own.ok, false, 'waits behind its own earlier reports')
      assert.deepEqual(sent(), ['ses-a'], 'the end that its start replaces')
      await client.recallEpochUnsure('ses-b')
      // The new report above gave the failing one a fresh try.
      assert.deepEqual(sent(), ['ses-b', 'ses-a'], 'its own goes first')
      queuePendingSessionEvent(root, report('compact', 'ses-e'))
      await client.recallEpochUnsure('ses-d')
      assert.deepEqual(sent(), [], 'no other one is tried again')
      client.retryOtherReports()
      await client.recallEpochUnsure('ses-d')
      assert.deepEqual(sent(), ['ses-a'], 'the next model call tries once')
      assert.deepEqual(
        [
          await client.recallEpochUnsure('ses-b'),
          await client.recallEpochUnsure('ses-a'),
          await client.recallEpochUnsure('ses-c'),
          await client.recallEpochUnsure('ses-parent', 'ses-c'),
          await client.recallEpochUnsure()
        ],
        // An end empties no context; without a session any other report counts.
        [false, false, true, true, true]
      )
      d.state.failing = null
      d.reports.length = 0
      assert.equal(await client.flushSessionEvents(root), true)
      assert.deepEqual(
        d.reports.map((r) => `${r.kind}:${r.session_id}`),
        [
          'end:ses-a',
          'start:ses-c',
          'compact:ses-c',
          'end:ses-c',
          'compact:ses-e'
        ]
      )
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('the wait for a starting daemon ends after 5 s, also when it listens late and hangs', async () => {
    const server = http.createServer(() => {})
    await new Promise((done) => server.listen(0, '127.0.0.1', done))
    const { port } = server.address()
    await new Promise((done) => server.close(done))
    const timer = setTimeout(() => server.listen(port, '127.0.0.1'), 4750)
    try {
      const client = new LifecycleClient({
        endpoint: `http://127.0.0.1:${port}/mcp`,
        token: null,
        timeoutMs: 5000
      })
      const started = performance.now()
      await client.waitForStart()
      const took = performance.now() - started
      assert.ok(took < 5150, `took ${took} ms`)
    } finally {
      clearTimeout(timer)
      server.closeAllConnections()
      server.close()
    }
  })

  it('a late reset leaves the transcript excerpt out', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      const transcript = join(root, 'transcript.jsonl')
      const message = { content: [{ type: 'text', text: 'Done.' }] }
      writeFileSync(transcript, JSON.stringify({ type: 'assistant', message }))
      const compact = report('compact', 'ses-a')
      const late = Date.now() - 400 * 1000
      queuePendingSessionEvent(root, compact, late, transcript)
      queuePendingSessionEvent(root, compact, Date.now(), transcript)
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      assert.equal(await client.flushSessionEvents(root), true)
      assert.deepEqual(
        d.reports.map((r) => [r.recall_only, r.excerpt]),
        [
          [true, undefined],
          [undefined, 'Done.']
        ]
      )
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a report queue that cannot be read leaves every session unsure', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      client.watchPendingSessionEvents(root)
      const file = join(root, '.NeuroStrata', 'active_session.json')
      writeFileSync(file, '{ "pending_events": [')
      assert.equal(await client.recallEpochUnsure('ses-a'), true)
      const sent = await client.sendSessionEvent(report('end', 'ses-b'), root)
      assert.equal(sent.ok, true, 'a new report still goes out')
      writeFileSync(file, '{}')
      assert.equal(await client.recallEpochUnsure('ses-a'), false)
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  // P2-4/P3-20: when every queued report is one half of a pair, eviction
  // drops the oldest pair wholesale — never a lone end whose start stays.
  it('at the cap with only pairs queued, the oldest pair goes whole', () => {
    const root = folder()
    try {
      const now = Date.now()
      const pair = (i, at) => {
        queuePendingSessionEvent(root, report('end', `ses-a${i}`), at)
        queuePendingSessionEvent(
          root,
          { ...report('start', `ses-b${i}`), replaces: `ses-a${i}` },
          at + 1
        )
      }
      for (let i = 1; i <= 5; i++) pair(i, now - 10000 + i * 2)
      assert.equal(pendingOf(root).length, 10)
      pair(6, now - 9000)
      const sessions = pendingOf(root).map((e) => e.body.session_id)
      // Queuing pair 6's end evicts pair 1 whole (freeing two slots);
      // pairs 2–6 survive complete.
      assert.deepEqual(sessions, [
        'ses-a2',
        'ses-b2',
        'ses-a3',
        'ses-b3',
        'ses-a4',
        'ses-b4',
        'ses-a5',
        'ses-b5',
        'ses-a6',
        'ses-b6'
      ])
      // No half-pair remains: every start's replaced session is queued.
      const queued = new Set(sessions)
      for (const e of pendingOf(root))
        if (e.body.replaces) assert.ok(queued.has(e.body.replaces))
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  // P3-18: a future-dated entry is not live and occupies no cap slot.
  it('a future-dated queued report is dropped, not kept', () => {
    const root = folder()
    try {
      const now = Date.now()
      queuePendingSessionEvent(root, report('end', 'ses-future'), now + 120000)
      queuePendingSessionEvent(root, report('end', 'ses-now'), now)
      assert.deepEqual(
        pendingOf(root).map((e) => e.body.session_id),
        ['ses-now']
      )
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  // P2-11: a queued report goes out only under the token that queued it.
  it('a report queued under one token is not flushed under another', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      const binding = sessionEventAuthBinding(d.endpoint, 'token-a')
      assert.notEqual(binding, sessionEventAuthBinding(d.endpoint, 'token-b'))
      queuePendingSessionEvent(
        root,
        report('end', 'ses-a'),
        Date.now(),
        undefined,
        binding
      )
      const stranger = new LifecycleClient({
        endpoint: d.endpoint,
        token: 'token-b',
        timeoutMs: 5000
      })
      assert.equal(await stranger.flushSessionEvents(root), true)
      assert.deepEqual(d.reports, [], 'nothing delivered under token-b')
      assert.equal(pendingOf(root).length, 1, 'the report stays queued')
      const owner = new LifecycleClient({
        endpoint: d.endpoint,
        token: 'token-a',
        timeoutMs: 5000
      })
      assert.equal(await owner.flushSessionEvents(root), true)
      assert.equal(d.reports.length, 1)
      assert.equal(d.reports[0].session_id, 'ses-a')
      assert.deepEqual(pendingOf(root), [])
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a queued report with no auth is not flushed (F0402)', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      // No auth (legacy/planted) and mismatched auth must both be skipped.
      queuePendingSessionEvent(root, report('end', 'ses-noauth'), Date.now())
      queuePendingSessionEvent(
        root,
        report('end', 'ses-bad'),
        Date.now(),
        undefined,
        sessionEventAuthBinding(d.endpoint, 'token-other')
      )
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: 'token-a',
        timeoutMs: 5000
      })
      assert.equal(await client.flushSessionEvents(root), true)
      assert.deepEqual(d.reports, [], 'no unauthenticated report delivered')
      assert.equal(
        pendingOf(root).length,
        2,
        'both stay queued (not delivered)'
      )
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a report the daemon failed stays, the ones it took leave', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      const now = Date.now()
      queuePendingSessionEvent(root, report('end', 'ses-a'), now - 2000)
      queuePendingSessionEvent(root, report('compact', 'ses-b'), now - 1000)
      const second = pendingOf(root)[1].id
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      // The daemon takes the first, then fails.
      const original = client.postSessionEvent.bind(client)
      let calls = 0
      client.postSessionEvent = async (b) =>
        ++calls === 1 ? original(b) : { ok: false, status: 503 }
      assert.equal(await client.flushSessionEvents(root), false)
      assert.deepEqual(
        pendingOf(root).map((e) => [e.id, e.body.kind]),
        [[second, 'compact']]
      )
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  // The daemon trusts an end's occurred_at only up to 300 s old; a report
  // sent later is stamped at receipt and can land after the start that
  // replaced its session, costing the /clear handover.
  it("a report is kept just under the daemon's 5 minutes, then dropped", async () => {
    assert.equal(SESSION_EVENT_PENDING_TTL_MS, 290 * 1000)
    const d = await daemon(200)
    const root = folder()
    try {
      const now = Date.now()
      queuePendingSessionEvent(
        root,
        report('end', 'ses-old'),
        now - SESSION_EVENT_PENDING_TTL_MS - 1000
      )
      queuePendingSessionEvent(
        root,
        report('end', 'ses-live'),
        now - SESSION_EVENT_PENDING_TTL_MS + 5000
      )
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      assert.equal(await client.flushSessionEvents(root), true)
      assert.deepEqual(
        d.reports.map((r) => r.session_id),
        ['ses-live']
      )
      assert.deepEqual(pendingOf(root), [])
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  // Only end and compact reports are held to the daemon's 300 s: it trusts
  // a start's occurred_at for up to a day, and a clear or compact start
  // opens a new recall epoch, so a start keeps its 10 minutes.
  it('a start is kept whole for 10 minutes, a compaction under 5, then only its reset', async () => {
    assert.equal(SESSION_EVENT_START_PENDING_TTL_MS, 10 * 60 * 1000)
    const d = await daemon(200)
    const root = folder()
    try {
      const now = Date.now()
      const late = now - 400 * 1000
      // Oldest first: a queue write drops entries dated past its own clock.
      queuePendingSessionEvent(
        root,
        report('start', 'ses-stale-start'),
        now - 11 * 60 * 1000
      )
      queuePendingSessionEvent(root, report('end', 'ses-end'), late)
      queuePendingSessionEvent(root, report('compact', 'ses-compact'), late)
      queuePendingSessionEvent(
        root,
        { ...report('start', 'ses-start'), reason: 'clear' },
        late
      )
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      assert.equal(await client.flushSessionEvents(root, 'ses-start'), true)
      assert.deepEqual(
        d.reports.map((r) => [r.session_id, r.recall_only]),
        [
          ['ses-start', undefined],
          ['ses-compact', true]
        ]
      )
      assert.deepEqual(pendingOf(root), [])
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a report keeps one event_id across its direct send and every flush', async () => {
    const d = await daemon(503)
    const root = folder()
    try {
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      const sent = await client.sendSessionEvent(report('end', 'ses-a'), root)
      assert.equal(sent.ok, false)
      const [kept] = pendingOf(root)
      assert.equal(typeof kept.body.event_id, 'string')
      assert.equal(kept.id, kept.body.event_id)
      assert.equal(await client.flushSessionEvents(root), false)
      d.state.status = 200
      assert.equal(await client.flushSessionEvents(root), true)
      assert.equal(d.reports.length, 3)
      assert.deepEqual(
        d.reports.map((r) => r.event_id),
        [kept.id, kept.id, kept.id]
      )
      // A second report is a new event.
      await client.sendSessionEvent(report('end', 'ses-a'), root)
      assert.equal(d.reports.length, 4)
      assert.notEqual(d.reports[3].event_id, kept.id)
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a report saved before its send already carries its event_id', async () => {
    const d = await daemon('hang')
    const root = folder()
    try {
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      const sending = client.sendSessionEvent(report('end', 'ses-a'), root)
      await new Promise((r) => setTimeout(r, 200))
      const [saved] = pendingOf(root)
      assert.equal(typeof saved.body.event_id, 'string', 'saved with its id')
      assert.equal(saved.id, saved.body.event_id)
      await sending
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a report is checked for age right before each send, so slow answers never carry one past the window', async () => {
    // A fake clock: each answer moves it 1 s, so the test does not depend
    // on real time.
    let clock = Date.now()
    const received = []
    const server = http.createServer((req, res) => {
      let text = ''
      req.on('data', (c) => (text += c))
      req.on('end', () => {
        const call = sessionReportCall(text)
        if (!call) {
          res.writeHead(503)
          res.end()
          return
        }
        received.push({ report: call.report, at: clock })
        clock += 1000
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(
          JSON.stringify(
            sessionReportReply(call.id, { ok: true, did: [], skipped: null })
          )
        )
      })
    })
    await new Promise((r) => server.listen(0, '127.0.0.1', r))
    const now = mock.method(Date, 'now', () => clock)
    const root = folder()
    try {
      const start = clock
      const ttl = SESSION_EVENT_PENDING_TTL_MS
      // Left to live: 0.5 s, 1.5 s, 1.8 s and a fresh one. Each answer
      // takes 1 s, so the third is past the window when its turn comes.
      queuePendingSessionEvent(root, report('end', 'ses-a'), start - ttl + 500)
      queuePendingSessionEvent(root, report('end', 'ses-b'), start - ttl + 1500)
      queuePendingSessionEvent(root, report('end', 'ses-c'), start - ttl + 1800)
      queuePendingSessionEvent(root, report('end', 'ses-d'), start)
      const client = new LifecycleClient({
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        token: null,
        timeoutMs: 5000
      })
      assert.equal(await client.flushSessionEvents(root), true)
      assert.deepEqual(
        received.map((r) => r.report.session_id),
        ['ses-a', 'ses-b', 'ses-d']
      )
      for (const r of received)
        assert.ok(
          r.at - Date.parse(r.report.occurred_at) <= ttl,
          `${r.report.session_id} sent ${r.at - Date.parse(r.report.occurred_at)} ms after it happened`
        )
      assert.deepEqual(pendingOf(root), [])
    } finally {
      now.mock.restore()
      server.closeAllConnections?.()
      server.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('the age is checked after the transcript is read, right before the send', async () => {
    const d = await daemon(200)
    const root = folder()
    const transcript = join(root, 'transcript.jsonl')
    writeFileSync(
      transcript,
      JSON.stringify({
        type: 'assistant',
        message: { content: [{ type: 'text', text: 'Done.' }] }
      })
    )
    let clock = Date.now()
    const now = mock.method(Date, 'now', () => clock)
    const realOpen = fsModule.openSync
    const warn = mock.method(console, 'warn', () => {})
    try {
      queuePendingSessionEvent(
        root,
        report('end', 'ses-a'),
        clock - SESSION_EVENT_PENDING_TTL_MS + 1000,
        transcript
      )
      // A transcript read that stalls past the report's last second.
      fsModule.openSync = (path, ...rest) => {
        if (path === transcript) clock += 5000
        return realOpen(path, ...rest)
      }
      syncBuiltinESMExports()
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      assert.equal(await client.flushSessionEvents(root), true)
      assert.deepEqual(d.reports, [], 'the expired report is not sent')
      assert.deepEqual(pendingOf(root), [])
      assert.ok(
        warn.mock.calls.some((c) =>
          String(c.arguments[0]).includes('Dropped expired session report')
        ),
        'drop is logged'
      )
    } finally {
      fsModule.openSync = realOpen
      syncBuiltinESMExports()
      now.mock.restore()
      warn.mock.restore()
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('an occurred_at in epoch seconds is aged as the daemon reads it', async () => {
    const d = await daemon(200)
    const root = folder()
    const warn = mock.method(console, 'warn', () => {})
    try {
      const old = String(
        Math.floor(
          (Date.now() - SESSION_EVENT_PENDING_TTL_MS - 20 * 1000) / 1000
        )
      )
      assert.equal(
        queuePendingSessionEvent(root, {
          ...report('end', 'ses-a'),
          occurred_at: old
        }),
        false,
        'a report too old to send is not reported as kept'
      )
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      assert.equal(await client.flushSessionEvents(root), true)
      const sent = await client.sendSessionEvent(
        { ...report('end', 'ses-b'), occurred_at: old },
        root
      )
      assert.deepEqual(sent, { ok: false, status: 410 })
      assert.deepEqual(d.reports, [], 'neither stale report is sent')
      assert.deepEqual(pendingOf(root), [])
      assert.ok(
        warn.mock.calls.some((c) =>
          String(c.arguments[0]).includes('Dropped expired session report')
        ),
        'drop is logged'
      )
    } finally {
      warn.mock.restore()
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  // A start is judged only by its own age: its end was delivered, so it
  // still goes out even when that end expires while its answer is slow.
  it('a start still goes out after its end was delivered and then aged past the window', async () => {
    let clock = Date.now()
    const received = []
    const server = http.createServer((req, res) => {
      let text = ''
      req.on('data', (c) => (text += c))
      req.on('end', () => {
        const call = sessionReportCall(text)
        if (!call) {
          res.writeHead(503)
          res.end()
          return
        }
        received.push(call.report)
        clock += 1000
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(
          JSON.stringify(
            sessionReportReply(call.id, { ok: true, did: [], skipped: null })
          )
        )
      })
    })
    await new Promise((r) => server.listen(0, '127.0.0.1', r))
    const now = mock.method(Date, 'now', () => clock)
    const root = folder()
    try {
      const ttl = SESSION_EVENT_PENDING_TTL_MS
      queuePendingSessionEvent(root, report('end', 'ses-a'), clock - ttl + 500)
      queuePendingSessionEvent(
        root,
        { ...report('start', 'ses-b'), replaces: 'ses-a' },
        clock - ttl + 5000
      )
      const client = new LifecycleClient({
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        token: null,
        timeoutMs: 5000
      })
      assert.equal(await client.flushSessionEvents(root), true)
      assert.deepEqual(
        received.map((r) => `${r.kind}:${r.session_id}`),
        ['end:ses-a', 'start:ses-b']
      )
      assert.deepEqual(pendingOf(root), [])
    } finally {
      now.mock.restore()
      server.closeAllConnections?.()
      server.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a report is as old as its event time when that is older than its queue time', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      const old = new Date(
        Date.now() - SESSION_EVENT_PENDING_TTL_MS - 20 * 1000
      ).toISOString()
      assert.equal(
        queuePendingSessionEvent(root, {
          ...report('end', 'ses-a'),
          occurred_at: old
        }),
        false,
        'a report too old to send is not reported as kept'
      )
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      assert.equal(await client.flushSessionEvents(root), true)
      const sent = await client.sendSessionEvent(
        { ...report('end', 'ses-b'), occurred_at: old },
        root
      )
      assert.equal(sent.ok, false)
      assert.deepEqual(d.reports, [], 'neither stale report is sent')
      assert.deepEqual(pendingOf(root), [])
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  // An older plugin queued reports without an event_id. An id the daemon
  // never saw would make a resent end in a revival's second look like a new
  // end, so such a report goes out without one, judged as before.
  it('a report an older plugin queued without event_id is sent without one', async () => {
    const d = await daemon(200)
    const root = folder()
    try {
      const now = Date.now()
      writeFileSync(
        join(root, '.NeuroStrata', 'active_session.json'),
        JSON.stringify({
          pending_events: [
            {
              id: 'legacy-entry-1',
              at: now - 1000,
              body: {
                ...report('end', 'ses-a'),
                occurred_at: new Date(now - 1000).toISOString()
              }
            }
          ]
        })
      )
      const client = new LifecycleClient({
        endpoint: d.endpoint,
        token: null,
        timeoutMs: 5000
      })
      assert.equal(await client.flushSessionEvents(root), true)
      assert.equal(d.reports.length, 1)
      assert.equal(d.reports[0].kind, 'end')
      assert.equal('event_id' in d.reports[0], false, 'no invented event_id')
      assert.deepEqual(pendingOf(root), [])
    } finally {
      d.close()
      rmSync(root, { recursive: true, force: true })
    }
  })

  describe("a start queued by another session, whose note only that session's hook can show", () => {
    const start = (session, extra) => ({
      ...report('start', session),
      reason: 'startup',
      ...extra
    })
    /** `queued`: [body, age in ms]. `hook`: a process that serves one hook. */
    async function withQueue(queued, run, { hook = true } = {}) {
      const d = await daemon()
      const root = folder()
      try {
        for (const [body, age = 1000] of queued)
          queuePendingSessionEvent(root, body, Date.now() - age)
        deferHookReplyConfirmation(hook)
        const client = () => {
          const made = new LifecycleClient({
            endpoint: d.endpoint,
            token: null,
            timeoutMs: 5000
          })
          made.watchPendingSessionEvents(root)
          return made
        }
        const left = () =>
          pendingOf(root).map((e) => `${e.body.kind} ${e.body.session_id}`)
        const sent = () =>
          d.reports.splice(0).map((r) => `${r.kind} ${r.session_id}`)
        await run({ d, root, client, left, sent })
      } finally {
        deferHookReplyConfirmation(false)
        d.close()
        rmSync(root, { recursive: true, force: true })
      }
    }

    it("waits for that session, and other sessions' reports go out past it", () =>
      withQueue(
        [
          [start('ses-a'), 3000],
          [report('end', 'ses-c'), 2000],
          [report('compact', 'ses-b'), 1000]
        ],
        async ({ d, root, client, left, sent }) => {
          const b = client()
          await b.flushSessionEvents(root, 'ses-b')
          assert.deepEqual(sent(), ['compact ses-b', 'end ses-c'])
          const end = await b.sendSessionEvent(report('end', 'ses-b'), root)
          assert.equal(end.ok, true)
          assert.deepEqual(sent(), ['end ses-b'])
          assert.deepEqual(left(), ['start ses-a'])
          assert.equal(await b.recallEpochUnsure('ses-b'), false)
          const a = client()
          await a.flushWatchedSessionEvents()
          assert.deepEqual(sent(), [], 'the call names no session')
          assert.equal(await a.recallEpochUnsure('ses-a'), false)
          assert.deepEqual(sent(), ['start ses-a'])
          assert.deepEqual(left(), [])
        }
      ))

    it('waits in a host that runs for a long time and does not serve that session', () =>
      withQueue(
        [[start('ses-a')], [report('end', 'ses-c')]],
        async ({ root, client, left, sent }) => {
          // The same harness in another window of the folder.
          const other = client()
          await other.flushSessionEvents(root, 'ses-b')
          assert.deepEqual(sent(), ['end ses-c'])
          assert.deepEqual(left(), ['start ses-a'])
          const end = await other.sendSessionEvent(report('end', 'ses-b'), root)
          assert.equal(end.ok, true)
          assert.equal(await other.recallEpochUnsure('ses-b'), false)
          assert.equal(other.flushDue, false, 'nothing left to send here')
          assert.deepEqual(left(), ['start ses-a'])
          sent()
          await other.flushWatchedSessionEvents('ses-a')
          assert.deepEqual(sent(), ['start ses-a'], 'now it serves it')
          assert.deepEqual(left(), [])
        },
        { hook: false }
      ))

    it('waits in a host that reported the end of that session, until a call names it again', () =>
      withQueue(
        [],
        async ({ d, root, client, left, sent }) => {
          const [first, second] = [client(), client()]
          await first.sendSessionEvent(start('ses-a'), root)
          await first.sendSessionEvent(report('end', 'ses-a'), root)
          assert.deepEqual(sent(), ['start ses-a', 'end ses-a'])
          d.state.status = 503
          const resumed = start('ses-a', { reason: 'resume' })
          await second.sendSessionEvent(resumed, root)
          d.state.status = 200
          sent()
          await first.sendSessionEvent(report('compact', 'ses-b'), root)
          assert.deepEqual(sent(), ['compact ses-b'])
          assert.deepEqual(left(), ['start ses-a'])
          await first.flushWatchedSessionEvents('ses-a')
          assert.deepEqual(sent(), ['start ses-a'])
        },
        { hook: false }
      ))

    it('goes out from the process that queued it, with a call that names no session', () =>
      withQueue(
        [],
        async ({ d, root, client, left, sent }) => {
          const own = client()
          d.state.status = 503
          await own.sendSessionEvent(start('ses-a'), root)
          assert.deepEqual(left(), ['start ses-a'])
          d.state.status = 200
          sent()
          await own.flushSessionEvents(root)
          assert.deepEqual(sent(), ['start ses-a'])
          assert.deepEqual(left(), [])
        },
        { hook: false }
      ))

    for (const [name, queued] of [
      [
        'replaces a session, after the end of that one',
        [
          [report('end', 'ses-old'), 2000],
          [start('ses-a', { reason: 'clear', replaces: 'ses-old' })]
        ]
      ],
      [
        'is followed by a later report of its session',
        [[start('ses-a'), 2000], [report('compact', 'ses-a')]]
      ],
      [
        'is followed by the start of a session that replaces its own',
        [
          [start('ses-a'), 2000],
          [start('ses-new', { reason: 'clear', replaces: 'ses-a' })]
        ]
      ],
      ['is too old to bring a note', [[start('ses-a'), 11 * 60_000]]]
    ])
      it(`goes out when it ${name}`, () =>
        withQueue(queued, async ({ d, root, client, left }) => {
          await client().flushSessionEvents(root, 'ses-b')
          assert.deepEqual(
            d.reports.map((r) => [r.kind, r.session_id]),
            queued.map(([body]) => [body.kind, body.session_id])
          )
          const old = queued[0][1] > 600_000
          assert.equal(d.reports[0].recall_only, old ? true : undefined)
          assert.deepEqual(left(), [])
        }))

    it('does not cost another session its report when the queue is full', () =>
      withQueue(
        Array.from({ length: SESSION_EVENT_PENDING_MAX }, (_, i) => [
          start(`ses-${i}`),
          5000 - i
        ]),
        async ({ d, root, client, left, sent }) => {
          await client().flushSessionEvents(root, 'ses-b')
          assert.equal(left().length, SESSION_EVENT_PENDING_MAX)
          assert.deepEqual(sent(), [])
          d.state.status = 503
          await client().sendSessionEvent(report('end', 'ses-b'), root)
          assert.equal(left().length, SESSION_EVENT_PENDING_MAX)
          assert.ok(left().includes('end ses-b'))
          d.state.status = 200
          sent()
          await client().flushSessionEvents(root, 'ses-b')
          assert.deepEqual(sent(), ['end ses-b'])
        }
      ))
  })
})
