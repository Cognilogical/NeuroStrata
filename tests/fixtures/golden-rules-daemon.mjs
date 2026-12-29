import http from 'node:http'
import assert from 'node:assert/strict'
import { mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { canonicalTempDir, writeMarker } from './root-marker-layout.mjs'
import { sessionReportCall, sessionReportReply } from './hook-runner-daemon.mjs'

export const RULES_OPEN = '[NeuroStrata Golden Rules — IMMORTAL PREFIX]'
export const RULES_CLOSE = '[NeuroStrata End Immortal Prefix]'
export const RULES_FAILED_LINE =
  'Golden Rules could not be loaded; they will be sent when NeuroStrata answers.'
export const RULES_FAILED_BLOCK = `${RULES_OPEN}\n${RULES_FAILED_LINE}\n${RULES_CLOSE}\n`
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

/** A stub daemon that serves `state.rules`, or answers 503 to a golden_rules
 *  call while `state.down` is set. While `state.stalled` is set it takes every
 *  request and never answers. */
export async function startRulesDaemon(rules) {
  const state = { rules, down: false, stalled: false, calls: [] }
  const server = http.createServer((req, res) => {
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', () => {
      const report = sessionReportCall(raw)
      const rpc = JSON.parse(raw)
      const args = rpc.params?.arguments ?? {}
      const rulesCall = args.trigger === 'golden_rules'
      if (rulesCall) state.calls.push(args)
      if (state.stalled) return
      if (rulesCall && state.down) {
        res.writeHead(503)
        res.end()
        return
      }
      const body = rulesCall
        ? wholeListReply(state.rules)
        : { files: [], tasks: [] }
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(
        JSON.stringify(
          report
            ? sessionReportReply(report.id, { ok: true })
            : {
                jsonrpc: '2.0',
                id: rpc.id,
                result:
                  rpc.method === 'tools/list'
                    ? { tools: [] }
                    : {
                        content: [{ type: 'text', text: JSON.stringify(body) }]
                      }
              }
        )
      )
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  return {
    state,
    url: `http://127.0.0.1:${server.address().port}/mcp`,
    close() {
      server.closeAllConnections()
      server.close()
    }
  }
}

/**
 * What every host that rebuilds its prompt on each model call must do with
 * the daemon's rules. `connect({ root, url, namespace, sessionId })` starts
 * the plugin and returns `call()`: one model call of the host with the text
 * `host text` in it, giving back everything the model sees. Every call names
 * the same turn, so the task frame of a repeated call is unchanged.
 */
export function wholeListHostTests(test, connect) {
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
      await run({ call, daemon, state: daemon.state, file })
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

  test('Golden Rules: a session file with no task and no bridges gives the rules and no frame', async () => {
    for (const extra of [{}, { conceptual_bridges: [] }])
      await withHost(extra, async ({ call }) => {
        for (let n = 0; n < 2; n++) {
          const text = await call()
          assertRules(text)
          assert.ok(!text.includes('[NeuroStrata Active Context]'), text)
        }
      })
    await withHost({ conceptual_bridges: ['a bridge'] }, async ({ call }) => {
      const text = await call()
      assert.ok(text.includes('bridge:a bridge'), text)
    })
  })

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
