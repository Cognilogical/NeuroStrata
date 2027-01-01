import { describe, it, beforeEach, afterEach } from 'node:test'
import { readFileSync, mkdirSync, writeFileSync, rmSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { canonicalTempDir } from '../../tests/fixtures/root-marker-layout.mjs'
import {
  WORKING_SET_TIER0_OPEN,
  WORKING_SET_TIER0_CLOSE,
  WORKING_SET_FRAME_OPEN,
  WORKING_SET_FRAME_CLOSE
} from './dist/index.js'
import {
  resetModuleState,
  wsScope,
  wsState,
  wsParent
} from './test-support.mjs'
import {
  NS,
  LINE,
  RULE,
  withDaemon,
  STALE,
  FIXED,
  whole,
  blockOf,
  lineOf,
  ask
} from './golden-rules-support.mjs'
import assert from 'node:assert/strict'

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..')

beforeEach(() => resetModuleState())
afterEach(() => resetModuleState())

describe('Golden Rules asked from the daemon', () => {
  it('two unchanged calls give a byte-identical system prefix', async () => {
    const root = canonicalTempDir('ns-gr-prefix-')
    try {
      const rules = Array.from({ length: 12 }, (_, i) => ({
        id: `rule-${i}`,
        text: `rule ${i} ${'w'.repeat(700)} [end] ${i}`
      }))
      await withDaemon(
        () => whole(rules),
        async ({ core }) => {
          const scope = wsScope(root)
          wsParent(root, wsState(scope), { handoff_note: 'pack it' })
          const call = async () => {
            const event = {
              sessionID: scope.sessionId,
              system: [{ type: 'text', text: 'host system' }],
              messages: [
                { role: 'user', content: [{ type: 'text', text: 'hello' }] }
              ]
            }
            await core.sessionContextHandler(event, {
              projectRoot: root,
              namespace: NS
            })
            return event.system
          }
          const first = await call()
          assert.equal(first.length, 2)
          for (const rule of rules)
            assert.ok(
              first[1].text.includes(
                `  - ${rule.id} | ${rule.text.replace('[end]', '%5Bend%5D')}\n`
              )
            )
          assert.ok(!/Turn:|Epoch:/u.test(first[1].text))
          assert.deepEqual(await call(), first)
        }
      )
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a corrected rule is in the next call and the old text is not', async () => {
    const replies = [whole([RULE]), whole([FIXED])]
    await withDaemon(
      () => replies.shift(),
      async ({ core }) => {
        assert.equal(await ask(core), blockOf(lineOf(RULE)))
        assert.equal(await ask(core), blockOf(lineOf(FIXED)))
      }
    )
  })

  it('the daemon down after one good call shows the held rules under the may-be-out-of-date line', async () => {
    const replies = [
      whole([RULE]),
      { http: 503 },
      { ok: false, trigger: 'golden_rules' },
      { raw: 'not json' },
      { schema_version: 'v1', items: [] },
      whole([RULE])
    ]
    await withDaemon(
      () => replies.shift(),
      async ({ core }) => {
        const fresh = await ask(core)
        for (let i = 0; i < 4; i++)
          assert.equal(await ask(core), blockOf(STALE, lineOf(RULE)))
        assert.equal(await ask(core), fresh)
      }
    )
  })

  it('down from the start shows the failure line', async () => {
    await withDaemon(
      () => ({ http: 503 }),
      async ({ core }) => assert.equal(await ask(core), blockOf(LINE))
    )
    const core = await import('./dist/index.js')
    core.resetClientForTesting()
    assert.equal(await ask(core), blockOf(LINE))
  })

  it('a daemon that never answers costs a call at most 1.5 s, also with nothing held', async () => {
    await withDaemon(
      () => null,
      async ({ core }) => {
        const started = performance.now()
        assert.equal(await ask(core), blockOf(LINE))
        const took = performance.now() - started
        assert.ok(took < 1900, `took ${took} ms`)
      }
    )
  })

  it('a stored frame goes once its task is finished; host text stays', async () => {
    const root = canonicalTempDir('ns-gr-finished-')
    try {
      const core = await import('./dist/index.js')
      const scope = wsScope(root)
      const file = wsParent(root, wsState(scope))
      const config = { projectRoot: root, namespace: 'NeuroStrata' }
      const user = (text) => ({
        role: 'user',
        content: [{ type: 'text', text }]
      })
      const v2 = {
        sessionID: scope.sessionId,
        system: [],
        messages: [user('hello')]
      }
      const plain = { sessionID: scope.sessionId, context: ['host'] }
      await core.sessionContextHandler(plain, config)
      await core.sessionContextHandler(v2, config)
      assert.ok(JSON.stringify(v2.messages).includes('task-parent'))
      assert.ok(plain.context.join('').includes('task-parent'))
      const {
        task_id: _task,
        status: _status,
        ...rest
      } = JSON.parse(readFileSync(file, 'utf8'))
      writeFileSync(file, JSON.stringify(rest))
      v2.messages.push(user('next'))
      await core.sessionContextHandler(v2, config)
      await core.sessionContextHandler(plain, config)
      // The working set still names the task as a root, which only the full
      // frame lists: that frame stays, without the active task.
      assert.deepEqual(v2.messages, [user('hello'), user('next')])
      assert.equal(plain.context.length, 3)
      assert.match(plain.context[1], /Active Task: - \[-\]/)
      delete rest.working_set
      writeFileSync(file, JSON.stringify(rest))
      await core.sessionContextHandler(plain, config)
      assert.deepEqual(plain.context, [blockOf(LINE), 'host'])
    } finally {
      rmSync(root, { recursive: true, force: true })
      resetModuleState()
    }
  })

  it('a frozen host list gets nothing, does not throw, and leaves the other delivery alone', async () => {
    const root = canonicalTempDir('ns-gr-frozen-')
    try {
      await withDaemon(
        () => whole([RULE]),
        async ({ core }) => {
          const scope = wsScope(root)
          wsParent(root, wsState(scope))
          const call = async (event) => {
            event.sessionID = scope.sessionId
            await core.sessionContextHandler(event, {
              projectRoot: root,
              namespace: NS
            })
            return JSON.stringify(event)
          }
          const user = { role: 'user', content: [{ type: 'text', text: 'hi' }] }
          const frame = await call({
            system: Object.freeze([]),
            messages: [user]
          })
          assert.ok(frame.includes('Active Task: task-parent'), frame)
          const rules = await call({
            system: [],
            messages: Object.freeze([user])
          })
          assert.ok(rules.includes(RULE.text), rules)
        }
      )
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('the prefix is the same after the task, turn and epoch change', async () => {
    const root = canonicalTempDir('ns-gr-same-prefix-')
    try {
      await withDaemon(
        () => whole([RULE, { id: 'rule-2', text: 'Test it.' }]),
        async ({ core }) => {
          const scope = wsScope(root)
          const call = async () => {
            const event = {
              sessionID: scope.sessionId,
              system: [{ type: 'text', text: 'host system' }],
              messages: [
                { role: 'user', content: [{ type: 'text', text: 'hello' }] }
              ]
            }
            await core.sessionContextHandler(event, {
              projectRoot: root,
              namespace: NS
            })
            return event
          }
          wsParent(root, wsState(scope, { namespace: NS }))
          const first = await call()
          core.incrementSessionEpoch(scope.sessionId)
          wsParent(
            root,
            wsState(scope, { namespace: NS, epoch: 1, turn_seq: 7 }),
            {
              task_id: 'task-next'
            }
          )
          const next = await call()
          const frame = JSON.stringify(next.messages)
          assert.match(frame, /task-next.*Epoch: 1 \| Turn: 7/)
          assert.doesNotMatch(JSON.stringify(first.messages), /task-next/)
          assert.deepEqual(next.system, first.system)
          assert.equal(first.system.length, 2)
        }
      )
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a long multibyte rule arrives whole', async () => {
    const long = { id: 'long', text: `${'規則é🙂'.repeat(3000)} end` }
    await withDaemon(
      () => whole([long, RULE]),
      async ({ core }) =>
        assert.equal(await ask(core), blockOf(lineOf(long), lineOf(RULE)))
    )
  })

  it('a stalled lifecycle report does not make a good answer out of date', async () => {
    const root = canonicalTempDir('ns-gr-stalled-report-')
    mkdirSync(join(root, '.git'))
    mkdirSync(join(root, '.NeuroStrata'))
    try {
      await withDaemon(
        () => whole([RULE]),
        async ({ core, state }) => {
          await core.writeSessionHandoff({
            hook_event_name: 'PreCompact',
            session_id: 's1'
          })
          state.stallReports = true
          const started = performance.now()
          assert.equal(await ask(core), blockOf(lineOf(RULE)))
          assert.ok(performance.now() - started < 1000)
        },
        { projectDir: root }
      )
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('a refused token is read again from its file; a configured one is not', async () => {
    const root = canonicalTempDir('ns-gr-token-')
    const tokenFile = join(root, 'token')
    try {
      const tokens = []
      await withDaemon(
        (_args, token) => {
          tokens.push(token)
          return token === 'new' ? whole([RULE]) : { http: 401 }
        },
        async ({ core, server }) => {
          const init = (extra) =>
            core.initialize({
              config: {
                namespace: NS,
                endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
                tokenFile,
                strictMode: false,
                ...extra
              },
              tool: { hook: async () => {} },
              hooks: {}
            })
          writeFileSync(tokenFile, 'old')
          await init({})
          assert.equal(await ask(core), blockOf(LINE))
          assert.deepEqual(tokens.splice(0), ['old'])
          writeFileSync(tokenFile, 'new')
          assert.equal(await ask(core), blockOf(lineOf(RULE)))
          assert.deepEqual(tokens.splice(0), ['old', 'new'])
          assert.equal(await ask(core), blockOf(lineOf(RULE)))
          assert.deepEqual(tokens.splice(0), ['new'])

          await init({ bearerToken: 'mine' })
          assert.equal(await ask(core), blockOf(LINE))
          assert.deepEqual(tokens, ['mine'])
        }
      )
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })

  it('an empty list replaces the held copy', async () => {
    const replies = [whole([RULE]), whole([]), { http: 503 }]
    await withDaemon(
      () => replies.shift(),
      async ({ core }) => {
        await ask(core)
        assert.equal(await ask(core), '')
        // The read failed and no rule is held: that is not "no rules".
        assert.equal(await ask(core), blockOf(LINE))
      }
    )
  })

  it('a refused token drops the held copy', async () => {
    const replies = [whole([RULE]), { http: 401 }, { http: 503 }]
    await withDaemon(
      () => replies.shift(),
      async ({ core }) => {
        await ask(core)
        assert.equal(await ask(core), blockOf(LINE))
        assert.equal(await ask(core), blockOf(LINE))
      }
    )
  })

  /** Answers each call when the test releases it, by call number. */
  const gated = () => {
    const release = []
    const answer = () => new Promise((done) => release.push(done))
    const started = async (count) => {
      while (release.length < count) await new Promise((r) => setTimeout(r, 5))
    }
    return { release, answer, started }
  }

  it('an older success after a refusal does not restore it', async () => {
    const gate = gated()
    await withDaemon(gate.answer, async ({ core }) => {
      const older = ask(core)
      await gate.started(1)
      const newer = ask(core)
      await gate.started(2)
      gate.release[1]({ http: 403 })
      assert.equal(await newer, blockOf(LINE))
      gate.release[0](whole([RULE]))
      assert.equal(await older, blockOf(LINE))
      const later = ask(core)
      await gate.started(3)
      gate.release[2]({ http: 503 })
      assert.equal(await later, blockOf(LINE))
    })
  })

  it('two calls finishing in reverse order both show the newer list', async () => {
    const gate = gated()
    await withDaemon(gate.answer, async ({ core }) => {
      const older = ask(core)
      await gate.started(1)
      const newer = ask(core)
      await gate.started(2)
      gate.release[1](whole([FIXED]))
      assert.equal(await newer, blockOf(lineOf(FIXED)))
      gate.release[0](whole([RULE]))
      assert.equal(await older, blockOf(lineOf(FIXED)))
    })
  })

  it('a late failure shows the list a newer call brought without the out-of-date line', async () => {
    const gate = gated()
    await withDaemon(gate.answer, async ({ core }) => {
      const older = ask(core)
      await gate.started(1)
      const newer = ask(core)
      await gate.started(2)
      gate.release[1](whole([FIXED]))
      await newer
      gate.release[0]({ http: 503 })
      assert.equal(await older, blockOf(lineOf(FIXED)))
    })
  })

  /** What an earlier call shows that has its reply (`own`) but still waits,
   *  for `flush` or for `work`, while later calls get `replies`. */
  const shownAfterWait = async (waitsFor, own, ...replies) => {
    let shown
    const queue = [whole([RULE, OTHER]), own, ...replies]
    await withDaemon(
      () => queue.shift(),
      async ({ core }) => {
        await ask(core)
        let release
        const gate = new Promise((done) => (release = done))
        const earlier = core.rulesBlockAfter(
          NS,
          '/project',
          waitsFor === 'work' ? gate : Promise.resolve(),
          waitsFor === 'flush' ? () => gate : undefined
        )
        while (queue.length > replies.length)
          await new Promise((done) => setTimeout(done, 5))
        // Its reply is on the way back.
        await new Promise((done) => setTimeout(done, 100))
        while (queue.length > 0) await ask(core)
        release()
        shown = await earlier
      }
    )
    return shown
  }
  const OTHER = { id: 'rule-2', text: 'Never force-push.' }

  for (const waitsFor of ['flush', 'work']) {
    const both = whole([RULE, OTHER])
    it(`a call that waits for its ${waitsFor} shows a list replaced meanwhile`, async () => {
      assert.equal(
        await shownAfterWait(waitsFor, both, whole([FIXED, OTHER])),
        blockOf(lineOf(FIXED), lineOf(OTHER))
      )
    })

    it(`a call that waits for its ${waitsFor} does not show a rule deleted meanwhile`, async () => {
      assert.equal(
        await shownAfterWait(waitsFor, both, whole([RULE])),
        blockOf(lineOf(RULE))
      )
      assert.equal(await shownAfterWait(waitsFor, both, whole([])), '')
    })

    it(`a call that waits for its ${waitsFor} shows no rules after the token was refused`, async () => {
      assert.equal(
        await shownAfterWait(waitsFor, both, { http: 401 }),
        blockOf(LINE)
      )
    })

    it(`a call that waits for its ${waitsFor} is not out of date when a later read fails`, async () => {
      assert.equal(
        await shownAfterWait(waitsFor, both, { http: 503 }),
        blockOf(lineOf(RULE), lineOf(OTHER))
      )
    })

    // The later call finds the new token; the daemon answers it with `reply`,
    // or not at all.
    for (const [name, reply, shown] of [
      ['shows the list of a new token', whole([FIXED]), FIXED],
      [
        'keeps its list when a read with a new token fails',
        { http: 503 },
        RULE
      ],
      ['keeps its list while a read with a new token runs', null, RULE],
      ['shows no rules after a new token was refused too', { http: 401 }, null]
    ])
      it(`a call that waits for its ${waitsFor} ${name}`, async () => {
        const root = canonicalTempDir('ns-gr-new-token-')
        const tokenFile = join(root, 'daemon.token')
        let accepted = 'old'
        let answer = whole([RULE])
        try {
          await withDaemon(
            (_args, token) => (token === accepted ? answer : { http: 401 }),
            async ({ core, server, calls }) => {
              writeFileSync(tokenFile, accepted)
              await core.initialize({
                config: {
                  namespace: NS,
                  endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
                  tokenFile,
                  strictMode: false
                },
                tool: { hook: async () => {} },
                hooks: {}
              })
              let release
              const gate = new Promise((done) => (release = done))
              const earlier = core.rulesBlockAfter(
                NS,
                '/project',
                waitsFor === 'work' ? gate : Promise.resolve(),
                waitsFor === 'flush' ? () => gate : undefined
              )
              while (calls.length === 0)
                await new Promise((done) => setTimeout(done, 5))
              await new Promise((done) => setTimeout(done, 100))
              accepted = 'new'
              answer = reply
              writeFileSync(tokenFile, accepted)
              const later = ask(core)
              if (reply) await later
              // The earlier call's, then the later one's with each token.
              while (calls.length < 3)
                await new Promise((done) => setTimeout(done, 5))
              release()
              assert.equal(await earlier, blockOf(shown ? lineOf(shown) : LINE))
              assert.equal(
                await later,
                blockOf(shown === FIXED ? lineOf(FIXED) : LINE)
              )
            }
          )
        } finally {
          rmSync(root, { recursive: true, force: true })
        }
      })
  }

  it('a call whose read failed shows a list that came while it waits as current', async () => {
    const down = { http: 503 }
    assert.equal(
      await shownAfterWait('work', down, whole([FIXED])),
      blockOf(lineOf(FIXED))
    )
    assert.equal(
      await shownAfterWait('work', down, down),
      blockOf(STALE, lineOf(RULE), lineOf(OTHER))
    )
  })

  for (const [name, line, id, text] of [
    ['an id with spaces', '[rule] my own rule: Ask.', 'my own rule', 'Ask.'],
    [
      'an id with spaces and ": " in the text',
      '[rule] my own rule: Ask: always.',
      'my own rule',
      'Ask: always.'
    ],
    [
      '": " in the text',
      '[rule] r1: Note: ask: first.',
      'r1',
      'Note: ask: first.'
    ],
    ['an id with colons', '[rule] ns::r1: Note: ask.', 'ns::r1', 'Note: ask.'],
    ['several lines', '[rule] r1: One\ntwo: three', 'r1', 'One\ntwo: three'],
    ['an empty type', '[] r1: Ship: carefully', 'r1', 'Ship: carefully'],
    ['a type with a space', '[a b] r1: Ship it', 'r1', 'Ship it'],
    ['a bracket in its type', '[policy]v2] r1: Ship it', 'r1', 'Ship it'],
    ['brackets in its type', '[release [v2]] r1: Ship it', 'r1', 'Ship it']
  ])
    it(`a saved rule with ${name} is shown whole`, async () => {
      const root = canonicalTempDir('ns-gr-saved-id-')
      try {
        mkdirSync(join(root, '.NeuroStrata'))
        writeFileSync(
          join(root, '.NeuroStrata', 'active_session.json'),
          JSON.stringify({ namespace: NS, golden_rules: [line] })
        )
        await withDaemon(
          () => ({ http: 503 }),
          async ({ core }) => {
            const { renderGoldenRules } = core
            const reply = { status: 'ok', rules: [{ id, text }], notShown: [] }
            assert.equal(
              await core.currentRulesBlock(NS, root),
              renderGoldenRules(reply, Infinity, true)
            )
          }
        )
      } finally {
        rmSync(root, { recursive: true, force: true })
      }
    })

  it('a changed token does not see it, nor another namespace or project', async () => {
    const replies = [whole([RULE])]
    await withDaemon(
      () => replies.shift() ?? { http: 503 },
      async ({ core, server }) => {
        await ask(core)
        assert.equal(
          await core.currentRulesBlock('other-ns', '/project'),
          blockOf(LINE)
        )
        assert.equal(await core.currentRulesBlock(NS, '/other'), blockOf(LINE))
        assert.equal(await ask(core), blockOf(STALE, lineOf(RULE)))
        await core.initialize({
          config: {
            namespace: NS,
            endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
            bearerToken: 'other-token',
            strictMode: false,
            requestTimeoutMs: 2000
          },
          tool: { hook: async () => {} },
          hooks: {}
        })
        assert.equal(await ask(core), blockOf(LINE))
      }
    )
  })

  it('a daemon that ignores whole_list shows its first batch and the left-out line', async () => {
    const { whole_list: _none, ...old } = whole([RULE], {
      not_shown: [{ id: 'r2' }]
    })
    const replies = [old, { http: 503 }]
    await withDaemon(
      () => replies.shift(),
      async ({ core }) => {
        const leftOut =
          '[NeuroStrata Golden Rules Not Shown] count=1 | ids:r2 | expand:neurostrata_get_snapshot'
        assert.equal(await ask(core), blockOf(lineOf(RULE), leftOut))
        assert.equal(await ask(core), blockOf(STALE, lineOf(RULE), leftOut))
      }
    )
  })

  it('a partial answer to a whole-list ask does not replace a held whole list', async () => {
    const other = { id: 'rule-2', text: 'Never force-push.' }
    const { whole_list: _none, ...unknown } = whole([RULE])
    const partial = whole([RULE], { not_shown: [{ id: 'rule-2' }] })
    const replies = [whole([RULE, other]), unknown, partial, whole([other])]
    await withDaemon(
      () => replies.shift(),
      async ({ core }) => {
        const all = [lineOf(RULE), lineOf(other)]
        assert.equal(await ask(core), blockOf(...all))
        assert.equal(await ask(core), blockOf(STALE, ...all))
        assert.equal(await ask(core), blockOf(STALE, ...all))
        assert.equal(await ask(core), blockOf(lineOf(other)))
      }
    )
  })

  // `make(text)` builds a sink holding host text; `read` gives its text back.
  const sinks = {
    'a string': [(text) => ({ content: text }), (sink) => sink.content],
    'an additionalContext string': [
      (text) => ({ additionalContext: text }),
      (sink) => sink.additionalContext
    ],
    'an array': [
      (text) => ({ context: ['host', text] }),
      (sink) => sink.context.join('|')
    ],
    'an object': [
      (text) => ({ system: [{ type: 'text', text }] }),
      (sink) => sink.system.map((part) => part.text).join('|')
    ]
  }
  const FRAME = `${WORKING_SET_FRAME_OPEN} new\n${WORKING_SET_FRAME_CLOSE}\n`
  for (const [name, [make, read]] of Object.entries(sinks)) {
    it(`an opening marker without a closing one and all host text stay as they are: ${name}`, async () => {
      const core = await import('./dist/index.js')
      const first = blockOf(lineOf(RULE))
      const second = blockOf(lineOf(FIXED))
      const cases = [
        `before\n${WORKING_SET_TIER0_OPEN}\nhost words after it`,
        `quoted ${WORKING_SET_TIER0_OPEN} and ${WORKING_SET_TIER0_CLOSE} inline`,
        `${WORKING_SET_TIER0_CLOSE}\nhost words`,
        'plain host text',
        `${WORKING_SET_TIER0_OPEN} example\nkeep me ${WORKING_SET_TIER0_CLOSE}\nend`,
        `${WORKING_SET_TIER0_OPEN} example\nkeep me\n${WORKING_SET_TIER0_CLOSE}\nend`,
        `${WORKING_SET_TIER0_OPEN}\nkeep me ${WORKING_SET_TIER0_CLOSE}\nend`
      ]
      for (const host of cases) {
        const sink = make(host)
        const before = read(sink)
        assert.equal(core.upsertRulesBlock(sink, first), true)
        assert.ok(read(sink).includes(host), read(sink))
        assert.ok(read(sink).includes(first))
        assert.equal(core.upsertRulesBlock(sink, first), false, 'same block')
        assert.equal(core.upsertRulesBlock(sink, second), true)
        assert.ok(read(sink).includes(host), read(sink))
        assert.equal(read(sink).split(lineOf(FIXED)).length, 2)
        assert.ok(!read(sink).includes(lineOf(RULE)), read(sink))
        assert.equal(core.upsertRulesBlock(sink, ''), true)
        assert.equal(read(sink), before, 'an empty block leaves no trace')
        assert.equal(core.upsertRulesBlock(sink, ''), false)
      }
    })
  }

  it('host text between a stray opening marker and our block is not taken with it', async () => {
    const core = await import('./dist/index.js')
    const stray = `${WORKING_SET_TIER0_OPEN}\nhost words\n`
    const sink = { content: `${stray}${blockOf(lineOf(RULE))}after` }
    core.upsertRulesBlock(sink, blockOf(lineOf(FIXED)))
    assert.equal(sink.content, `${stray}${blockOf(lineOf(FIXED))}after`)
    const part = { type: 'text', text: `${stray}${blockOf(lineOf(RULE))}` }
    const system = [part]
    core.upsertRulesBlock(system, blockOf(lineOf(FIXED)))
    assert.equal(system[0], part)
    assert.equal(system[1].text, blockOf(lineOf(FIXED)))
    const open = `${WORKING_SET_FRAME_OPEN} cut\nhost words\n`
    for (const frame of [
      { content: `${open}${FRAME}after` },
      { context: [`${open}${FRAME}after`] }
    ]) {
      const next = FRAME.replace('new', 'newer')
      core.upsertWorkingSetFrame(frame, next)
      assert.equal(frame.content ?? frame.context[0], `${open}${next}after`)
    }
  })

  it('a frame marker without its end keeps the host text after it, in strings and arrays', async () => {
    const core = await import('./dist/index.js')
    const cut = `before\n${WORKING_SET_FRAME_OPEN} cut\nhost words after it`
    const text = { content: cut }
    core.upsertWorkingSetFrame(text, FRAME)
    assert.equal(text.content, `${FRAME}${cut}`)
    const list = { context: [cut, `[NeuroStrata Note] mine\n${FRAME}tail`] }
    const next = FRAME.replace('new', 'newer')
    core.upsertWorkingSetFrame(list, next)
    assert.deepEqual(list.context, [
      cut,
      `[NeuroStrata Note] mine\n${next}tail`
    ])
  })

  it('host text that quotes the end of a frame inside a line stays', async () => {
    const core = await import('./dist/index.js')
    const host = `${WORKING_SET_FRAME_OPEN} is what it adds\nkeep me ${WORKING_SET_FRAME_CLOSE}\nend`
    const sink = { content: host }
    core.upsertWorkingSetFrame(sink, FRAME)
    assert.equal(sink.content, `${FRAME}${host}`)
  })

  it('a combined frame from the old plugin is replaced', async () => {
    const core = await import('./dist/index.js')
    const combined = `${WORKING_SET_FRAME_OPEN} Namespace: x\n[NeuroStrata Golden Rules — ALWAYS ENFORCED]\n  - rule:old | old rule text\n[NeuroStrata Working Set]\n${WORKING_SET_FRAME_CLOSE}\n`
    for (const [make, read] of [sinks['a string'], sinks['an array']]) {
      const sink = make(`before\n${combined}after`)
      core.upsertWorkingSetFrame(sink, FRAME)
      core.upsertRulesBlock(sink, blockOf(lineOf(RULE)))
      assert.ok(!read(sink).includes('old rule text'), read(sink))
      assert.ok(read(sink).includes(`before\n${FRAME}after`), read(sink))
      assert.ok(read(sink).includes(blockOf(lineOf(RULE))))
    }
  })

  it('the compaction summary holds no rule lines', async () => {
    const core = await import('./dist/index.js')
    const scope = wsScope(REPO_ROOT)
    const summary = core.renderWorkingSetCompactionSummary(wsState(scope), {
      task_id: 'task-5',
      golden_rules: [
        'file rule',
        '(+2 more Golden Rules: ids a, b; call neurostrata_get_snapshot)'
      ]
    })
    assert.match(summary, /task-5/)
    assert.ok(!/\[Rules\]|file rule|Not Shown/u.test(summary), summary)
  })

  it("another session's failing report is tried once per model call", async () => {
    const projectDir = canonicalTempDir('ns-rules-reports-')
    mkdirSync(join(projectDir, '.git'))
    mkdirSync(join(projectDir, '.NeuroStrata'))
    try {
      await withDaemon(
        () => whole([RULE]),
        async ({ core, state }) => {
          let reports = 0
          state.onReport = () => reports++
          await core.lifecycleHookStep('PreCompact', { session_id: 'ses-a' })
          const touch = (file) =>
            core.prefetchMemoriesForFiles(NS, [file], { sessionId: 'ses-b' })
          for (let call = 0; call < 2; call++) {
            await ask(core)
            reports = 0
            await touch(`src/a${call}.ts`)
            await touch(`src/b${call}.ts`)
            assert.equal(reports, 1)
          }
        },
        { projectDir }
      )
    } finally {
      rmSync(projectDir, { recursive: true, force: true })
    }
  })
})
