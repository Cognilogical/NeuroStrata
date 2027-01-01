import http from 'node:http'
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { test } from 'node:test'
import { mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { canonicalTempDir, writeMarker } from './root-marker-layout.mjs'
import { wsNode, wsScope, wsState } from '../../plugins/core/test-support.mjs'
import { sessionReportCall, sessionReportReply } from './hook-runner-daemon.mjs'

export const RULES_OPEN = '[NeuroStrata Golden Rules — IMMORTAL PREFIX]'
export const RULES_CLOSE = '[NeuroStrata End Immortal Prefix]'
export const RULES_FAILED_LINE =
  'Golden Rules could not be loaded; they will be sent when NeuroStrata answers.'
/** What a prompt says: the start may have shown rules already. */
const PROMPT_FAILED_LINE =
  "NeuroStrata can't load the current Golden Rules yet; any already shown still apply, and the current ones come when it answers."
export const RULES_FAILED_BLOCK = `${RULES_OPEN}\n${RULES_FAILED_LINE}\n${RULES_CLOSE}\n`
// A launch's brief can hold some of the rules after a failed read.
const LAUNCH_FAILED_BLOCK = `${RULES_OPEN}\nSome or all ${RULES_FAILED_LINE}\n${RULES_CLOSE}\n`
export const RULES_STALE_LINE =
  'NeuroStrata is not answering; these rules may be out of date.'

/** The daemon's reply to a `whole_list` golden_rules call. */
export function wholeListReply(rules, extra = {}) {
  return {
    ok: true,
    trigger: 'golden_rules',
    whole_list: true,
    golden_rules: rules.map((rule) => ({ ...rule, memory_type: 'rule' })),
    not_shown: [],
    give_backs_applied: false,
    ...extra
  }
}

/** The daemon's result for a `tools/call` other than a session report: a reply
 *  that says `ok: false` is marked as an error. */
export function toolCallResult(body) {
  return {
    content: [{ type: 'text', text: JSON.stringify(body) }],
    ...(body.ok === false ? { isError: true } : {})
  }
}

/** The daemon takes only POST on its MCP address. */
export function refusedGet(req, res) {
  if (req.method === 'POST') return false
  res.writeHead(405)
  res.end()
  return true
}

/** A session file with the rule lines as the daemon writes them. */
const savedRulesFile = (namespace, extra) =>
  JSON.stringify({
    namespace,
    golden_rules: ['[rule] mem-1: the saved rule'],
    ...extra
  })

/** Session files without a saved rule to show for the namespace. */
const NOTHING_SAVED = [
  ['no session file', () => null],
  [
    'a broken session file',
    (namespace) => savedRulesFile(namespace).slice(0, -3)
  ],
  [
    'an empty copy',
    (namespace) => savedRulesFile(namespace, { golden_rules: [] })
  ],
  [
    'a copy without a readable rule',
    (namespace) => savedRulesFile(namespace, { golden_rules: ['cut', 7] })
  ],
  ["another namespace's copy", () => savedRulesFile('another-one')],
  [
    'a copy that only names rules',
    (namespace) =>
      savedRulesFile(namespace, {
        golden_rules: [
          '(+1 more Golden Rules: ids mem-9; call neurostrata_get_snapshot)'
        ]
      })
  ]
]

/** With `state.token` set, any other token is refused. */
function refusedToken({ token }, req, res) {
  if (!token || req.headers.authorization === `Bearer ${token}`) return false
  res.writeHead(401)
  res.end()
  return true
}

/** Takes a listening daemon off its port and puts it back: connections are
 *  refused in between. */
function daemonSwitch(server) {
  const { port } = server.address()
  let timer
  return {
    stop() {
      clearTimeout(timer)
      server.closeAllConnections()
      return new Promise((done) => server.close(done))
    },
    listen() {
      return new Promise((done) => server.listen(port, '127.0.0.1', done))
    },
    startIn(ms) {
      timer = setTimeout(() => server.listen(port, '127.0.0.1'), ms)
    }
  }
}

/** A stub daemon that serves `state.rules`, or answers 503 to a golden_rules
 *  call while `state.down` is set. While `state.stalled` is set it takes every
 *  request and never answers. */
export async function startRulesDaemon(rules) {
  const state = { rules, down: false, stalled: false, calls: [], reports: [] }
  const server = http.createServer((req, res) => {
    if (refusedGet(req, res)) return
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', () => {
      if (refusedToken(state, req, res)) return
      const report = sessionReportCall(raw)
      const rpc = JSON.parse(raw)
      const args = rpc.params?.arguments ?? {}
      const rulesCall = args.trigger === 'golden_rules'
      if (rulesCall) state.calls.push(args)
      if (report) state.reports.push(report.report)
      if (state.stalled) return
      if (rulesCall && state.down) {
        res.writeHead(503)
        res.end()
        return
      }
      const body = rulesCall
        ? wholeListReply(state.rules)
        : { files: [], tasks: [] }
      const reply = JSON.stringify(
        report
          ? sessionReportReply(report.id, state.reportReply ?? { ok: true })
          : {
              jsonrpc: '2.0',
              id: rpc.id,
              result:
                rpc.method === 'tools/list'
                  ? { tools: [] }
                  : toolCallResult(body)
            }
      )
      const send = () => {
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(reply)
      }
      if (report && state.reportTakesMs === Infinity) return
      if (report && state.reportTakesMs) setTimeout(send, state.reportTakesMs)
      else send()
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const { stop, listen, startIn } = daemonSwitch(server)
  return {
    state,
    stop,
    listen,
    startIn,
    url: `http://127.0.0.1:${server.address().port}/mcp`,
    close: () => void stop()
  }
}

/**
 * What every host that rebuilds its prompt on each model call must do with
 * the daemon's rules. `connect({ root, url, namespace, sessionId })` starts
 * the plugin and returns `call()`: one model call of the host with the text
 * `host text` in it, giving back everything the model sees. Calls name the
 * same turn unless `call(turnId)` says otherwise, so the task frame of a
 * repeated call is unchanged. `turnTakesSlot`: the host's calls are turns,
 * which record themselves in the shared working set even with nothing to show.
 * `promptIsTurn`: each call is a prompt, which core records as the per-hook
 * hosts' prompts, so the test of that slot is left out.
 * `waitsForStart`: the first call waits for a daemon that is not running yet.
 */
export function wholeListHostTests(
  test,
  connect,
  { turnTakesSlot = false, promptIsTurn = false, waitsForStart = false } = {}
) {
  const namespace = 'rules-host'
  const sessionId = 'ses-rules-host'
  const RULE = { id: 'rule-1', text: 'Claim a task first.' }
  const ruleLine = '  - rule-1 | Claim a task first.\n'
  const task = { task_id: 'task-rules', status: 'in_progress' }
  // The file's own rules are never the source: this text must not show.
  const FILE_RULE = 'a rule only the session file has'

  async function withHost(sessionFile, run) {
    const root = canonicalTempDir('ns-rules-host-')
    const daemon = await startRulesDaemon([RULE])
    const file = join(root, '.NeuroStrata', 'active_session.json')
    try {
      writeMarker(root, namespace)
      mkdirSync(join(root, '.NeuroStrata'), { recursive: true })
      if (sessionFile !== null)
        writeFileSync(
          file,
          typeof sessionFile === 'string'
            ? sessionFile
            : JSON.stringify({
                namespace,
                session_id: sessionId,
                golden_rules: [FILE_RULE],
                ...sessionFile
              })
        )
      const call = await connect({
        root,
        url: daemon.url,
        namespace,
        sessionId
      })
      await run({ call, daemon, state: daemon.state, file, root })
    } finally {
      daemon.close()
      rmSync(root, { recursive: true, force: true })
    }
  }
  const occurrences = (text, part) => text.split(part).length - 1
  const assertRules = (text) => {
    assert.equal(occurrences(text, `${RULES_OPEN}\n${ruleLine}`), 1, text)
    assert.ok(text.includes('host text'), text)
    assert.ok(!text.includes(FILE_RULE), text)
    assert.ok(!text.includes('ALWAYS ENFORCED'), text)
  }

  for (const [name, sessionFile] of [
    ['no session file', null],
    ['a damaged session file', '{ "golden_rules": ["cut'],
    ['no active task', {}]
  ])
    test(`Golden Rules: ${name} still gets the rules`, async () => {
      await withHost(sessionFile, async ({ call, state }) => {
        assertRules(await call())
        assert.deepEqual(state.calls[0], {
          namespace,
          trigger: 'golden_rules',
          stateless: true,
          whole_list: true
        })
      })
    })

  test('Golden Rules: an unchanged task frame still gets a corrected rule', async () => {
    await withHost(task, async ({ call, state }) => {
      const first = await call()
      assertRules(first)
      assert.ok(first.includes('[NeuroStrata Active Context]'), first)
      state.rules = [{ id: 'rule-1', text: 'Claim a task, then edit.' }]
      const next = await call()
      assert.ok(next.includes('  - rule-1 | Claim a task, then edit.\n'), next)
      assert.ok(!next.includes(RULE.text), next)
    })
  })

  test('Golden Rules: a list longer than a frame arrives whole on every call', async () => {
    await withHost(task, async ({ call, state }) => {
      state.rules = Array.from({ length: 12 }, (_, i) => ({
        id: `long-${i}`,
        text: `rule ${i} ${'w'.repeat(1000)} end ${i}.`
      }))
      for (let n = 0; n < 2; n++) {
        const text = await call()
        for (const { id, text: rule } of state.rules)
          assert.equal(occurrences(text, `  - ${id} | ${rule}\n`), 1, id)
        assert.ok(!text.includes('Not Shown'), text)
      }
    })
  })

  test('Golden Rules: the daemon down shows the held rules as possibly out of date, never on disk', async () => {
    await withHost(task, async ({ call, state, file }) => {
      await call()
      state.down = true
      const held = await call()
      assert.ok(
        held.includes(`${RULES_OPEN}\n${RULES_STALE_LINE}\n${ruleLine}`),
        held
      )
      assert.ok(!readFileSync(file, 'utf8').includes(RULE.text))
      state.down = false
      const back = await call()
      assertRules(back)
      assert.ok(!back.includes(RULES_STALE_LINE), back)
    })
  })

  test('Golden Rules: a daemon that never answers does not hold up the call', async () => {
    await withHost(task, async ({ call, state }) => {
      await call()
      state.stalled = true
      const started = performance.now()
      const held = await call()
      const took = performance.now() - started
      assert.ok(took < 2500, `took ${took} ms`)
      assert.ok(
        held.includes(`${RULES_OPEN}\n${RULES_STALE_LINE}\n${ruleLine}`),
        held
      )
      state.stalled = false
      state.rules = [{ id: 'rule-1', text: 'Claim a task, then edit.' }]
      const back = await call()
      assert.ok(back.includes('  - rule-1 | Claim a task, then edit.\n'), back)
      assert.ok(!back.includes(RULES_STALE_LINE), back)
    })
  })

  const frameOf = (text) => {
    const from = text.indexOf('[NeuroStrata Active Context]')
    const end = '[NeuroStrata End Active Context]'
    return from === -1 ? '' : text.slice(from, text.indexOf(end) + end.length)
  }
  // What Hermes and OpenClaw showed before the rules left the frame, without
  // the rule lines. Hermes and OpenClaw count the call as a turn.
  const rootsFrame = (turn) =>
    `[NeuroStrata Active Context] Namespace: ${namespace} | Active Task: - [-] | Epoch: 0 | Turn: ${turn}
[NeuroStrata Working Set]
[Root] file:src/a.ts | summary:file:src/a.ts | expand:neurostrata_memories_for_file
[NeuroStrata End Active Context]`
  const writeSession = (root, file, extra) =>
    writeFileSync(
      file,
      JSON.stringify({
        namespace,
        session_id: sessionId,
        golden_rules: [FILE_RULE],
        working_set: wsState(wsScope(root, { namespace, sessionId }), {
          roots: [wsNode('file:src/a.ts', 'file')]
        }),
        ...extra
      })
    )

  test('Golden Rules: working-set roots show without a task', async () => {
    await withHost({}, async ({ call, root, file }) => {
      writeSession(root, file, {})
      const text = await call()
      assertRules(text)
      const turn = /Turn: ([01])\n/.exec(text)?.[1]
      assert.equal(frameOf(text), rootsFrame(turn))
    })
  })

  test('Golden Rules: a bridge or a handoff alone shows the frame', async () => {
    for (const [extra, line] of [
      [{ conceptual_bridges: ['a bridge'] }, 'bridge:a bridge'],
      [{ handoff_note: 'Stopped at step 2.' }, 'Stopped at step 2.']
    ])
      await withHost(extra, async ({ call }) => {
        const text = await call()
        assertRules(text)
        assert.ok(frameOf(text).includes(line), text)
      })
  })

  test('Golden Rules: a frame that would be the header alone is not sent', async () => {
    for (const extra of [{}, { conceptual_bridges: [] }])
      await withHost(extra, async ({ call }) => {
        for (let n = 0; n < 2; n++) {
          const text = await call()
          assertRules(text)
          assert.equal(frameOf(text), '')
        }
      })
  })

  test('Golden Rules: the frame follows a finished task on the next call', async () => {
    await withHost(task, async ({ call, root, file }) => {
      writeSession(root, file, task)
      const first = frameOf(await call('turn-1'))
      assert.ok(first.includes('Active Task: task-rules [in_progress]'), first)
      assert.ok(first.includes('[Root] file:src/a.ts'), first)
      writeSession(root, file, {})
      const next = frameOf(await call('turn-2'))
      assert.equal(next, rootsFrame(/Turn: ([01])\n/.exec(next)?.[1]))
      writeSession(root, file, { working_set: undefined })
      const last = await call('turn-3')
      assertRules(last)
      assert.equal(frameOf(last), '')
    })
  })

  if (!promptIsTurn)
    test(
      turnTakesSlot
        ? 'a turn end with nothing to show records only what it did before'
        : "an OpenCode call with nothing to show leaves another session's working set as it is",
      async () => {
        await withHost({}, async ({ call, root, file }) => {
          const scope = wsScope(root, { namespace, sessionId: 'ses-claude' })
          const owned = {
            namespace,
            session_id: 'ses-claude',
            working_set: wsState(scope, {
              roots: [wsNode('file:src/a.ts', 'file')]
            })
          }
          // The first call queues its start report in the same file.
          await call('turn-0')
          for (const session of [
            owned,
            { ...owned, golden_rules: [FILE_RULE] },
            { namespace, session_id: 'ses-claude' }
          ]) {
            const before = JSON.stringify(session)
            writeFileSync(file, before)
            const text = await call(`turn-${Object.keys(session).length}`)
            assertRules(text)
            assert.equal(frameOf(text), '')
            const after = readFileSync(file, 'utf8')
            if (!turnTakesSlot) {
              assert.equal(after, before)
              continue
            }
            const { working_set: saved, ...rest } = JSON.parse(after)
            const { working_set: _held, ...others } = session
            assert.deepEqual(rest, others)
            assert.equal(saved.session_id, sessionId)
            assert.equal(saved.turn_seq, 1)
            assert.deepEqual(saved.roots, [])
          }
        })
      }
    )

  const timed = async (call) => {
    const started = performance.now()
    const text = await call()
    return { text, took: performance.now() - started }
  }

  test('Golden Rules: saved rules are shown without the daemon, until it answers', async () => {
    await withHost(savedRulesFile(namespace), async ({ call, daemon }) => {
      await daemon.stop()
      const first = await timed(call)
      assert.ok(first.text.includes('the saved rule'), first.text)
      assert.equal(first.text.split(RULES_STALE_LINE).length, 2)
      assert.ok(first.took < 1500, `took ${first.took} ms`)
      daemon.startIn(0)
      await new Promise((done) => setTimeout(done, 200))
      const next = (await timed(call)).text
      assert.ok(next.includes(RULE.text), next)
      assert.ok(!next.includes('the saved rule'), next)
      assert.ok(!next.includes(RULES_STALE_LINE), next)
    })
  })

  if (waitsForStart) {
    test('Golden Rules: the first call waits for a daemon that is starting', async () => {
      await withHost(task, async ({ call, daemon }) => {
        await daemon.stop()
        daemon.startIn(1500)
        // Two calls at once, as of a session and its title: both wait.
        const [first, second] = await Promise.all([call(), call()])
        assertRules(first)
        assertRules(second)
        assert.equal(await call(), first)
        await daemon.stop()
        const later = await timed(call)
        assert.ok(later.text.includes(RULES_STALE_LINE), later.text)
        assert.ok(later.took < 1000, `took ${later.took} ms`)
      })
    })

    test('Golden Rules: a first call that waited shows the handoff note too', async () => {
      await withHost(task, async ({ call, daemon, state }) => {
        state.reportReply = {
          ok: true,
          handoffs: [{ task_id: 't-1', note: 'stopped at the parser' }]
        }
        await daemon.stop()
        daemon.startIn(2500)
        const first = await call()
        assertRules(first)
        assert.equal(occurrences(first, 'stopped at the parser'), 1, first)
      })
    })

    test('Golden Rules: after the saved rules the first call with the daemon brings its rules and the handoff note', async () => {
      await withHost(savedRulesFile(namespace), async (h) => {
        h.state.rules = [RULE, { id: 'rule-2', text: 'for some readers only' }]
        h.state.reportReply = {
          ok: true,
          handoffs: [{ task_id: 't-1', note: 'stopped at the parser' }]
        }
        await h.daemon.stop()
        const { text: first, took } = await timed(h.call)
        assert.ok(first.includes('the saved rule'), first)
        assert.ok(took < 1500, `took ${took} ms`)
        assert.equal(await h.call(), first)
        // The call comes as soon as the daemon listens, before the next look.
        await h.daemon.listen()
        const next = await h.call()
        for (const { text } of h.state.rules)
          assert.equal(occurrences(next, text), 1, next)
        assert.equal(occurrences(next, 'stopped at the parser'), 1, next)
        assert.ok(!next.includes('the saved rule'), next)
        assert.ok(!next.includes(RULES_STALE_LINE), next)
        assert.equal(await h.call(), next)
        await new Promise((done) => setTimeout(done, 300))
        assert.equal(await h.call(), next)
        assert.equal(h.state.reports.length, 1)
      })
    })

    for (const ms of [2000, Infinity])
      test(`Golden Rules: a start report ${ms === Infinity ? 'never answered' : 'answered after 2 s'} holds up the first call once and no later one`, async () => {
        await withHost(savedRulesFile(namespace), async ({ call, state }) => {
          state.reportReply = {
            ok: true,
            handoffs: [{ task_id: 't-1', note: 'stopped at the parser' }]
          }
          state.reportTakesMs = ms
          const first = await timed(call)
          assert.ok(first.text.includes(RULE.text), first.text)
          assert.ok(first.took < 2400, `took ${first.took} ms`)
          for (let i = 0; i < 4; i++) {
            const { text, took } = await timed(call)
            assert.equal(text, first.text)
            assert.ok(took < 700, `call ${i + 2} took ${took} ms`)
          }
          state.reportTakesMs = 0
          let last = ''
          for (let i = 0; i < 20 && !last.includes('stopped at'); i++) {
            await new Promise((done) => setTimeout(done, 200))
            last = await call()
          }
          assert.equal(occurrences(last, 'stopped at the parser'), 1, last)
          assert.equal(await call(), last)
        })
      })

    for (const saved of [true, false])
      test(`Golden Rules: a daemon that needs more than the 5 s wait still brings the handoff note with its first answer, ${saved ? 'with' : 'without'} saved rules`, async () => {
        const file = savedRulesFile(namespace, {
          ...task,
          session_id: sessionId,
          ...(saved ? {} : { golden_rules: [] })
        })
        await withHost(file, async ({ call, daemon, state, file: path }) => {
          state.reportReply = {
            ok: true,
            handoffs: [{ task_id: 't-1', note: 'stopped at the parser' }]
          }
          await daemon.stop()
          await call()
          await new Promise((done) => setTimeout(done, saved ? 6000 : 1000))
          assert.ok((await timed(call)).took < 1000)
          // Another process of this host left its start in the queue.
          const queue = () => JSON.parse(readFileSync(path, 'utf8'))
          const before = queue()
          const [own] = before.pending_events
          const other = structuredClone(own)
          other.id = other.body.event_id = 'other-start'
          other.body.session_id = 'ses-other'
          before.pending_events.unshift(other)
          writeFileSync(path, JSON.stringify(before))
          state.down = true
          await daemon.listen()
          await call()
          assert.equal(state.reports.length, 0, 'sent before an answer')
          state.down = false
          const first = await call()
          assert.equal(occurrences(first, RULE.text), 1, first)
          assert.equal(occurrences(first, 'stopped at the parser'), 1, first)
          state.calls.length = 0
          assert.equal(await call(), first)
          assert.equal(await call(), first)
          assert.equal(state.calls.length, 2)
          assert.deepEqual(
            state.reports.map((report) => report.session_id),
            [sessionId]
          )
          assert.deepEqual(
            queue().pending_events.map((entry) => entry.id),
            ['other-start']
          )
        })
      })

    for (const [name, file] of NOTHING_SAVED)
      test(`Golden Rules: ${name} keeps the wait for a starting daemon`, async () => {
        await withHost(file(namespace), async ({ call, daemon, state }) => {
          await daemon.stop()
          daemon.startIn(1500)
          const first = await call()
          assert.equal(occurrences(first, RULE.text), 1, first)
          assert.ok(!first.includes(RULES_STALE_LINE), first)
          assert.equal(state.reports.length, 1)
        })
      })

    test('Golden Rules: a daemon that never starts holds up the first call only', async () => {
      await withHost(task, async ({ call, daemon }) => {
        await daemon.stop()
        const first = await timed(call)
        assert.ok(first.text.includes(RULES_FAILED_LINE), first.text)
        assert.ok(first.took > 4500 && first.took < 7000, `${first.took} ms`)
        const second = await timed(call)
        assert.ok(second.text.includes(RULES_FAILED_LINE), second.text)
        assert.ok(second.took < 1000, `took ${second.took} ms`)
      })
    })

    test('Golden Rules: a daemon that stops after an answer holds up no call', async () => {
      await withHost(task, async ({ call, daemon }) => {
        assertRules(await call())
        await daemon.stop()
        const held = await timed(call)
        assert.ok(held.text.includes(RULES_STALE_LINE), held.text)
        assert.ok(held.took < 1000, `took ${held.took} ms`)
      })
    })

    test('Golden Rules: a daemon frozen from the start keeps the short limit', async () => {
      await withHost(task, async ({ call, state }) => {
        state.stalled = true
        const first = await timed(call)
        assert.ok(first.text.includes(RULES_FAILED_LINE), first.text)
        assert.ok(first.took < 4000, `took ${first.took} ms`)
      })
      await withHost(savedRulesFile(namespace), async ({ call, state }) => {
        state.stalled = true
        const first = await timed(call)
        assert.ok(first.text.includes('the saved rule'), first.text)
        assert.ok(first.took < 4000, `took ${first.took} ms`)
      })
    })
  }

  test('Golden Rules: the daemon down from the start shows the failure line', async () => {
    await withHost(task, async ({ call, state }) => {
      state.down = true
      const text = await call()
      assert.ok(text.includes(`${RULES_OPEN}\n${RULES_FAILED_LINE}\n`), text)
      assert.ok(!text.includes(FILE_RULE), text)
    })
  })

  test('Golden Rules: a project without rules gets no block', async () => {
    await withHost(task, async ({ call, state }) => {
      state.rules = []
      const text = await call()
      assert.ok(text.includes('host text'), text)
      assert.ok(!text.includes(RULES_OPEN), text)
    })
  })
}

/** What the daemon counts for a rule: its text, and with `max_bytes` also the
 *  id and 8 bytes for the line around them. */
const ruleBytes = (rule, limited) =>
  Buffer.byteLength(rule.text) + (limited ? Buffer.byteLength(rule.id) + 8 : 0)

/** The daemon's record of which context holds which rule: `answer(args)` is
 *  its reply to a context_plan call. A pending rule is not owed until it is
 *  given back; `settled` lists the requests that were settled. */
export function trackedRules(rules) {
  const state = {
    rules,
    calls: [],
    recorded: [],
    settled: [],
    givenBack: [],
    held: new Map(),
    // Sessions whose end was applied, until their next start or compaction.
    ended: new Set(),
    // Ends applied so far, by session and event id.
    pastEnds: new Set(),
    // An older daemon ignores `skip`.
    knowsSkip: true,
    // An older daemon refuses `whole_list` without `stateless`.
    tracksWholeList: true,
    // A daemon that ignores `whole_list` sends a first batch.
    knowsWholeList: true
  }
  /** The daemon starts the session's record over, its subagents' too. */
  state.reset = (sessionId) => {
    for (const key of [...state.held.keys()])
      if (key.startsWith(`${sessionId}|`)) state.held.delete(key)
  }
  state.answer = (args) => {
    if (!state.knowsWholeList) args = { ...args, whole_list: undefined }
    const rulesCall = args.trigger === 'golden_rules'
    const limit = args.max_bytes
    // Refused before anything in the call is applied.
    if (
      rulesCall &&
      ((limit !== undefined &&
        (args.whole_list || !(limit >= 1 && limit <= 6500))) ||
        (args.whole_list &&
          (args.stateless ? args.skip : !state.tracksWholeList)))
    )
      return { ok: false, trigger: 'golden_rules', give_backs_applied: false }
    const opened = !args.stateless && !!args.session_id?.trim()
    // After its end a session holds nothing and nothing is recorded for it.
    const tracked = opened && !state.ended.has(args.session_id)
    const key = `${args.session_id}|${args.agent_id ?? ''}`
    const held = state.held.get(key) ?? new Map()
    state.held.set(key, held)
    for (const id of args.forget_request ?? []) {
      state.givenBack.push(id)
      for (const [rule, requests] of held) {
        requests.delete(id)
        if (id === '*' || requests.size === 0) held.delete(rule)
      }
    }
    state.settled.push(...(args.settled ?? []))
    // A settlement reaches only its own context's requests.
    for (const requests of held.values())
      for (const id of args.settled ?? [])
        if (requests.has(id)) requests.set(id, true)
    if (!rulesCall) return { files: [] }
    if (args.give_back_only)
      return {
        ok: true,
        trigger: 'golden_rules',
        golden_rules: [],
        not_shown: [],
        give_backs_applied: true
      }
    state.calls.push(args)
    const keyOf = (rule) => `${rule.id}#${rule.text}`
    // A rule changed back to an earlier text is owed again.
    if (!args.stateless)
      for (const rule of state.rules)
        for (const key of [...held.keys()])
          if (key.startsWith(`${rule.id}#`) && key !== keyOf(rule))
            held.delete(key)
    // As in the daemon, a pending request holds nothing until it is settled.
    const isHeld = (rule) =>
      !args.whole_list &&
      [...(held.get(keyOf(rule))?.values() ?? [])].includes(true)
    const max = args.max_bytes
    const chosen = []
    const notShown = []
    let used = 0
    for (const rule of state.rules) {
      if (tracked && isHeld(rule)) continue
      if (state.knowsSkip && args.skip?.includes(rule.id)) {
        notShown.push({ id: rule.id })
        continue
      }
      const size = ruleBytes(rule, max !== undefined)
      const first = max === undefined && chosen.length === 0
      if (args.whole_list || first || used + size <= (max ?? 6500)) {
        chosen.push(rule)
        used += size
      } else notShown.push({ id: rule.id })
    }
    if (tracked && chosen.length > 0) state.recorded.push(args.request_id)
    if (tracked)
      for (const rule of chosen)
        held.set(
          keyOf(rule),
          (held.get(keyOf(rule)) ?? new Map()).set(
            args.request_id,
            !args.pending
          )
        )
    if (tracked && !args.pending) state.settled.push(args.request_id)
    return {
      ok: true,
      trigger: 'golden_rules',
      golden_rules: chosen.map((rule) => ({ ...rule, memory_type: 'rule' })),
      not_shown: notShown,
      give_backs_applied: opened,
      tracked,
      ...(args.whole_list ? { whole_list: true } : {})
    }
  }
  return state
}

const NO_CLAIM = 'session not evidenced in reporting folder'
/** The reasons that refuse only the claim part of a report. */
const CLAIM_REFUSED = [
  NO_CLAIM,
  'caller is not authorized for this session event'
]

/** The daemon's reply to a session report, and what the report does to the
 *  record. Without `state.holdsClaim` the session holds no claim. A daemon
 *  with `state.oldCompact` starts nothing over for a compaction it skips.
 *  A report of a session in `state.failing` fails; `state.reportReply` answers
 *  in place of all that. */
export function answerReport(state, report) {
  const { kind, reason, session_id: sessionId, recall_only: only } = report
  const resets =
    kind === 'compact' ||
    (kind === 'start' && ['startup', 'clear', 'compact'].includes(reason))
  const claimless =
    !only && !state.holdsClaim && (kind === 'compact' || kind === 'end')
  const reply =
    state.reportReply ??
    (state.failing?.has(sessionId)
      ? { ok: false, skipped: 'busy', error: 'busy' }
      : null) ??
    (only
      ? { ok: true, recall_only: true }
      : claimless
        ? { ok: true, skipped: NO_CLAIM }
        : { ok: true })
  // An error without `skipped` comes from a report that was partly applied.
  const refused =
    reply.skipped &&
    (!CLAIM_REFUSED.includes(reply.skipped) ||
      kind !== 'compact' ||
      state.oldCompact)
  if (resets && !refused) state.reset(sessionId)
  if (kind === 'end' && !reply.skipped) {
    // A copy that comes after a resume must not end the session again.
    const end = `${sessionId}|${report.event_id}`
    if (!report.event_id || !state.pastEnds.has(end)) state.ended.add(sessionId)
    state.pastEnds.add(end)
  } else if ((resets || kind === 'start') && !refused)
    state.ended.delete(sessionId)
  return reply
}

const RULE = { id: 'rule-1', text: 'claim a task first' }
const FILE_RULE = 'a rule only the session file has'

/** Runs hooks of `runner(root)`, each in its own process, against a stub daemon
 *  that keeps the record of `trackedRules([RULE])`. `event`, `env`: see
 *  `hookRunnerRulesTests`. `parse` reads what a hook printed. */
export function hookRunnerHost({
  runner,
  event,
  env = () => ({}),
  parse = JSON.parse
}) {
  return async function withHooks(run) {
    const state = trackedRules([RULE])
    state.log = []
    state.reports = []
    const server = http.createServer((req, res) => {
      if (refusedGet(req, res)) return
      let raw = ''
      req.on('data', (chunk) => (raw += chunk))
      req.on('end', async () => {
        if (refusedToken(state, req, res)) return
        const report = sessionReportCall(raw)
        const rpc = JSON.parse(raw)
        const args = rpc.params?.arguments ?? {}
        if (report) state.log.push('report')
        state.asked?.push(report ? 'report' : (args.trigger ?? 'other'))
        if (state.stalled && args.trigger === 'golden_rules')
          state.log.push('rules')
        if (args.trigger === 'golden_rules' && state.stallRules) {
          state.answer(args)
          state.stalled = true
          return
        }
        if (args.trigger === 'golden_rules' && state.rulesAnswers-- === 0)
          state.stalled = true
        if (state.stalled || (report && state.stallReports)) return
        const listing = rpc.params?.name === 'neurostrata_task_list'
        if (listing && state.stallListing) return
        // Only a listing with briefs searches, so only that one is slow.
        if (listing && args.include_prompt_injection && state.listingTakesMs)
          await new Promise((done) => setTimeout(done, state.listingTakesMs))
        if (args.trigger === 'golden_rules' && state.rulesTakeMs)
          await new Promise((done) => setTimeout(done, state.rulesTakeMs))
        if (state.stallUntracked && args.stateless && args.whole_list) return
        if (report && state.dropReports > 0) {
          state.dropReports--
          return
        }
        if (state.awayUntilRules) {
          if (args.trigger === 'golden_rules' && !args.give_back_only)
            state.awayUntilRules = false
          res.writeHead(503)
          res.end()
          return
        }
        const takes = report && state.reportMs?.[report.report.kind]
        if (takes === Infinity) return
        if (takes) await new Promise((done) => setTimeout(done, takes))
        if (report) state.reports.push(report.report)
        const reportReply = report && answerReport(state, report.report)
        const name = rpc.params?.name
        if (args.trigger === 'golden_rules') state.log.push('rules')
        if (args.settled) state.log.push('settled')
        const body =
          name === 'neurostrata_context_plan'
            ? state.answer(args)
            : name === 'neurostrata_guard_validate'
              ? (state.guard ?? { verdict: { bucket: 'Pass' } })
              : name === 'neurostrata_task_list'
                ? (state.listing ?? { tasks: [] })
                : { tasks: [] }
        const failing = report && state.failing?.has(report.report.session_id)
        if (failing && state.failsAfterMs)
          await new Promise((done) => setTimeout(done, state.failsAfterMs))
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(
          JSON.stringify(
            report
              ? sessionReportReply(report.id, reportReply)
              : {
                  jsonrpc: '2.0',
                  id: rpc.id,
                  result: toolCallResult(body)
                }
          )
        )
      })
    })
    await new Promise((done) => server.listen(0, '127.0.0.1', done))
    const daemon = daemonSwitch(server)
    const root = canonicalTempDir('ns-hook-rules-')
    const sessionFile = join(root, '.NeuroStrata', 'active_session.json')
    try {
      mkdirSync(join(root, '.git'))
      writeMarker(root, 'hook-rules')
      writeFileSync(
        join(root, '.NeuroStrata', 'neurostrata-plugin.json'),
        JSON.stringify({
          endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
          bearerToken: 'tok',
          strictMode: true
        })
      )
      const script = runner(root)
      const hook = (
        name,
        extra = {},
        { closeStdout = false, hookEnv = {}, use = script } = {}
      ) =>
        new Promise((done, fail) => {
          const childEnv = { ...process.env }
          for (const key of [
            'NEUROSTRATA_NAMESPACE',
            'NEUROSTRATA_HOOK_EVENT',
            'CLAUDE_PROJECT_DIR',
            'CLAUDE_PID'
          ])
            delete childEnv[key]
          const child = spawn(process.execPath, [use], {
            cwd: root,
            env: { ...childEnv, ...env(name), ...hookEnv },
            stdio: ['pipe', 'pipe', 'pipe']
          })
          let stdout = ''
          let stderr = ''
          if (closeStdout) child.stdout.destroy()
          else child.stdout.on('data', (chunk) => (stdout += chunk))
          child.stderr.on('data', (chunk) => (stderr += chunk))
          child.on('error', fail)
          child.on('close', () => {
            if (closeStdout) return done(undefined)
            try {
              done(parse(stdout))
            } catch {
              fail(new Error(`not JSON: ${stdout}; stderr: ${stderr}`))
            }
          })
          child.stdin.end(
            JSON.stringify({ cwd: root, ...event(name, root), ...extra })
          )
        })
      await run({ state, daemon, hook, sessionFile, root })
    } finally {
      void daemon.stop()
      rmSync(root, { recursive: true, force: true })
    }
  }
}

/**
 * What every per-hook runner must do with the daemon's rules, each hook in a
 * process of its own. `runner(root)` is the script to run. `event(name,
 * extra)` is the hook input as the host spells it, for `SessionStart`,
 * `PostToolUse`, `PreToolUse` and, with `prompt`, `UserPromptSubmit`; `env`
 * adds to the runner's environment. `text(reply)` is what the model sees.
 * `longRule`: whether a
 * 9,000-byte rule arrives `whole` or, over the host's known limit, is `named`.
 * `launch`: the host runs a hook when a subagent starts.
 */
export function hookRunnerRulesTests({
  label,
  runner,
  event,
  env = () => ({}),
  text = (reply) => reply.hookSpecificOutput?.additionalContext ?? '',
  prompt = true,
  preTool = true,
  longRule = 'whole',
  launch = false,
  // The host starts its MCP server, and so the daemon, beside this hook.
  waitsForStart = false,
  // A resumed session has the text of its start hook back.
  resumeKeepsText = true,
  // The start asks for no rules once nothing was answered in time.
  oneDeadline = false
}) {
  const withHooks = hookRunnerHost({ runner, event, env })

  test(`${label}: a rule is sent once, then left out, across two hook processes`, () =>
    withHooks(async ({ state, hook }) => {
      // No session file and no active task.
      const shown = text(await hook('PostToolUse'))
      const once = "the daemon's rule is shown once"
      assert.equal(shown.split(RULE.text).length, 2, `${once}: ${shown}`)
      assert.equal(state.calls[0].reports_resets, true)
      assert.equal(state.calls[0].pending, true)
      assert.deepEqual(state.settled, [state.calls[0].request_id])
      assert.ok(!text(await hook('PostToolUse')).includes(RULE.text))
      state.rules = [{ id: 'rule-1', text: 'the corrected rule' }]
      const name = prompt ? 'UserPromptSubmit' : 'PostToolUse'
      assert.ok(text(await hook(name)).includes('the corrected rule'))
      assert.equal(state.settled.length, 2)
      assert.deepEqual(state.givenBack, [])
    }))

  test(`${label}: startup, clear and compact send the wildcard; resume ${resumeKeepsText ? 'does not' : 'does too'}`, () =>
    withHooks(async ({ state, hook }) => {
      for (const source of ['startup', 'clear', 'compact']) {
        const shown = text(await hook('SessionStart', { source }))
        assert.ok(shown.includes(RULE.text), `${source}: ${shown}`)
        assert.equal(state.givenBack.splice(0).join(), '*', source)
      }
      const order = state.log.slice(0, state.log.indexOf('settled') + 1)
      assert.deepEqual([...new Set(order)], ['report', 'rules', 'settled'])
      const resumed = text(await hook('SessionStart', { source: 'resume' }))
      assert.equal(resumed.includes(RULE.text), !resumeKeepsText)
      assert.deepEqual(state.givenBack, resumeKeepsText ? [] : ['*'])
      assert.equal(
        state.reports.at(-1).reason,
        resumeKeepsText ? 'resume' : 'startup'
      )
      assert.equal(state.settled.length, resumeKeepsText ? 3 : 4)
    }))

  test(`${label}: a 9,000-byte rule is ${longRule === 'whole' ? 'sent whole, once' : 'named and stays owed'}`, () =>
    withHooks(async ({ state, hook }) => {
      state.rules = [
        { id: 'long-1', text: 'x'.repeat(9000) },
        { id: 'long-2', text: 'y'.repeat(9000) }
      ]
      const shown = [
        text(await hook('PostToolUse')),
        text(await hook('PostToolUse')),
        text(await hook('PostToolUse'))
      ]
      if (longRule === 'named') {
        for (const each of shown) {
          assert.match(
            each,
            /long-1,long-2 .*read it with neurostrata_get_memory/
          )
          assert.ok(!/xxx|yyy/.test(each))
        }
        assert.deepEqual(state.settled, [])
        assert.deepEqual(state.givenBack, state.recorded)
        return
      }
      const all = shown.join('')
      assert.ok(shown[0].includes(`| ${'x'.repeat(9000)}\n`))
      assert.ok(shown[1].includes(`| ${'y'.repeat(9000)}\n`))
      assert.equal(all.split('x'.repeat(9000)).length, 2)
      assert.equal(all.split('y'.repeat(9000)).length, 2)
      assert.deepEqual(state.settled, state.recorded)
      assert.deepEqual(state.givenBack, [])
    }))

  test(`${label}: two rules that each fill a hook arrive on two different hooks`, () =>
    withHooks(async ({ state, hook }) => {
      state.rules = [
        { id: 'long-1'.padEnd(36, '-'), text: 'x'.repeat(7300) },
        { id: 'long-2'.padEnd(36, '-'), text: 'y'.repeat(7300) }
      ]
      // The first one carries the task frame too.
      const shown = []
      for (let i = 0; i < 4; i++) shown.push(text(await hook('PostToolUse')))
      const [first, second] = state.rules.map(({ text: rule }) => {
        const on = shown.flatMap((each, i) =>
          Array(each.split(`| ${rule}\n`).length - 1).fill(i)
        )
        assert.equal(on.length, 1, `${rule[0]} on hooks ${on}`)
        return on[0]
      })
      assert.notEqual(first, second)
    }))

  test(`${label}: a rule changed back to an earlier text is sent again`, () =>
    withHooks(async ({ state, hook }) => {
      for (const changed of [RULE.text, 'the corrected rule', RULE.text]) {
        state.rules = [{ ...RULE, text: changed }]
        assert.ok(text(await hook('PostToolUse')).includes(changed))
        assert.ok(!text(await hook('PostToolUse')).includes(changed))
      }
    }))

  test(`${label}: a compaction while the daemon hangs is made up for by the next hook`, () =>
    withHooks(async ({ state, hook }) => {
      assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
      state.stalled = true
      const start = text(await hook('SessionStart', { source: 'compact' }))
      assert.match(start, /Golden Rules could not be loaded/)
      state.stalled = false
      assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
      assert.ok(!text(await hook('PostToolUse')).includes(RULE.text))
    }))

  test(`${label}: a compaction reported 11 minutes late still brings the rule back`, () =>
    withHooks(async ({ state, hook, sessionFile }) => {
      assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
      state.stalled = true
      await hook('SessionStart', { source: 'compact' })
      const session = JSON.parse(readFileSync(sessionFile, 'utf8'))
      assert.equal(session.pending_events.length, 1)
      for (const queued of session.pending_events) {
        queued.at -= 11 * 60 * 1000
        queued.body.occurred_at = new Date(queued.at).toISOString()
      }
      writeFileSync(sessionFile, JSON.stringify(session))
      state.stalled = false
      assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
      assert.equal(state.reports.at(-1).recall_only, true)
      assert.ok(!text(await hook('PostToolUse')).includes(RULE.text))
    }))

  for (const queued of [false, true])
    for (const name of ['UserPromptSubmit', 'PostToolUse', 'PreToolUse'])
      if (name === 'PostToolUse' || (name === 'PreToolUse' ? preTool : prompt))
        test(`${label}: a ${name} while the daemon hangs waits once${queued ? ', a queued start report too' : ''}, and the rule comes with a later hook`, () =>
          withHooks(async ({ state, hook }) => {
            const denies = name === 'PreToolUse'
            // As after a session start in the same outage.
            if (queued) {
              state.stalled = true
              await hook('SessionStart', { source: 'compact' })
              state.log.length = 0
            }
            // The rules call is recorded, but its answer never arrives.
            state.stalled = denies || queued
            state.stallRules = !state.stalled
            const file = { path: 'a.txt', file_path: 'a.txt', new_string: 'x' }
            const started = performance.now()
            await hook(
              name,
              denies ? { tool_name: 'Edit', tool_input: file } : {}
            )
            const took = performance.now() - started
            if (denies)
              assert.ok(!state.log.includes('rules'), 'asked after all')
            else assert.ok(took < 2000, `took ${took} ms`)
            assert.equal(state.recorded.length, denies || queued ? 0 : 1)
            state.stalled = state.stallRules = false
            assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
          }))

  // Copilot CLI's start (resumeKeepsText false) has no limit.
  if (resumeKeepsText)
    test(`${label}: a clear without room for rules, its report skipped, still resets the record`, () =>
      withHooks(async ({ state, hook }) => {
        assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
        state.reportReply = {
          ok: true,
          skipped: 'the session file could not be read',
          handoffs: [{ task_id: 't-1', note: 'h'.repeat(20000) }]
        }
        const start = text(await hook('SessionStart', { source: 'clear' }))
        assert.ok(start.includes('h'.repeat(20000)))
        assert.ok(!start.includes(RULE.text))
        assert.equal(state.calls.length, 1)
        assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
        assert.ok(!text(await hook('PostToolUse')).includes(RULE.text))
      }))

  if (!resumeKeepsText) {
    test(`${label}: a resume brings the rule, the frame and the handoff note again, each once`, () =>
      withHooks(async ({ state, hook, sessionFile }) => {
        writeFileSync(
          sessionFile,
          JSON.stringify({
            namespace: 'hook-rules',
            task_id: 'task-1',
            status: 'in_progress'
          })
        )
        state.reportReply = {
          ok: true,
          handoffs: [{ task_id: 't-1', note: 'stopped at the parser' }]
        }
        for (const source of ['new', 'resume']) {
          const shown = text(await hook('SessionStart', { source }))
          for (const part of [
            RULE.text,
            '[NeuroStrata Active Context]',
            'stopped at the parser'
          ])
            assert.equal(shown.split(part).length, 2, `${source}: ${shown}`)
          assert.equal(text(await hook('PostToolUse')), '')
        }
      }))

    test(`${label}: a resume whose report was skipped and whose ask gets no answer still resets the record`, () =>
      withHooks(async ({ state, hook }) => {
        assert.ok(text(await hook('SessionStart')).includes(RULE.text))
        assert.equal(text(await hook('PostToolUse')), '')
        state.reportReply = {
          ok: true,
          skipped: 'the session file could not be read'
        }
        state.stallRules = true
        const started = performance.now()
        await hook('SessionStart', { source: 'resume' })
        const took = performance.now() - started
        assert.ok(took < 3700, `took ${took} ms`)
        state.stalled = state.stallRules = false
        assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
      }))

    test(`${label}: a resume while the daemon hangs is made up for by the next hook`, () =>
      withHooks(async ({ state, hook }) => {
        assert.ok(text(await hook('SessionStart')).includes(RULE.text))
        state.stalled = true
        await hook('SessionStart', { source: 'resume' })
        state.stalled = false
        assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
      }))
  }

  const timed = async (hook, name, extra) => {
    const started = performance.now()
    const shown = text(await hook(name, extra))
    return { shown, took: performance.now() - started }
  }

  if (waitsForStart) {
    test(`${label}: a session start waits for a daemon that is starting`, () =>
      withHooks(async ({ state, daemon, hook }) => {
        await daemon.stop()
        daemon.startIn(2500)
        const shown = text(await hook('SessionStart'))
        assert.equal(shown.split(RULE.text).length, 2, shown)
        assert.ok(!shown.includes('could not be loaded'), shown)
        assert.ok(!text(await hook('PostToolUse')).includes(RULE.text))
        assert.equal(state.settled.length, 1)
      }))

    const handoffs = [{ task_id: 't-1', note: 'stopped at the parser' }]
    const notes = (shown) => shown.split('stopped at the parser').length - 1

    // A first start ever: the daemon writes its token file before it listens.
    test(`${label}: a session start reads a token file that appears while it waits`, () =>
      withHooks(async ({ state, daemon, hook, root }) => {
        const file = join(root, '.NeuroStrata', 'neurostrata-plugin.json')
        const { bearerToken, ...config } = JSON.parse(
          readFileSync(file, 'utf8')
        )
        const tokenFile = join(root, 'daemon.token')
        writeFileSync(file, JSON.stringify({ ...config, tokenFile }))
        state.token = bearerToken
        state.reportReply = { ok: true, handoffs }
        await daemon.stop()
        daemon.startIn(2500)
        setTimeout(() => writeFileSync(tokenFile, `${bearerToken}\n`), 2000)
        const shown = text(await hook('SessionStart'))
        assert.equal(shown.split(RULE.text).length, 2, shown)
        assert.equal(notes(shown), 1, shown)
        assert.equal(state.reports.length, 1)
      }))

    test(`${label}: a session start that waited shows the rule and the handoff note, each once`, () =>
      withHooks(async ({ state, daemon, hook }) => {
        state.reportReply = { ok: true, handoffs }
        await daemon.stop()
        daemon.startIn(2500)
        const shown = text(await hook('SessionStart'))
        assert.equal(shown.split(RULE.text).length, 2, shown)
        assert.equal(notes(shown), 1, shown)
        assert.deepEqual(
          state.reports.map((report) => report.kind),
          ['start']
        )
      }))

    test(`${label}: after the saved rules the first hook with the daemon brings its rules and the handoff note, once`, () =>
      withHooks(async ({ state, daemon, hook, sessionFile }) => {
        save(sessionFile)
        state.rules = [RULE, { id: 'rule-2', text: 'for some readers only' }]
        state.reportReply = { ok: true, handoffs }
        await daemon.stop()
        const { shown: start, took } = await timed(hook, 'SessionStart')
        assert.ok(start.includes('the saved rule') && isStale(start), start)
        assert.ok(took < startMs, `took ${took} ms`)
        await daemon.listen()
        const shown = text(
          await hook(prompt ? 'UserPromptSubmit' : 'PostToolUse')
        )
        for (const rule of state.rules)
          assert.equal(shown.split(rule.text).length, 2, shown)
        assert.equal(notes(shown), 1, shown)
        assert.ok(!shown.includes('the saved rule'), shown)
        assert.ok(!shown.includes(RULES_STALE_LINE), shown)
        const later = text(await hook('PostToolUse'))
        assert.equal(notes(later), 0, later)
        assert.ok(!later.includes(RULE.text), later)
        assert.equal(state.reports.length, 1)
      }))

    for (const [name, file] of NOTHING_SAVED)
      test(`${label}: ${name} keeps the wait for a starting daemon`, () =>
        withHooks(async ({ state, daemon, hook, sessionFile }) => {
          const saved = file('hook-rules')
          if (saved === null) rmSync(sessionFile, { force: true })
          else writeFileSync(sessionFile, saved)
          state.reportReply = { ok: true, handoffs }
          await daemon.stop()
          daemon.startIn(1500)
          const shown = text(await hook('SessionStart'))
          assert.equal(shown.split(RULE.text).length, 2, shown)
          assert.equal(notes(shown), 1, shown)
          assert.ok(!shown.includes(RULES_STALE_LINE), shown)
        }))

    // The daemon takes longer over its first report than the report may take.
    // The start then shows the rules, untracked; the next hook sends the report
    // again and brings the note, and the rules once more.
    const lateStart = async ({ state, hook }) => {
      state.dropReports = 1
      const shown = text(await hook('SessionStart'))
      for (const { text: rule } of state.rules)
        assert.ok(shown.includes(rule), shown)
      assert.equal(notes(shown), 0, shown)
      return text(await hook(prompt ? 'UserPromptSubmit' : 'PostToolUse'))
    }

    test(`${label}: a note that only the rules call brings is shown after the rules, once`, () =>
      withHooks(async (h) => {
        h.state.reportReply = { ok: true, handoffs }
        const shown = await lateStart(h)
        assert.equal(notes(shown), 1, shown)
        assert.equal(shown.split(RULE.text).length, 2, shown)
        assert.ok(
          shown.indexOf(RULE.text) < shown.indexOf(handoffs[0].note),
          shown
        )
        assert.equal(notes(text(await h.hook('PostToolUse'))), 0)
        assert.equal(h.state.reports.length, 1)
      }))

    test(`${label}: such a note is shown in a project without rules too`, () =>
      withHooks(async (h) => {
        h.state.rules = []
        h.state.reportReply = { ok: true, handoffs }
        const shown = await lateStart(h)
        assert.equal(notes(shown), 1, shown)
      }))

    test(`${label}: a queued start that is answered slowly still shows its note, once`, () =>
      withHooks(async ({ state, hook }) => {
        state.stalled = true
        await hook('SessionStart')
        Object.assign(state, {
          stalled: false,
          reportReply: { ok: true, handoffs },
          reportMs: { start: 1000 }
        })
        const started = performance.now()
        const shown = text(await hook('PostToolUse'))
        const took = performance.now() - started
        assert.equal(notes(shown), 1, shown)
        assert.ok(shown.includes(RULE.text), shown)
        assert.ok(took < 2300, `took ${took} ms`)
        assert.equal(notes(text(await hook('PostToolUse'))), 0)
      }))

    // As after /clear: the end of the session goes out before its start.
    test(`${label}: a note is shown when its start waits behind a slow end`, () =>
      withHooks(async ({ state, hook }) => {
        state.stalled = true
        await hook('SessionEnd')
        await hook('SessionStart')
        Object.assign(state, {
          stalled: false,
          reportReply: { ok: true, handoffs },
          reportMs: { end: 900 }
        })
        const started = performance.now()
        const shown = text(await hook('PostToolUse'))
        const took = performance.now() - started
        assert.equal(notes(shown), 1, shown)
        assert.ok(shown.includes(RULE.text), shown)
        assert.ok(took < 2300, `took ${took} ms`)
        assert.equal(notes(text(await hook('PostToolUse'))), 0)
      }))

    if (label === 'claude' || label === 'codex')
      test(`${label}: a note survives another session's hook and is shown by its own, once`, () =>
        withHooks(async ({ state, hook }) => {
          state.stalled = true
          await hook('SessionStart')
          Object.assign(state, {
            stalled: false,
            reportReply: { ok: true, handoffs }
          })
          const other = { session_id: 'ses-other' }
          const beside = text(await hook('UserPromptSubmit', other))
          assert.equal(notes(beside), 0, beside)
          assert.ok(beside.includes(RULE.text), beside)
          const shown = text(await hook('UserPromptSubmit'))
          assert.equal(notes(shown), 1, shown)
          assert.equal(notes(text(await hook('PostToolUse'))), 0)
          assert.equal(state.reports.length, 1)
        }))

    // Copilot CLI's start (resumeKeepsText false) has no limit.
    if (resumeKeepsText)
      test(`${label}: such a note without room is named, and the rules stay whole`, () =>
        withHooks(async (h) => {
          const note = 'n'.repeat(20_000)
          h.state.reportReply = {
            ok: true,
            handoffs: [{ task_id: 't-1', note }]
          }
          const shown = await lateStart(h)
          assert.equal(shown.split(RULE.text).length, 2, shown)
          assert.ok(!shown.includes('nnn'), shown)
          assert.match(shown, /neurostrata_task_get: t-1$/)
        }))

    test(`${label}: a daemon that answers only after the reply leaves the note to the next hook`, () =>
      withHooks(async ({ state, hook }) => {
        state.reportReply = { ok: true, handoffs }
        state.awayUntilRules = true
        const start = text(await hook('SessionStart'))
        assert.ok(start.includes(RULES_FAILED_LINE), start)
        const next = text(await hook('PostToolUse'))
        assert.equal(notes(start) + notes(next), 1, `${start}\n---\n${next}`)
        assert.ok(next.includes(RULE.text), next)
      }))

    if (preTool)
      test(`${label}: a daemon that starts after the session start still brings the handoff note`, () =>
        withHooks(async ({ state, daemon, hook }) => {
          state.reportReply = { ok: true, handoffs }
          await daemon.stop()
          assert.equal(notes(text(await hook('SessionStart'))), 0)
          daemon.startIn(0)
          await new Promise((done) => setTimeout(done, 100))
          const call = {
            tool_name: 'mcp__neurostrata__neurostrata_get_snapshot',
            tool_input: { namespace: 'hook-rules' }
          }
          assert.equal(notes(text(await hook('PreToolUse', call))), 1)
          assert.equal(notes(text(await hook('PreToolUse', call))), 0)
        }))

    test(`${label}: a daemon that listens late and then hangs stays inside 20 s`, () =>
      withHooks(async ({ state, daemon, hook }) => {
        state.stalled = true
        await daemon.stop()
        daemon.startIn(4000)
        const { shown, took } = await timed(hook, 'SessionStart')
        assert.ok(shown.includes(RULES_FAILED_LINE), shown)
        assert.ok(took < 20_000, `took ${took} ms`)
      }))

    test(`${label}: a daemon that never starts holds up the session start only`, () =>
      withHooks(async ({ daemon, hook }) => {
        await daemon.stop()
        const start = await timed(hook, 'SessionStart')
        assert.equal(start.shown.split(RULES_FAILED_LINE).length, 2)
        assert.ok(start.took > 4500 && start.took < 8000, `${start.took} ms`)
        const names = ['PostToolUse']
        if (prompt) names.push('UserPromptSubmit')
        for (const name of names) {
          const { took } = await timed(hook, name)
          assert.ok(took < 3000, `${name} took ${took} ms`)
        }
      }))
  }

  test(`${label}: a session start that starts no daemon does not wait for one`, () =>
    withHooks(async ({ daemon, hook }) => {
      await daemon.stop()
      const sources = ['clear', 'compact']
      if (!waitsForStart) sources.push('startup')
      for (const source of sources) {
        const start = await timed(hook, 'SessionStart', { source })
        assert.ok(start.shown.includes(RULES_FAILED_LINE), start.shown)
        assert.ok(start.took < 4000, `${source} took ${start.took} ms`)
      }
      daemon.startIn(0)
      await new Promise((done) => setTimeout(done, 100))
      assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
    }))

  // The Codex runner looks up its Codex process first, for up to 0.9 s.
  const startMs = label === 'codex' ? 3300 : 2400

  test(`${label}: a start whose own report hangs still brings the rules`, () =>
    withHooks(async ({ state, hook }) => {
      const long = { id: 'long-1', text: 'x'.repeat(12000) }
      state.rules = [RULE, long]
      state.stallReports = true
      const { shown, took } = await timed(hook, 'SessionStart')
      assert.ok(shown.includes(`| ${RULE.text}\n`), shown)
      assert.ok(
        /count=1 \| ids:long-1 \|/.test(shown) || shown.includes(long.text),
        shown
      )
      assert.ok(!shown.includes(RULES_FAILED_LINE), shown)
      assert.ok(took < startMs, `took ${took} ms`)
      assert.equal(state.log.filter((entry) => entry === 'report').length, 1)
      assert.deepEqual(state.recorded, [])
      state.stallReports = false
      assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
      assert.ok(!text(await hook('PostToolUse')).includes(RULE.text))
    }))

  test(`${label}: a start waits no longer than its report when nothing answers`, () =>
    withHooks(async ({ state, hook }) => {
      state.stalled = true
      const { shown, took } = await timed(hook, 'SessionStart')
      assert.ok(shown.includes(RULES_FAILED_LINE), shown)
      assert.ok(took < startMs, `took ${took} ms`)
      state.stalled = false
      assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
      assert.ok(!text(await hook('PostToolUse')).includes(RULE.text))
    }))

  // A Codex start has 0.5 s left then; its prompt hook brings the rules.
  if (label !== 'codex')
    test(`${label}: a start whose report hangs brings the rules from a slow daemon too`, () =>
      withHooks(async ({ state, hook }) => {
        state.stallReports = true
        state.rulesTakeMs = 700
        const { shown } = await timed(hook, 'SessionStart')
        assert.ok(shown.includes(RULE.text), shown)
        assert.ok(!shown.includes(RULES_FAILED_LINE), shown)
      }))

  if (preTool)
    test(`${label}: the agent's own call brings the rules although a report hangs`, () =>
      withHooks(async ({ state, hook }) => {
        state.stalled = true
        await hook('PreCompact')
        Object.assign(state, { stalled: false, stallReports: true })
        const { shown, took } = await timed(hook, 'PreToolUse', {
          tool_name: 'mcp__neurostrata__neurostrata_get_snapshot',
          tool_input: { namespace: 'hook-rules' }
        })
        assert.ok(shown.includes(RULE.text), shown)
        assert.ok(took < 2400, `took ${took} ms`)
      }))

  if (label === 'claude' || label === 'codex')
    test(`${label}: a start whose report timed out does not wait for the rules too`, () =>
      withHooks(async ({ state, hook }) => {
        state.stalled = true
        const start = text(await hook('SessionStart', { source: 'compact' }))
        assert.match(start, /Golden Rules could not be loaded/)
        // The rules call beside the report is the only one.
        assert.deepEqual(state.log, ['report', 'rules'])
        state.stalled = false
        assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
      }))

  if (label === 'claude') {
    // Copilot CLI runs Claude Code's hooks too, after its own, and calls a
    // start `new`.
    const runnerRel = '.NeuroStrata/plugins/github-cli/cli-hook.mjs'
    const copilotHooks = (
      root,
      { event = 'sessionStart', file = true } = {}
    ) => {
      const command = `node '${join(root, runnerRel)}'`
      const write = (rel, body) => {
        mkdirSync(dirname(join(root, rel)), { recursive: true })
        writeFileSync(join(root, rel), body)
      }
      if (file) write(runnerRel, '')
      write(
        '.github/hooks/neurostrata.json',
        JSON.stringify({
          version: 1,
          hooks: {
            [event]: [{ type: 'command', bash: command, powershell: command }]
          }
        })
      )
    }

    // What sets Copilot CLI's input for these hooks apart: Claude Code sends
    // no timestamp.
    const COPILOT_INPUT = { timestamp: '2026-12-29T00:00:00.000Z' }

    // Our Copilot hook can be switched off or killed, so with it set up the
    // rules may come twice.
    for (const both of [false, true])
      test(`${label}: a Copilot resume resets the record ${both ? 'beside our Copilot hook too' : "when only Claude Code's hooks are set up"}`, () =>
        withHooks(async ({ state, hook, root }) => {
          if (both) copilotHooks(root)
          assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
          const source = 'resume'
          const own = text(await hook('SessionStart', { source }))
          assert.ok(!own.includes(RULE.text), 'Claude Code itself')
          const event = { source, ...COPILOT_INPUT }
          const shown = text(await hook('SessionStart', event))
          assert.ok(shown.includes(RULE.text), shown)
          assert.equal(state.reports.at(-1).reason, 'startup')
        }))

    // Captured from Copilot CLI 1.0.129: the event has no name, and its text
    // is read only from the top level.
    test(`${label}: a Copilot subagent start gets the rules where Copilot reads them`, () =>
      withHooks(async ({ state, hook, root }) => {
        const unnamed = {
          hook_event_name: undefined,
          session_id: undefined,
          sessionId: 'ses-rules',
          timestamp: 1798603030025,
          transcriptPath: join(root, 'events.jsonl'),
          agentName: 'explore',
          agent_id: 'sub-1',
          agent_type: 'explore',
          parent_agent_id: 'ses-rules'
        }
        const reply = await hook('SubagentStart', unnamed)
        assert.deepEqual(Object.keys(reply), ['additionalContext'])
        assert.ok(reply.additionalContext.includes(RULE.text))
        assert.equal(state.calls[0].agent_id, 'sub-1')
        assert.equal(state.settled.length, 1)
        state.rules = [{ id: 'rule-2', text: 'never force-push' }]
        await hook('SubagentStop', { ...unnamed, stopReason: 'end_turn' })
        assert.equal(state.calls.length, 1, 'no ask for unseen text')
        const own = await hook('SubagentStart', { agent_id: 'sub-2' })
        assert.deepEqual(Object.keys(own), ['hookSpecificOutput'])
        assert.ok(text(own).includes('never force-push'))
      }))

    for (const source of ['resume', 'startup', 'new'])
      for (const both of [false, true])
        test(`${label}: a Copilot ${source} shows and records a long rule${both ? ' beside our Copilot hook' : ''}`, () =>
          withHooks(async ({ state, hook, root }) => {
            if (both) copilotHooks(root)
            const long = 'x'.repeat(12000)
            state.rules = [RULE, { id: 'big', text: long }]
            const event = { ...COPILOT_INPUT, source }
            const start = text(await hook('SessionStart', event))
            assert.equal(start.split(RULE.text).length, 2)
            assert.equal(start.split(long).length, 2)
            assert.equal(text(await hook('PostToolUse', COPILOT_INPUT)), '')
            // Claude Code itself keeps its limit.
            const own = text(await hook('SessionStart', { source: 'clear' }))
            assert.ok(!own.includes('xxx') && own.length <= 10000)
          }))

    // Inputs as captured from Copilot CLI 1.0.129. Its Stop input has a
    // transcript_path; a later version may add one to the others.
    for (const added of [{}, { transcript_path: 'events.jsonl' }])
      test(`${label}: Copilot CLI is known by its timestamp${added.transcript_path ? ', with a transcript_path too' : ''}`, () =>
        withHooks(async ({ state, hook, root }) => {
          const base = { ...COPILOT_INPUT, ...added }
          assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
          const start = { ...base, source: 'resume', initial_prompt: 'go on' }
          assert.ok(text(await hook('SessionStart', start)).includes(RULE.text))
          state.rules = [{ id: 'rule-2', text: 'never force-push' }]
          copilotHooks(root, { event: 'postToolUse' })
          const tool = {
            ...base,
            tool_use_id: 'call-1',
            tool_name: 'Read',
            tool_input: { path: join(root, 'a.txt') },
            tool_response: undefined,
            tool_result: { result_type: 'success', text_result_for_llm: 'ok' }
          }
          const after = text(await hook('PostToolUse', tool))
          assert.ok(!after.includes('never force-push'), after)
          const own = text(await hook('PostToolUse'))
          assert.ok(own.includes('never force-push'), 'Claude Code itself')
        }))

    // Copilot CLI joins the texts of a tool call's hooks, ours of Copilot
    // first, and cuts the end.
    test(`${label}: under Copilot a tool hook leaves the rules to our Copilot hook`, () =>
      withHooks(async ({ state, hook, root }) => {
        const inCopilot = {
          ...COPILOT_INPUT,
          tool_response: undefined,
          tool_result: { result_type: 'success', text_result_for_llm: 'ok' }
        }
        state.rules = [
          { id: 'long', text: 'x'.repeat(8000) },
          { id: 'wide', text: '\u00e9'.repeat(8000) }
        ]
        copilotHooks(root, { event: 'postToolUse' })
        assert.ok(!/xxx|long/.test(text(await hook('PostToolUse', inCopilot))))
        assert.deepEqual(state.calls, [])
        // Claude Code itself, in the same project.
        assert.ok(text(await hook('PostToolUse')).includes('x'.repeat(8000)))
        // Only Claude Code's hooks are set up: nobody else brings the rules.
        copilotHooks(root, { event: 'sessionStart' })
        assert.ok(
          text(await hook('PostToolUse', inCopilot)).includes(
            '\u00e9'.repeat(8000)
          )
        )
      }))

    test(`${label}: a Copilot start does not wait again after our Copilot hook`, () =>
      withHooks(async ({ daemon, hook, root }) => {
        copilotHooks(root)
        await daemon.stop()
        const start = await timed(hook, 'SessionStart', { source: 'new' })
        assert.ok(start.shown.includes(RULES_FAILED_LINE), start.shown)
        assert.ok(start.took < 4000, `took ${start.took} ms`)
      }))

    for (const [name, setUp] of [
      ['no Copilot hook of ours', () => {}],
      [
        'a Copilot hook file without a start',
        (root) => copilotHooks(root, { event: 'postToolUse' })
      ],
      [
        'a Copilot hook whose runner is gone',
        (root) => copilotHooks(root, { file: false })
      ]
    ])
      test(`${label}: a Copilot start waits for the daemon with ${name}`, () =>
        withHooks(async ({ daemon, hook, root }) => {
          setUp(root)
          await daemon.stop()
          daemon.startIn(2500)
          const shown = text(await hook('SessionStart', { source: 'new' }))
          assert.equal(shown.split(RULE.text).length, 2, shown)
        }))
  }

  test(`${label}: tool hooks say nothing of a failed rules read, a prompt does`, () =>
    withHooks(async ({ state, daemon, hook }) => {
      const quiet = async () => {
        const names = ['PostToolUse']
        if (preTool) names.push('PreToolUse')
        for (const name of names)
          for (const extra of [{}, { agent_id: 'agent-1' }]) {
            const shown = text(await hook(name, extra))
            assert.ok(!shown.includes('could not be loaded'), shown)
            assert.ok(!shown.includes(PROMPT_FAILED_LINE), shown)
          }
        if (!prompt) return
        const shown = text(await hook('UserPromptSubmit'))
        assert.ok(shown.includes(`\n${PROMPT_FAILED_LINE}\n`), shown)
        assert.ok(!shown.includes(RULES_FAILED_LINE), shown)
      }
      const answer = state.answer
      state.answer = () => ({ ok: false, trigger: 'golden_rules' })
      await quiet()
      state.answer = answer
      await daemon.stop()
      await quiet()
      daemon.startIn(0)
      await new Promise((done) => setTimeout(done, 100))
      assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
    }))

  test(`${label}: a failed stdout write never settles`, () =>
    withHooks(async ({ state, hook }) => {
      await hook('PostToolUse', {}, { closeStdout: true })
      assert.equal(state.calls.length, 1)
      assert.deepEqual(state.settled, [])
    }))

  test(`${label}: a subagent hook sends its agent_id and leaves the parent's rule owed`, () =>
    withHooks(async ({ state, hook }) => {
      const sub = text(await hook('PostToolUse', { agent_id: 'agent-1' }))
      assert.ok(sub.includes(RULE.text), sub)
      assert.equal(state.calls[0].agent_id, 'agent-1')
      assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
      assert.equal(state.calls[1].agent_id, undefined)
    }))

  test(`${label}: a subagent hook that names only its parent's call leaves the parent's rule owed`, () =>
    withHooks(async ({ state, hook }) => {
      const event = { parent_tool_use_id: 'toolu_1' }
      const sub = text(await hook('PostToolUse', event))
      assert.ok(sub.includes(RULE.text), sub)
      assert.equal(state.calls[0].agent_id, 'toolu_1')
      assert.ok(text(await hook('PostToolUse')).includes(RULE.text))
    }))

  // Copilot CLI installs no hook before a tool.
  const tools = [['PostToolUse', 3000, 1]]
  if (['claude', 'codex'].includes(label))
    for (const [tool_name, ms, calls] of [
      ['Bash', 8000, 1],
      ['Read', 8000, 1],
      ['Edit', 13000, 2]
    ])
      tools.push(['PreToolUse', ms, calls, tool_name])
  if (prompt) tools.push(['UserPromptSubmit', 3000, 1])
  if (launch) tools.push(['SubagentStart', 8000, 2])
  for (const [name, ms, calls, tool_name] of tools)
    test(`${label}: with nothing answering ${name} ${tool_name ?? ''} asks for each thing once`, () =>
      withHooks(async ({ state, hook }) => {
        state.stalled = true
        // Another session's report waits: this one's calls stay tracked.
        await hook('SessionEnd', { session_id: 'ses-other' })
        state.asked = []
        const input = { file_path: 'src/a.ts', command: 'ls' }
        const extra = tool_name ? { tool_name, tool_input: input } : {}
        if (name === 'SubagentStart') extra.agent_id = 'agent-1'
        const { took } = await timed(hook, name, extra)
        assert.ok(took < ms, `took ${took} ms`)
        const asked = state.asked.filter((each) => each !== 'report')
        assert.ok(state.asked.length - asked.length <= 1, `${state.asked}`)
        assert.ok(asked.length <= calls, `${state.asked}`)
      }))

  const save = (file, extra) =>
    writeFileSync(file, savedRulesFile('hook-rules', extra))
  const isStale = (shown) => shown.split(RULES_STALE_LINE).length === 2

  test(`${label}: a start without the daemon shows the saved rules and records nothing`, () =>
    withHooks(async ({ state, daemon, hook, sessionFile }) => {
      await daemon.stop()
      save(sessionFile)
      const { shown, took } = await timed(hook, 'SessionStart')
      assert.ok(shown.includes('the saved rule'), shown)
      assert.ok(isStale(shown), shown)
      assert.ok(!shown.includes(RULES_FAILED_LINE), shown)
      assert.ok(took < startMs, `took ${took} ms`)
      daemon.startIn(0)
      await new Promise((done) => setTimeout(done, 200))
      const next = text(await hook('PostToolUse'))
      assert.equal(next.split(RULE.text).length, 2, next)
      assert.ok(!next.includes('the saved rule'), next)
      assert.ok(!text(await hook('PostToolUse')).includes(RULE.text))
      assert.equal(state.settled.length, 1)
    }))

  test(`${label}: a start with a daemon that hangs shows the saved rules, no later than before`, () =>
    withHooks(async ({ state, hook, sessionFile }) => {
      save(sessionFile)
      state.stalled = true
      const { shown, took } = await timed(hook, 'SessionStart')
      assert.ok(shown.includes('the saved rule') && isStale(shown), shown)
      assert.ok(took < startMs, `took ${took} ms`)
    }))

  test(`${label}: saved rules stay hidden for a refused token, another namespace, a tool hook and an answer`, () =>
    withHooks(async ({ state, daemon, hook, sessionFile }) => {
      save(sessionFile)
      const hidden = async (name) => {
        const shown = text(await hook(name))
        assert.ok(!shown.includes('the saved rule'), `${name}: ${shown}`)
        return shown
      }
      assert.ok((await hidden('SessionStart')).includes(RULE.text))
      state.token = 'another'
      assert.ok((await hidden('SessionStart')).includes(RULES_FAILED_LINE))
      delete state.token
      state.stalled = true
      await hidden('PostToolUse')
      save(sessionFile, { namespace: 'other' })
      await hidden('SessionStart')
    }))

  test(`${label}: saved rules that do not fit are named`, () =>
    withHooks(async ({ state, hook, sessionFile }) => {
      const long = 'z'.repeat(9950)
      save(sessionFile, {
        golden_rules: [
          `[rule] mem-long: ${long}`,
          '[preference] mem-1: the saved rule',
          '(+2 more Golden Rules: ids mem-8, mem-9; call neurostrata_get_snapshot)'
        ]
      })
      state.stalled = true
      const shown = text(await hook('SessionStart'))
      assert.ok(shown.includes('the saved rule') && isStale(shown), shown)
      const named = ['claude', 'codex'].includes(label)
      assert.equal(shown.includes(long), !named)
      const ids = `${named ? 'mem-long,' : ''}mem-8,mem-9`
      assert.ok(shown.includes(`ids:${ids}`), shown.slice(-600))
    }))

  for (const [name, notice, count] of [
    [
      'over 20 ids',
      `(+40 more Golden Rules: ids ${Array.from({ length: 20 }, (_, i) => `mem-${i + 10}`).join(', ')}, ...; call neurostrata_get_snapshot)`,
      40
    ],
    ['no ids', '(+3 more Golden Rules: call neurostrata_get_snapshot)', 3]
  ])
    test(`${label}: a saved line for left-out rules with ${name} keeps its number`, () =>
      withHooks(async ({ state, hook, sessionFile }) => {
        save(sessionFile, {
          golden_rules: ['[rule] mem-1: the saved rule', notice]
        })
        state.stalled = true
        const shown = text(await hook('SessionStart'))
        assert.ok(shown.includes('the saved rule'), shown)
        const line = /count=(\d+) \| ids:(\S+) \|/.exec(shown)
        assert.equal(line?.[1], `${count}`, shown)
        assert.ok(line[2].endsWith('...'), shown)
        assert.equal(line[2].split('...').length, 2, shown)
      }))

  test(`${label}: a saved line that only names rules is shown when the wait ends without the daemon`, () =>
    withHooks(async ({ daemon, hook, sessionFile }) => {
      await daemon.stop()
      save(sessionFile, {
        golden_rules: [
          '(+1 more Golden Rules: ids mem-9; call neurostrata_get_snapshot)'
        ]
      })
      const { shown, took } = await timed(hook, 'SessionStart')
      assert.ok(isStale(shown), shown)
      assert.ok(shown.includes('ids:mem-9'), shown)
      if (waitsForStart) assert.ok(took > 4500, `took ${took} ms`)
    }))

  test(`${label}: a daemon that answers the first ask only gets no saved rules shown`, () =>
    withHooks(async ({ state, hook, sessionFile }) => {
      save(sessionFile)
      // Neither fits beside the frame, so a hook with a limit asks again.
      state.rules = [
        { id: 'big-1', text: '"'.repeat(9000) },
        { id: 'big-2', text: 'z'.repeat(9950) }
      ]
      state.rulesAnswers = 1
      const shown = text(await hook('SessionStart'))
      if (resumeKeepsText) assert.ok(state.stalled)
      assert.ok(!shown.includes('the saved rule'), shown)
    }))

  test(`${label}: hooks show no rule from the session file and leave another session's working set alone`, () =>
    withHooks(async ({ root, hook, sessionFile }) => {
      const other = wsState(
        wsScope(root, { namespace: 'hook-rules', sessionId: 'ses-other' })
      )
      writeFileSync(
        sessionFile,
        JSON.stringify({
          namespace: 'hook-rules',
          golden_rules: [`[rule] mem-file: ${FILE_RULE}`],
          working_set: other
        })
      )
      const names = ['SessionStart', 'PostToolUse']
      if (prompt) names.push('UserPromptSubmit')
      for (const name of names) {
        const shown = text(await hook(name))
        assert.ok(!shown.includes(FILE_RULE), `${name}: ${shown}`)
        assert.deepEqual(
          JSON.parse(readFileSync(sessionFile, 'utf8')).working_set,
          other,
          name
        )
      }
    }))

  if (launch)
    test(`${label}: a subagent start says a failed rules read once and keeps the brief`, () =>
      withHooks(async ({ state, hook }) => {
        const brief = 'the brief of this launch'
        const row = {
          id: 'task-1',
          session_id: 'ses-rules',
          status: 'in_progress',
          subagent_prompt_injection: brief
        }
        const listings = [
          { tasks: [row], golden_rules_prompt: 'not this one' },
          { tasks: [], golden_rules_prompt: brief }
        ]
        const answer = state.answer
        for (const listing of listings) {
          state.listing = { ...listing, golden_rules_read_failed: true }
          state.answer = () => ({ ok: false, trigger: 'golden_rules' })
          for (const extra of [{}, { agent_id: 'agent-1' }])
            assert.equal(
              text(await hook('SubagentStart', extra)),
              LAUNCH_FAILED_BLOCK + brief
            )
          state.answer = answer
          for (const field of [{}, { golden_rules_read_failed: false }]) {
            state.listing = { ...listing, ...field }
            assert.equal(text(await hook('SubagentStart')), brief)
          }
        }
      }))

  if (launch && resumeKeepsText)
    test(`${label}: a brief's last rule that ends with a line break comes once`, () =>
      withHooks(async ({ state, hook }) => {
        state.rules = [RULE, { id: 'rule-2', text: 'never push \n' }]
        const rows = state.rules.map(
          ({ id, text }) => `  - [rule] \`${id}\`: ${text.replace(/\n/g, ' ')}`
        )
        const brief = ['### Golden Rules:', ...rows].join('\n')
        state.listing = { tasks: [], golden_rules_prompt: brief }
        const agent = { agent_id: 'agent-1' }
        assert.equal(text(await hook('SubagentStart', agent)), brief.trimEnd())
        const later = text(await hook('PostToolUse', agent))
        assert.ok(!later.includes(RULES_OPEN), later)
      }))

  // Copilot CLI's own subagent start names no agent, so it asks for no rules.
  for (const mark of launch && resumeKeepsText ? ['GOLDEN rule', 'rule'] : [])
    test(`${label}: a subagent gets each rule once, in its brief or beside it: [${mark}]`, () =>
      withHooks(async ({ state, hook }) => {
        // As the daemon writes a brief: whole rules, line breaks as spaces.
        const line = ({ id, text }) =>
          `  - [${mark}] \`${id}\`: ${text.replace(/\n/g, ' ')}`
        const rules = [
          RULE,
          { id: 'rule-2', text: 'never [force]\npush' },
          ...['a', 'b', 'c'].map((id) => ({ id, text: id.repeat(2200) }))
        ]
        const brief = `### Golden Rules:\n${rules.map(line).join('\n')}\n\ngo`
        state.rules = rules
        state.listing = { tasks: [], golden_rules_prompt: brief }
        const agent = { agent_id: 'agent-1' }
        assert.equal(text(await hook('SubagentStart', agent)), brief)
        const later = text(await hook('PostToolUse', agent))
        assert.ok(!later.includes(RULES_OPEN), later)
        // One that is not in the brief, or not as it is now, is added.
        const next = { agent_id: 'agent-2' }
        state.rules = [
          { id: 'rule-1', text: 'claim a task, then edit' },
          { id: 'rule-3', text: 'a new rule' },
          rules[1]
        ]
        const both = text(await hook('SubagentStart', next))
        assert.ok(both.endsWith(brief), both.slice(0, 500))
        const added = both.slice(0, -brief.length)
        assert.ok(added.includes('| claim a task, then edit\n'), added)
        assert.ok(added.includes('| a new rule\n'), added)
        assert.ok(!added.includes('rule-2'), added)
        const last = text(await hook('PostToolUse', next))
        assert.ok(!last.includes(RULES_OPEN), last)
      }))

  if (launch) {
    const agent = { agent_id: 'agent-1' }
    const NO_TASK = /^NeuroStrata: task context unavailable for subagent/m

    test(`${label}: a subagent start brings the rules when only the task lookup hangs`, () =>
      withHooks(async ({ state, hook }) => {
        state.stallListing = true
        const shown = text(await hook('SubagentStart', agent))
        assert.ok(shown.includes(`| ${RULE.text}\n`), shown)
        assert.match(shown, NO_TASK)
        assert.ok(!shown.includes(RULES_FAILED_LINE), shown)
        assert.ok(!shown.includes('refusing to launch'), shown)
        assert.ok(!text(await hook('PostToolUse', agent)).includes(RULE.text))
        assert.deepEqual(state.settled, state.recorded)
      }))

    test(`${label}: a subagent start names a rule that is too long when the task lookup hangs`, () =>
      withHooks(async ({ state, hook }) => {
        state.rules = [{ id: 'long-1', text: 'x'.repeat(12000) }, RULE]
        state.stallListing = true
        const shown = text(await hook('SubagentStart', agent))
        assert.ok(shown.includes(`| ${RULE.text}\n`), shown)
        assert.match(shown, /count=1 \| ids:long-1 \|/)
        assert.match(shown, NO_TASK)
        assert.ok(!shown.includes('xxx'))
      }))

    test(`${label}: a subagent start without the daemon shows the saved rules`, () =>
      withHooks(async ({ daemon, hook, sessionFile }) => {
        await daemon.stop()
        save(sessionFile)
        const { shown, took } = await timed(hook, 'SubagentStart', agent)
        assert.ok(shown.includes('the saved rule') && isStale(shown), shown)
        assert.ok(!shown.includes(RULES_FAILED_LINE), shown)
        assert.ok(took < 3000, `took ${took} ms`)
      }))

    test(`${label}: a subagent start waits no longer than its lookup when nothing answers`, () =>
      withHooks(async ({ state, hook }) => {
        state.stalled = true
        await hook('PreCompact')
        const started = performance.now()
        const shown = text(await hook('SubagentStart', agent))
        const took = performance.now() - started
        // A queued report has 1.5 s and the lookup 5 s.
        assert.ok(took < 7300, `took ${took} ms`)
        assert.ok(shown.includes(RULES_FAILED_LINE), shown)
        assert.match(shown, NO_TASK)
      }))

    for (const [name, stallListing, limitMs] of [
      ['SubagentStart', true, 9000],
      ['SubagentStart', false, 4500],
      ['PostToolUse', false, 3000]
    ])
      test(`${label}: a queued report that hangs keeps no rule from ${name}${stallListing ? ', nor does a lookup that hangs too' : ''}`, () =>
        withHooks(async ({ state, hook }) => {
          state.stalled = true
          await hook('PreCompact')
          Object.assign(state, {
            stalled: false,
            stallReports: true,
            stallListing
          })
          const started = performance.now()
          const shown = text(await hook(name, agent))
          const took = performance.now() - started
          assert.ok(shown.includes(`| ${RULE.text}\n`), shown)
          assert.ok(!shown.includes(RULES_FAILED_LINE), shown)
          assert.ok(took < limitMs, `took ${took} ms`)
          // The daemon may not have the reset yet, so nothing is recorded.
          assert.deepEqual(state.recorded, [])
          assert.deepEqual(state.reports, [])
          state.stallReports = state.stallListing = false
          await hook('PostToolUse', agent)
          assert.equal(state.reports[0]?.kind, 'compact')
        }))

    for (const [name, tool_name, tool_input] of [
      ['PostToolUse', 'Bash', { command: 'npm test' }],
      ...(preTool
        ? [
            ['PreToolUse', 'Bash', { command: 'npm test' }],
            ['PreToolUse', 'Edit', { file_path: 'a.txt', new_string: 'b' }]
          ]
        : [])
    ])
      test(`${label}: ${name} (${tool_name}) sends a report that hangs once`, () =>
        withHooks(async ({ state, hook }) => {
          state.stalled = true
          await hook('SessionEnd')
          await hook('PreCompact')
          Object.assign(state, { stalled: false, stallReports: true })
          // The next hook is a new process and tries again.
          for (let i = 0; i < 2; i++) {
            state.log.length = 0
            const call = { tool_name, tool_input }
            const shown = text(await hook(name, call))
            const tries = state.log.filter((entry) => entry === 'report')
            assert.equal(tries.length, 1)
            assert.ok(shown.includes(RULE.text), shown)
          }
          assert.deepEqual(state.recorded, [])
        }))

    // The hook asks twice while the `end` ahead of the reset is unanswered.
    for (const [name, launched] of [
      ['PostToolUse', false],
      ['SubagentStart', true]
    ])
      for (const endMs of [Infinity, 1000])
        test(`${label}: ${name} records no rule while a reset waits behind an end that ${endMs === 1000 ? 'takes 1 s' : 'hangs'}`, () =>
          withHooks(async ({ state, hook, sessionFile }) => {
            const context = launched ? agent : {}
            const rule = { id: 'long-1', text: 'x'.repeat(7000) }
            state.rules = launched ? [RULE, rule] : [rule]
            const shows = async () =>
              text(await hook(name, context)).includes(rule.text)
            // A launch brief that holds one of the two rules.
            if (launched)
              state.listing = {
                tasks: [],
                golden_rules_prompt: `### Golden Rules:\n  - [rule] \`${RULE.id}\`: ${RULE.text}\n\ngo`
              }
            for (let i = 0; i < 3; i++) await shows()
            assert.equal(await shows(), false, 'the context holds the rule')
            state.stalled = true
            await hook('SessionEnd')
            await hook('PreCompact')
            state.stalled = false
            const { pending_events: queue } = JSON.parse(
              readFileSync(sessionFile, 'utf8')
            )
            assert.deepEqual(
              queue.map(({ body }) => body.kind),
              ['end', 'compact']
            )
            state.reportMs = { end: endMs }
            const early = []
            const answer = state.answer
            state.answer = (args) => {
              const reset = state.reports.some(({ kind }) => kind === 'compact')
              if (args.session_id && !reset) early.push(args)
              return answer(args)
            }
            assert.equal(await shows(), true)
            assert.deepEqual(early, [])
            if (endMs === Infinity) return
            for (let i = 0; i < 3; i++) await shows()
            assert.equal(await shows(), false, 'the repeats end')
          }))

    test(`${label}: a subagent start ends with its lookup, not with the call beside it`, () =>
      withHooks(async ({ state, hook }) => {
        state.listingTakesMs = 1100
        state.stallUntracked = true
        const started = performance.now()
        const shown = text(await hook('SubagentStart', agent))
        const took = performance.now() - started
        assert.ok(shown.includes(`| ${RULE.text}\n`), shown)
        assert.ok(took < 2200, `took ${took} ms`)
      }))
  }

  if (launch)
    test(`${label}: a subagent start whose own rules arrive drops the brief's failed-read line`, () =>
      withHooks(async ({ state, hook }) => {
        const brief = 'the brief of this launch'
        state.listing = {
          tasks: [],
          golden_rules_prompt: brief,
          golden_rules_read_failed: true
        }
        const shown = text(await hook('SubagentStart', { agent_id: 'agent-1' }))
        assert.equal(shown.split(RULE.text).length, 2, shown)
        assert.ok(!shown.includes('could not be loaded'), shown)
        assert.ok(shown.includes(brief), shown)
        state.rules = []
        assert.equal(
          text(await hook('SubagentStart', { agent_id: 'agent-2' })),
          brief
        )
      }))

  if (preTool)
    test(`${label}: a denied tool gives the rules request back and keeps the denial and its reason`, () =>
      withHooks(async ({ state, hook }) => {
        state.guard = {
          verdict: {
            bucket: 'DeterministicReject',
            reasons: ['not on my watch']
          },
          reasons: ['not on my watch']
        }
        const reply = await hook('PreToolUse')
        const decision = reply.hookSpecificOutput
        assert.equal(decision.permissionDecision, 'deny')
        assert.match(decision.permissionDecisionReason, /not on my watch/)
        assert.deepEqual(state.settled, [])
        assert.deepEqual(state.givenBack, [state.calls[0].request_id])
        state.guard = undefined
        const allowed = await hook('PreToolUse')
        assert.equal(allowed.hookSpecificOutput.permissionDecision, 'allow')
        assert.ok(text(allowed).includes(RULE.text))
        assert.deepEqual(state.settled, [state.calls[1].request_id])
      }))
  return withHooks
}
