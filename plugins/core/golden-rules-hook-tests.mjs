import { describe, it, beforeEach, afterEach } from 'node:test'
import { mkdirSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { canonicalTempDir } from '../../tests/fixtures/root-marker-layout.mjs'
import {
  answerReport,
  trackedRules
} from '../../tests/fixtures/golden-rules-daemon.mjs'
import { resetModuleState } from './test-support.mjs'
import { NS, LINE, RULE, withDaemon, blockOf } from './golden-rules-support.mjs'
import assert from 'node:assert/strict'

beforeEach(() => resetModuleState())
afterEach(() => resetModuleState())

describe('the stub daemon keeps its record as the real one does', () => {
  const ask = (state, session_id) =>
    state.answer({
      trigger: 'golden_rules',
      request_id: `r-${state.calls.length}`,
      reports_resets: true,
      session_id
    })
  const owed = (state, session) => ask(state, session).golden_rules.length

  it('an end that comes again after a resume ends nothing', () => {
    const state = Object.assign(trackedRules([RULE]), { holdsClaim: true })
    const end = { kind: 'end', session_id: 's1', event_id: 'e1' }
    answerReport(state, end)
    assert.deepEqual([owed(state, 's1'), owed(state, 's1')], [1, 1])
    answerReport(state, { kind: 'start', reason: 'resume', session_id: 's1' })
    assert.deepEqual([owed(state, 's1'), owed(state, 's1')], [1, 0])
    answerReport(state, end)
    assert.equal(owed(state, 's1'), 0)
    answerReport(state, { ...end, event_id: 'e2' })
    assert.equal(owed(state, 's1'), 1)
  })

  for (const [skipped, again] of [
    ['session not evidenced in reporting folder', 1],
    ['caller is not authorized for this session event', 1],
    ['folder not authorized', 0]
  ])
    it(`a compaction skipped with "${skipped}" ${again ? 'starts over' : 'resets nothing'}`, () => {
      const state = trackedRules([RULE])
      ask(state, 's1')
      state.reportReply = { ok: true, skipped }
      answerReport(state, { kind: 'compact', session_id: 's1' })
      assert.equal(owed(state, 's1'), again)
    })

  for (const session of [undefined, null, '', '  '])
    it(`a call with the session ${JSON.stringify(session)} is not recorded`, () => {
      const state = trackedRules([RULE])
      for (let n = 0; n < 2; n++) {
        const reply = ask(state, session)
        assert.equal(reply.golden_rules.length, 1)
        assert.equal(reply.tracked, false)
        assert.equal(reply.give_backs_applied, false)
      }
      assert.deepEqual(state.recorded, [])
    })
})

describe('Golden Rules asked from the daemon', () => {
  describe('rules for one hook', () => {
    const HOOK = { namespace: NS, sessionId: 's1' }
    const rule = (id, size, char = 'x') => ({ id, text: char.repeat(size) })
    /** One hook process at a time: `written` is the good stdout write. */
    const withHook = (rules, run) => {
      const daemon = trackedRules(rules)
      return withDaemon(
        daemon.answer,
        async ({ core }) => {
          core.deferHookReplyConfirmation()
          try {
            await run({ core, daemon, written: () => core.hookReplyWritten() })
          } finally {
            core.deferHookReplyConfirmation(false)
          }
        },
        { giveBack: daemon.answer }
      )
    }
    /** Every request that recorded rules was settled or given back, once. */
    const assertAllAnswered = (daemon) =>
      assert.deepEqual(
        [...daemon.settled, ...daemon.givenBack].sort(),
        [...daemon.recorded].sort()
      )

    it('hookRoom uses the limit of each harness, and 0 where no text is read', async () => {
      const { hookRoom } = await import('./dist/index.js')
      assert.equal(hookRoom('claude', 'SessionStart'), 10000)
      assert.equal(hookRoom('codex', 'PostToolUse'), 7500)
      assert.equal(hookRoom('github-cli', 'postToolUse'), 10240)
      assert.equal(hookRoom('github-cli', 'sessionStart'), Infinity)
      assert.equal(hookRoom('opencode', 'SessionStart'), 6500)
      assert.equal(hookRoom('github-cli', 'preToolUse'), 0)
      for (const name of ['Stop', 'SubagentStop', 'SessionEnd', 'PreCompact'])
        assert.equal(hookRoom('claude', name), 0, name)
    })

    it('a 4,000-byte plain rule arrives in a hook with 9,000 bytes free', () =>
      withHook([rule('r1', 4000)], async ({ core, daemon, written }) => {
        const text = await core.rulesForHook({ ...HOOK, room: 9000 })
        assert.ok(text.includes('x'.repeat(4000)))
        assert.equal(daemon.calls.length, 1)
        assert.equal(daemon.calls[0].max_bytes, 6500)
        await written()
        assertAllAnswered(daemon)
      }))

    it('an escape-heavy rule takes the one retry and never a second', () =>
      withHook(
        [rule('r1', 2500, '['), rule('r2', 900, '[')],
        async ({ core, daemon, written }) => {
          const text = await core.rulesForHook({ ...HOOK, room: 6000 })
          assert.deepEqual(
            daemon.calls.map((call) => call.max_bytes),
            [6000, 2000]
          )
          assert.ok(text.includes('r2 | %5B'), text.slice(0, 200))
          assert.ok(Buffer.byteLength(text) <= 6000)
          await written()
          assert.deepEqual(daemon.settled, [daemon.calls[1].request_id])
          assertAllAnswered(daemon)
        }
      ))

    it('a hook that dies before writing never settles', () =>
      withHook([RULE], async ({ core, daemon }) => {
        assert.match(await core.rulesForHook({ ...HOOK, room: 9000 }), /Claim/)
        assert.deepEqual(daemon.settled, [])
      }))

    it('no room makes no call', () =>
      withHook([RULE], async ({ core, daemon, written }) => {
        for (const room of [0, -5, NaN])
          assert.equal(await core.rulesForHook({ ...HOOK, room }), '')
        const reply = {
          hookSpecificOutput: { additionalContext: 'h'.repeat(10000) }
        }
        const event = { session_id: 's1' }
        await core.addHookRules('claude', 'PostToolUse', event, reply)
        assert.equal(
          reply.hookSpecificOutput.additionalContext,
          'h'.repeat(10000)
        )
        await written()
        assert.deepEqual(daemon.calls, [])
      }))

    it('text added after rendering (handoffs) is counted before rules are asked for', () =>
      withHook([RULE], async ({ core, daemon }) => {
        const handoffs = 'h'.repeat(9000)
        const reply = { hookSpecificOutput: { additionalContext: handoffs } }
        const event = { session_id: 's1', source: 'startup' }
        await core.addHookRules('claude', 'SessionStart', event, reply)
        assert.equal(daemon.calls[0].max_bytes, 1000)
        const text = reply.hookSpecificOutput.additionalContext
        assert.match(text, /Claim a task first/)
        assert.ok(text.endsWith(handoffs))
        assert.ok(text.length <= 10000)
      }))

    it('session start reports, then asks, inside one deadline', () =>
      withHook([RULE], async ({ core, daemon }) => {
        const reply = {}
        const event = { session_id: 's1', source: 'startup' }
        const started = performance.now() - 1500
        await core.addHookRules('codex', 'SessionStart', event, reply, started)
        assert.equal(reply.additionalContext, blockOf(LINE))
        assert.deepEqual(daemon.calls, [])
      }))

    it('a subagent start without an agent id leaves the rules to the parent', () =>
      withHook([RULE], async ({ core, daemon }) => {
        const reply = { additionalContext: 'brief' }
        const event = { sessionId: 's1' }
        await core.addHookRules('github-cli', 'subagentStart', event, reply)
        assert.deepEqual(reply, { additionalContext: 'brief' })
        assert.deepEqual(daemon.calls, [])
      }))

    it('a placeholder session id is not tracked', () =>
      withHook([RULE], async ({ core, daemon }) => {
        const event = { session_id: 'unknown' }
        await core.addHookRules('claude', 'PostToolUse', event, {})
        assert.deepEqual(daemon.calls, [])
        await core.addHookRules('claude', 'SessionStart', event, {})
        assert.equal(daemon.calls[0].stateless, true)
      }))

    it('a rule over the free room comes whole on the call without max_bytes', () =>
      withHook([rule('r1', 7000)], async ({ core, daemon, written }) => {
        const text = await core.rulesForHook({ ...HOOK, room: 9000 })
        assert.ok(text.includes('x'.repeat(7000)))
        assert.deepEqual(
          daemon.calls.map((call) => call.max_bytes),
          [6500, undefined]
        )
        await written()
        assert.deepEqual(daemon.settled, [daemon.calls[1].request_id])
        assertAllAnswered(daemon)
      }))

    it('several rules that do not fit together: the first is sent alone', () =>
      withHook(
        [rule('r1', 3000), rule('r2', 3000)],
        async ({ core, daemon, written }) => {
          const text = await core.rulesForHook({
            ...HOOK,
            room: 2000,
            hardRoom: 4000
          })
          assert.ok(text.includes('r1 | xxx') && !text.includes('r2 | xxx'))
          assert.deepEqual(
            daemon.calls.map((call) => call.max_bytes),
            [2000, undefined, 3010]
          )
          await written()
          assertAllAnswered(daemon)
          // What was dropped is still owed.
          const next = await core.rulesForHook({ ...HOOK, room: 4000 })
          assert.ok(next.includes('r2 | xxx') && !next.includes('r1 | xxx'))
        }
      ))

    it('a rule over the harness limit is given back and named on every hook', () =>
      withHook([rule('r1', 12000)], async ({ core, daemon, written }) => {
        for (let hook = 0; hook < 2; hook++) {
          const text = await core.rulesForHook({ ...HOOK, room: 10000 })
          assert.match(text, /r1\b.*read it with neurostrata_get_memory/)
          assert.ok(!text.includes('xxx'))
          await written()
        }
        assert.deepEqual(daemon.settled, [])
        assertAllAnswered(daemon)
      }))

    it('the stub daemon counts as the daemon does at 6,500 bytes', () => {
      const rules = [rule('r1', 3000), rule('r2', 3500)]
      const ask = (extra) => {
        const reply = trackedRules(rules).answer({
          trigger: 'golden_rules',
          session_id: 's1',
          request_id: 'q1',
          pending: true,
          ...extra
        })
        return reply.ok && reply.golden_rules.map(({ id }) => id)
      }
      // Without a limit the text alone counts; with one the id and 8 bytes too.
      assert.deepEqual(ask({}), ['r1', 'r2'])
      assert.deepEqual(ask({ max_bytes: 6500 }), ['r1'])
      assert.equal(ask({ max_bytes: 6501 }), false)
      assert.deepEqual(ask({ skip: ['r1'] }), ['r2'])
    })

    for (const [harness, size] of [
      ['claude', 9850],
      ['codex', 7390],
      ['github-cli', 10100]
    ])
      it(`two rules that each fill a hook arrive one by one: ${harness}`, () =>
        withHook(
          [rule('r1', size), rule('r2', size, 'y')],
          async ({ core, daemon }) => {
            const texts = []
            for (let hook = 0; hook < 3; hook++) {
              const reply = {}
              const event = { session_id: 's1' }
              await core.addHookRules(harness, 'PostToolUse', event, reply)
              await core.hookReplyWritten()
              core.deferHookReplyConfirmation()
              texts.push(reply.additionalContext ?? '')
            }
            assert.ok(
              texts[0].includes('x'.repeat(size)),
              texts[0].slice(0, 300)
            )
            assert.ok(texts[1].includes('y'.repeat(size)))
            assert.equal(texts[2], '')
            assertAllAnswered(daemon)
          }
        ))

    it('a rule that escaping makes too long does not keep the ones behind it back', () =>
      withHook(
        [rule('big', 5000, '['), rule('mid', 4000), rule('last', 4500, 'y')],
        async ({ core, daemon }) => {
          const texts = []
          for (let hook = 0; hook < 3; hook++) {
            const reply = {}
            const event = { session_id: 's1' }
            await core.addHookRules('codex', 'PostToolUse', event, reply)
            await core.hookReplyWritten()
            core.deferHookReplyConfirmation()
            texts.push(reply.additionalContext)
          }
          assert.ok(texts[0].includes('x'.repeat(4000)), texts[0].slice(0, 300))
          assert.ok(texts[1].includes('y'.repeat(4500)), texts[1].slice(0, 300))
          for (const text of texts) assert.match(text, /ids:big\b/)
          assertAllAnswered(daemon)
        }
      ))

    /** The texts of successive hooks, each a process of its own. */
    const hookTexts = async (core, harness, names) => {
      const texts = []
      for (const name of names) {
        const reply = {}
        const event = { session_id: 's1', source: 'resume' }
        await core.addHookRules(harness, name, event, reply)
        await core.hookReplyWritten()
        core.deferHookReplyConfirmation()
        texts.push(reply.additionalContext ?? '')
      }
      return texts
    }
    const TOOLS = Array(3).fill('PostToolUse')

    const escaped = (id, size, brackets) => ({
      id,
      text: '['.repeat(brackets) + 'e'.repeat(size - brackets)
    })
    // `fits` arrive whole, once each; `never` are named on every hook that
    // shows no other rule.
    for (const [name, harness, never, fits] of [
      [
        'codex, one that escaping makes too long',
        'codex',
        [escaped('big', 5500, 1100)],
        [rule('b', 6000, 'y')]
      ],
      [
        'codex, with a short one last',
        'codex',
        [escaped('big', 5500, 1100)],
        [rule('b', 6000, 'y'), rule('c', 1000, 'z')]
      ],
      [
        'codex, two too long',
        'codex',
        [rule('big', 9000), escaped('big2', 5500, 1100)],
        [rule('b', 6000, 'y')]
      ],
      ['codex, long', 'codex', [rule('big', 9000)], [rule('b', 7000, 'y')]],
      [
        'claude, one that escaping makes too long',
        'claude',
        [escaped('big', 5500, 2400)],
        [rule('b', 6000, 'y')]
      ],
      [
        'claude, with a short one last',
        'claude',
        [escaped('big', 5500, 2400)],
        [rule('b', 6000, 'y'), rule('c', 1000, 'z')]
      ],
      ['claude, long', 'claude', [rule('big', 12000)], [rule('b', 8000, 'y')]],
      [
        'claude, non-ASCII',
        'claude',
        [rule('big', 12000)],
        [rule('b', 9000, '\u00e9'), rule('c', 9500, '\u8a9e')]
      ],
      [
        'github-cli, long',
        'github-cli',
        [rule('big', 12000)],
        [rule('b', 9000, 'y')]
      ]
    ]) {
      const rules = [...never, ...fits]
      const count = (texts, { text }) => texts.join('').split(text).length - 1

      it(`every rule that fits arrives behind one that never does: ${name}`, () =>
        withHook(rules, async ({ core, daemon }) => {
          const texts = await hookTexts(core, harness, TOOLS)
          for (const each of fits) assert.equal(count(texts, each), 1, each.id)
          for (const text of texts) assert.ok(!/xxx|%5B/.test(text))
          const names = never.map((each) => each.id).join()
          assert.match(
            texts.at(-1),
            new RegExp(`ids:${names} \\| not shown in`)
          )
          assertAllAnswered(daemon)
        }))

      it(`an older daemon that ignores skip: the rules are named: ${name}`, () =>
        withHook(rules, async ({ core, daemon }) => {
          daemon.knowsSkip = false
          const texts = await hookTexts(core, harness, TOOLS)
          for (const text of texts.slice(1)) assert.match(text, /ids:big,/)
          for (const text of texts) assert.ok(!/xxx|%5B/.test(text))
          assert.ok(daemon.calls.length <= 4 * TOOLS.length)
          assertAllAnswered(daemon)
        }))
    }

    it('many rules that do not fit the little room left take a few asks only', () =>
      withHook(
        Array.from({ length: 40 }, (_, i) => rule(`r${i}`, 600)),
        async ({ core, daemon }) => {
          const reply = { additionalContext: 'h'.repeat(9600) }
          const event = { session_id: 's1' }
          await core.addHookRules('claude', 'PostToolUse', event, reply)
          assert.match(reply.additionalContext, /count=40 \| ids:r0,/)
          assert.ok(daemon.calls.length <= 8, String(daemon.calls.length))
        }
      ))

    it('a rule changed since the brief that a subagent start does not show is named', () =>
      withHook(
        [rule('a', 4000), rule('b', 2000, 'y'), rule('c', 2000, 'z')],
        async ({ core, daemon }) => {
          const line = ({ id, text }) => `  - [rule] \`${id}\`: ${text}`
          const brief = `Rules:\n${daemon.rules.map(line).join('\n')}`
          daemon.rules = [...daemon.rules]
          daemon.rules[2] = rule('c', 2000, 'n')
          const event = { session_id: 's1', agent_id: 'a1' }
          const reply = { additionalContext: brief }
          await core.addHookRules('claude', 'SubagentStart', event, reply)
          assert.match(reply.additionalContext, /count=1 \| ids:c \|/)
          assert.ok(reply.additionalContext.endsWith(brief))
          await core.hookReplyWritten()
          core.deferHookReplyConfirmation()
          const next = {}
          await core.addHookRules('claude', 'PostToolUse', event, next)
          assert.ok(next.additionalContext.includes('n'.repeat(2000)))
          assert.ok(!/xxx|yyy/.test(next.additionalContext))
        }
      ))

    for (const left of [50, 160, 200, 300, 400])
      for (const added of [0, 1, 3, 8])
        for (const knowsSkip of [true, false])
          it(`a brief that leaves ${left} characters: ${added} new, ${knowsSkip ? 'current' : 'older'} daemon`, () => {
            const old = Array.from({ length: 6 }, (_, i) =>
              rule(`r${i}`, 1000, 'xyzuvw'[i])
            )
            const fresh = Array.from({ length: added }, (_, i) =>
              rule(`n${i}-${'0'.repeat(33)}`, 600, 'abcdefgh'[i])
            )
            return withHook([...old, ...fresh], async ({ core, daemon }) => {
              daemon.knowsSkip = knowsSkip
              const line = ({ id, text }) => `  - [rule] \`${id}\`: ${text}`
              const rules = `\n${old.map(line).join('\n')}`
              const brief = 'h'.repeat(10000 - left - rules.length) + rules
              const event = { session_id: 's1', agent_id: 'a1' }
              const reply = { additionalContext: brief }
              await core.addHookRules('claude', 'SubagentStart', event, reply)
              const asked = daemon.calls.length
              assert.ok(asked <= 6, `${asked} calls`)
              const text = reply.additionalContext
              assert.ok(text.endsWith(brief))
              const above = text.slice(0, -brief.length)
              assert.ok(!/r\d/.test(above), above)
              if (left > 200 && added > 0)
                assert.match(above, new RegExp(`count=${added} \\| ids:n0`))
              await core.hookReplyWritten()
              core.deferHookReplyConfirmation()
              assertAllAnswered(daemon)
              if (!knowsSkip && added > 0) return
              const next = {}
              await core.addHookRules('claude', 'PostToolUse', event, next)
              const later = next.additionalContext ?? ''
              for (const { text } of fresh) assert.ok(later.includes(text))
              for (const { text } of old) assert.ok(!later.includes(text))
            })
          })

    for (const [harness, limit] of [
      ['claude', 10_000],
      ['codex', 7500]
    ])
      it(`a brief over the limit keeps the rules whole and names the memory rows without room: ${harness}`, () =>
        withHook(
          [RULE, rule('big', limit + 2000)],
          async ({ core, daemon }) => {
            const golden = ({ id, text }) =>
              `  - [GOLDEN rule] \`${id}\`: ${text}`
            const row = (k) => `  - [fact] \`m${k}\`: ${'w'.repeat(limit / 3)}`
            const rows = [1, 2, 3].map(row)
            const head = '### Task\n- Task ID: `t-1`'
            const brief = [head, ...daemon.rules.map(golden), ...rows].join(
              '\n'
            )
            const event = { session_id: 's1', agent_id: 'a1' }
            const run = async (name, reply) => {
              await core.addHookRules(harness, name, event, reply)
              await core.hookReplyWritten()
              core.deferHookReplyConfirmation()
              return reply.additionalContext ?? ''
            }
            const start = await run('SubagentStart', {
              additionalContext: brief
            })
            assert.ok(start.length <= limit, `${start.length} characters`)
            assert.equal(start.split(RULE.text).length, 2)
            assert.match(start, /count=1 \| ids:big \|/)
            assert.ok(start.includes(head))
            assert.ok(start.includes(rows[0]))
            assert.ok(!start.includes(rows[2]))
            assert.match(start, /left out for length; [^\n]*m3\)/)
            const next = await run('PostToolUse', {})
            assert.ok(!next.includes(RULE.text), next)
          }
        ))

    it('a brief over the limit of a launch that names no agent keeps its own rules', () =>
      withHook([RULE], async ({ core, daemon }) => {
        const golden = `  - [GOLDEN rule] \`${RULE.id}\`: ${RULE.text}`
        const rows = [1, 2].map(
          (k) => `  - [fact] \`m${k}\`: ${'w'.repeat(6000)}`
        )
        const reply = {
          additionalContext: ['Task ID: `t-1`', ...rows, golden].join('\n')
        }
        const event = { session_id: 's1' }
        await core.addHookRules('claude', 'SubagentStart', event, reply)
        const text = reply.additionalContext
        assert.ok(text.length <= 10_000, `${text.length} characters`)
        assert.ok(text.includes(golden), text.slice(-300))
        assert.ok(text.includes(rows[0]))
        assert.match(text, /left out for length; [^\n]*m2\)/)
        assert.deepEqual(daemon.calls, [])
      }))

    describe('what a launch brief over the limit still shows', () => {
      const golden = ({ id, text }) => `  - [GOLDEN rule] \`${id}\`: ${text}`
      const fact = (id, size) => `  - [fact] \`${id}\`: ${'w'.repeat(size)}`
      const AGENT = { session_id: 's1', agent_id: 'a1' }
      const HEAD = '### Task\n- Task ID: `t-1`'
      const FAILED = blockOf(`Some or all ${LINE}`)
      const launch = async (core, lines, event = AGENT, harness = 'claude') => {
        const reply = { additionalContext: lines.join('\n') }
        await core.addHookRules(harness, 'SubagentStart', event, reply)
        const text = reply.additionalContext
        const size = harness === 'codex' ? Buffer.byteLength(text) : text.length
        assert.ok(size <= (harness === 'codex' ? 7500 : 10_000), `${size}`)
        return text
      }
      const leftOut = (text) =>
        /left out for length; [^\n]*: ([^\n]*)\)/.exec(text)?.[1].split(', ') ??
        []
      /** A session file with an old rule, and a daemon that gives no rules. */
      const withSaved = async (answer, run) => {
        const projectDir = canonicalTempDir('ns-rules-brief-')
        mkdirSync(join(projectDir, '.git'))
        mkdirSync(join(projectDir, '.NeuroStrata'))
        writeFileSync(
          join(projectDir, '.NeuroStrata', 'active_session.json'),
          JSON.stringify({
            namespace: NS,
            golden_rules: ['[rule] a: old text']
          })
        )
        try {
          await withDaemon(answer, run, { projectDir })
        } finally {
          rmSync(projectDir, { recursive: true, force: true })
        }
      }
      const current = { id: 'a', text: 'new text' }
      const restricted = { id: 'r', text: 'restricted text' }

      for (const [kind, rows] of [
        ['over the limit', [fact('m1', 6000), fact('m2', 6000)]],
        ['within the limit', [fact('m1', 600)]]
      ])
        it(`without an answer a brief ${kind} shows its own rules, not the saved copy`, () =>
          withSaved(
            () => null,
            async ({ core }) => {
              const lines = [
                HEAD,
                ...[current, restricted].map(golden),
                ...rows
              ]
              const text = await launch(core, lines)
              assert.ok(!text.includes('old text'), text.slice(0, 600))
              assert.ok(text.includes(golden(current)))
              assert.ok(text.includes(golden(restricted)))
              assert.ok(text.includes(rows[0]))
              if (rows.length === 1) assert.ok(text.endsWith(lines.join('\n')))
              else assert.deepEqual(leftOut(text), ['m2'])
            }
          ))

      it('without an answer the saved copy shows when the brief holds no rule', () =>
        withSaved(
          () => null,
          async ({ core }) => {
            const rows = [fact('m1', 6000), fact('m2', 6000)]
            const text = await launch(core, [HEAD, ...rows])
            assert.match(text, /may be out of date[^]*old text/)
            assert.ok(text.includes(rows[0]))
            assert.deepEqual(leftOut(text), ['m2'])
          }
        ))

      describe('in a brief without a task, whose rules carry no mark', () => {
        // As `format_golden_rules_section` in src/task/mod.rs writes them.
        const HEADING = '### Golden Rules (Global & Pinned — ALWAYS ENFORCED):'
        const plain = ({ id, text }) => `  - [rule] \`${id}\`: ${text}`
        const big = rule('big', 12_000)

        it('over the limit each rule comes once', () =>
          withHook([RULE, big], async ({ core, daemon }) => {
            const text = await launch(core, [
              HEADING,
              ...daemon.rules.map(plain)
            ])
            assert.equal(text.split(RULE.text).length, 2, text)
            assert.equal(text.split('big').length, 2, text)
            assert.ok(!text.includes(HEADING), text)
          }))

        it('within the limit each rule comes once, also one with a banner', () => {
          const banner = { id: 'b', text: 'NOT DEFINITION: draft\nShip it.' }
          return withHook([RULE, banner], async ({ core }) => {
            // The daemon writes a row on one line.
            const row = { id: 'b', text: 'NOT DEFINITION: draft Ship it.' }
            const lines = [HEADING, plain(RULE), plain(row)]
            assert.equal(await launch(core, lines), lines.join('\n'))
          })
        })

        for (const [kind, rules] of [
          ['over', [current, big]],
          ['within', [current]]
        ])
          it(`${kind} the limit an outage shows its rules, not the saved copy`, () =>
            withSaved(
              () => null,
              async ({ core }) => {
                const text = await launch(core, [HEADING, ...rules.map(plain)])
                assert.ok(!text.includes('old text'), text.slice(0, 600))
                assert.equal(text.split(plain(current)).length, 2)
                assert.ok(text.includes(HEADING))
                assert.deepEqual(leftOut(text), rules.length > 1 ? ['big'] : [])
              }
            ))
      })

      for (const harness of ['claude', 'codex'])
        for (const [how, event, answer] of [
          ['that does not ask', { session_id: 's1' }],
          ['without an answer', AGENT, () => null]
        ])
          it(`300 rules in a launch ${how}: whole ones first, then ids, then a count: ${harness}`, () => {
            const uuid = (k) =>
              `${String(k).padStart(8, '0')}-0000-4000-8000-000000000000`
            const rules = Array.from({ length: 300 }, (_, k) =>
              rule(uuid(k), k === 0 ? 12_000 : k < 40 ? 100 : 5000)
            )
            const run = async ({ core }) => {
              const lines = [HEAD, ...rules.map(golden), fact('m1', 500)]
              const text = await launch(core, lines, event, harness)
              const whole = rules.filter((each) => text.includes(golden(each)))
              assert.equal(whole.length, 39)
              assert.match(text, /\((26\d) left out for length/)
              const ids = leftOut(text)
              const more = Number(
                /^(\d+) more; neurostrata_get_snapshot /.exec(ids.pop())?.[1]
              )
              assert.ok(ids.length > 5, text.slice(-900))
              assert.equal(ids[0], uuid(0))
              assert.equal(more + ids.length + whole.length, 301)
            }
            return answer ? withSaved(answer, run) : withHook([], run)
          })

      for (const [harness, limit] of [
        ['claude', 10_000],
        ['codex', 7500]
      ])
        for (const [free, line] of [
          [0, null],
          [40, /\(2 left out for length\)$/],
          [90, /neurostrata_get_memory: big, 1 more\)$/],
          [200, /: big, m{36}\)$/]
        ])
          it(`a rule that leaves ${free} free comes whole, the line for the others if it fits: ${harness}`, () =>
            withHook([], async ({ core }) => {
              const around = [HEAD, golden(rule('whole', 0))].join('\n').length
              const row = golden(rule('whole', limit - around - free))
              const lines = [HEAD, row, golden(rule('big', 12_000))]
              const text = await launch(
                core,
                [...lines, fact('m'.repeat(36), 12_000)],
                { session_id: 's1' },
                harness
              )
              assert.ok(text.includes(row), text.slice(0, 300))
              if (line) assert.match(text, line)
              else assert.ok(text.endsWith(row))
            }))

      it('an id longer than the hook is counted, and the others are named', () =>
        withHook([], async ({ core }) => {
          const rules = [rule('i'.repeat(11_000), 10), rule('big', 12_000)]
          const lines = [HEAD, ...rules.map(golden)]
          const text = await launch(core, lines, { session_id: 's1' })
          assert.equal(leftOut(text)[0], 'big')
          assert.match(leftOut(text)[1], /^1 more/)
        }))

      it('a left-out row is named by its id, also when its type has backticks', () =>
        withHook([], async ({ core }) => {
          const row = `  - [GOLDEN release \`v2\`] \`rule-123\`: ${'w'.repeat(11_000)}`
          const text = await launch(core, [HEAD, row], { session_id: 's1' })
          assert.deepEqual(leftOut(text), ['rule-123'])
        }))

      it('a failed call keeps the failed-read line and names the rule without room', () =>
        withSaved(
          () => ({ http: 503 }),
          async ({ core }) => {
            const rules = [rule('big', 12_000), current]
            const text = await launch(core, [
              FAILED + HEAD,
              ...rules.map(golden),
              fact('m1', 500)
            ])
            assert.equal(text.split(FAILED).length, 2)
            assert.ok(text.includes(golden(current)))
            assert.ok(text.includes(fact('m1', 500)))
            assert.deepEqual(leftOut(text), ['big'])
          }
        ))

      it('one oversized rule or memory row does not hide the smaller ones behind it', () =>
        withHook([RULE], async ({ core, daemon }) => {
          const small = [rule('s1', 50, 'a'), rule('s2', 50, 'b')].map(golden)
          const text = await launch(
            core,
            [
              HEAD,
              golden(rule('big', 12_000)),
              ...small,
              fact('m1', 12_000),
              fact('m2', 50)
            ],
            { session_id: 's1' }
          )
          assert.ok(text.includes(small.join('\n')), text)
          assert.ok(text.includes(fact('m2', 50)))
          assert.deepEqual(leftOut(text), ['big', 'm1'])
          assert.deepEqual(daemon.calls, [])
        }))

      it('memory rows fill the room after a retry brought the rules', () =>
        withHook([RULE], async ({ core }) => {
          const rows = [fact('m1', 12_000), fact('m2', 3000), fact('m3', 3000)]
          const text = await launch(core, [
            FAILED + HEAD,
            golden({ ...RULE, text: 'an older text' }),
            ...rows
          ])
          assert.equal(text.split(RULE.text).length, 2)
          assert.ok(!text.includes('an older text'))
          assert.ok(!text.includes(FAILED))
          assert.ok(text.includes(rows.slice(1).join('\n')), text.slice(0, 900))
          assert.deepEqual(leftOut(text), ['m1'])
        }))

      it('rules that no call could bring are named when the brief leaves no room to ask', () =>
        withHook([RULE], async ({ core, daemon }) => {
          const lines = [golden(rule('big', 5000)), fact('m1', 5000)]
          const text = await launch(core, [HEAD + 'h'.repeat(9850), ...lines])
          assert.deepEqual(daemon.calls, [])
          assert.deepEqual(leftOut(text), ['big', 'm1'])
        }))

      it('a brief whose other lines are too long still shows its rules', () =>
        withHook([], async ({ core }) => {
          const text = await launch(
            core,
            [HEAD + 'h'.repeat(12_000), golden(current), fact('m1', 50)],
            { session_id: 's1' }
          )
          assert.match(text, /too long for this hook[^\n]*\(t-1\)/)
          assert.ok(text.includes(golden(current)))
          assert.ok(text.includes(fact('m1', 50)))
        }))
    })

    it('a late handoff note goes with the reason of a denied call, which the model sees', async () => {
      const projectDir = canonicalTempDir('ns-rules-denied-')
      mkdirSync(join(projectDir, '.git'))
      mkdirSync(join(projectDir, '.NeuroStrata'))
      const daemon = trackedRules([RULE])
      try {
        await withDaemon(
          daemon.answer,
          async ({ core, state }) => {
            const event = { session_id: 's1', source: 'startup' }
            // Answered with 503, so the report stays queued.
            await core.lifecycleHookStep('SessionStart', event)
            const handoffs = [{ task_id: 't-1', note: 'Carry on' }]
            state.answerReport = () => ({ ok: true, handoffs })
            const denied = {
              hookSpecificOutput: {
                permissionDecision: 'deny',
                permissionDecisionReason: 'not now'
              }
            }
            await core.addHookRules('claude', 'PreToolUse', event, denied)
            const { permissionDecisionReason: reason, additionalContext } =
              denied.hookSpecificOutput
            assert.match(reason, /^not now\n[^]*Carry on/)
            assert.doesNotMatch(additionalContext ?? '', /Carry on/)
          },
          { projectDir, giveBack: daemon.answer }
        )
      } finally {
        rmSync(projectDir, { recursive: true, force: true })
      }
    })

    it('a saved rule that fits only without the line naming the rest is shown whole', async () => {
      const projectDir = canonicalTempDir('ns-rules-saved-room-')
      mkdirSync(join(projectDir, '.git'))
      mkdirSync(join(projectDir, '.NeuroStrata'))
      const first = 'A'.repeat(2800)
      writeFileSync(
        join(projectDir, '.NeuroStrata', 'active_session.json'),
        JSON.stringify({
          namespace: NS,
          golden_rules: [`[rule] a: ${first}`, `[rule] b: ${'B'.repeat(1000)}`]
        })
      )
      try {
        await withDaemon(
          () => ({ http: 503 }),
          async ({ core }) => {
            const reply = {}
            const event = { session_id: 's1', source: 'startup' }
            await core.addHookRules('kiro', 'SessionStart', event, reply)
            assert.ok(reply.additionalContext.includes(first))
            assert.ok(reply.additionalContext.length <= 3000)
          },
          { projectDir }
        )
      } finally {
        rmSync(projectDir, { recursive: true, force: true })
      }
    })

    it('a launch that cannot be recorded reads the whole list once', async () => {
      const projectDir = canonicalTempDir('ns-rules-unsure-')
      mkdirSync(join(projectDir, '.git'))
      mkdirSync(join(projectDir, '.NeuroStrata'))
      const daemon = trackedRules([RULE, { id: 'new', text: 'Test it.' }])
      try {
        await withDaemon(
          daemon.answer,
          async ({ core }) => {
            // The stub answers 503, so the report stays queued.
            await core.lifecycleHookStep('PreCompact', { session_id: 's1' })
            const brief = `Rules:\n  - [rule] \`${RULE.id}\`: ${RULE.text}`
            const reply = { additionalContext: brief }
            const event = { session_id: 's1', agent_id: 'a1' }
            await core.addHookRules('claude', 'SubagentStart', event, reply)
            assert.match(reply.additionalContext, /\| Test it\.\n/)
            const whole = daemon.calls.filter((call) => call.whole_list)
            assert.equal(whole.length, 1)
          },
          { projectDir, giveBack: daemon.answer }
        )
      } finally {
        rmSync(projectDir, { recursive: true, force: true })
      }
    })

    it("a subagent without an agent id is recorded under its parent's call, never as the parent", () =>
      withHook([RULE], async ({ core, daemon }) => {
        const ask = async (extra) => {
          const reply = {}
          const event = { session_id: 's1', ...extra }
          await core.addHookRules('claude', 'PostToolUse', event, reply)
          return reply.additionalContext ?? ''
        }
        assert.match(await ask({ parent_tool_use_id: 'toolu_1' }), /Claim a/)
        assert.match(
          await ask({ agent_id: ' ', parentToolUseId: 'toolu_2' }),
          /Claim a/
        )
        // Nothing names this one apart from the parent, so it does not ask.
        assert.equal(await ask({ subagent_type: 'explore' }), '')
        // A blank id names no subagent.
        assert.match(await ask({ parent_tool_use_id: ' ' }), /Claim a/)
        assert.deepEqual(
          daemon.calls.map((call) => call.agent_id),
          ['toolu_1', 'toolu_2', undefined]
        )
      }))

    it('a Claude hook has room for 10,000 characters, a Codex hook for 7,500 bytes', () =>
      withHook([rule('wide', 3400, '\u8a9e')], async ({ core, written }) => {
        const run = async (harness, session_id) => {
          const reply = {}
          await core.addHookRules(harness, 'PostToolUse', { session_id }, reply)
          await written()
          return reply.additionalContext
        }
        assert.ok((await run('claude', 's1')).includes('\u8a9e'.repeat(3400)))
        assert.match(await run('codex', 's2'), /count=1 \| ids:wide \|/)
      }))

    describe('Copilot CLI', () => {
      const run = async (core, name, size = 0, extra = {}) => {
        const reply = size ? { additionalContext: 'h'.repeat(size) } : {}
        const event = { sessionId: 's1', ...extra }
        await core.addHookRules('github-cli', name, event, reply)
        await core.hookReplyWritten()
        core.deferHookReplyConfirmation()
        return reply.additionalContext ?? ''
      }

      it('a rule that a tool hook would cut is named and stays owed', () =>
        withHook([rule('big', 12000)], async ({ core, daemon }) => {
          for (let hook = 0; hook < 2; hook++)
            assert.match(
              await run(core, 'postToolUse'),
              /count=1 \| ids:big \| not shown in this hook/
            )
          assert.deepEqual(daemon.settled, [])
          assertAllAnswered(daemon)
        }))

      it('a tool hook counts characters, and the frame with them', () =>
        withHook([rule('wide', 6000, '\u00e9')], async ({ core, daemon }) => {
          const wide = '\u00e9'.repeat(6000)
          const crowded = await run(core, 'postToolUse', 4200)
          assert.match(crowded, /count=1 \| ids:wide \|/)
          assert.ok(crowded.length <= 10240)
          assert.deepEqual(daemon.settled, [])
          const shown = await run(core, 'postToolUse', 4000)
          assert.ok(shown.includes(wide))
          assert.ok(shown.length <= 10240)
          assert.equal(daemon.settled.length, 1)
        }))

      for (const char of ['x', '\u00e9'])
        it(`a session start brings a 12,000-letter rule whole behind a short one: ${char}`, () =>
          withHook(
            [RULE, rule('big', 12000, char)],
            async ({ core, daemon }) => {
              const start = await run(core, 'sessionStart', 4000)
              assert.match(start, /Claim a task first/)
              assert.ok(start.includes(char.repeat(12000)))
              assert.ok(!start.includes('Not Shown'))
              assert.equal(await run(core, 'postToolUse'), '')
              assert.deepEqual(daemon.settled, daemon.recorded)
              assert.deepEqual(daemon.givenBack, ['*'])
            }
          ))

      for (const source of ['new', 'resume', undefined])
        for (const longFirst of [false, true])
          it(`a start brings a short and a long rule whole, once: ${source ?? 'no session id'}, ${longFirst ? 'long' : 'short'} first`, () => {
            const rules = [RULE, rule('big', 12000)]
            if (longFirst) rules.reverse()
            return withHook(rules, async ({ core, daemon }) => {
              const extra = source ? { source } : { sessionId: undefined }
              const start = await run(core, 'sessionStart', 0, extra)
              assert.equal(start.split('Claim a task first').length, 2)
              assert.equal(start.split('x'.repeat(12000)).length, 2)
              assert.ok(!start.includes('Not Shown'), start.slice(-300))
              if (!source) return
              assert.equal(await run(core, 'postToolUse'), '')
              assert.ok(daemon.givenBack.filter((id) => id === '*').length <= 1)
            })
          })

      for (const sizes of [
        [39900, 9000, 9000, 9000, 9000],
        [30000, 15000],
        [12000, 12000, 12000, 12000]
      ])
        for (const source of ['new', 'resume'])
          it(`a start brings every rule whole, once, in order: ${sizes.join(' + ')}, ${source}`, () => {
            const rules = sizes.map((size, i) =>
              rule(`long-${i}`, size, 'abcde'[i])
            )
            return withHook(rules, async ({ core, daemon }) => {
              const start = await run(core, 'sessionStart', 4000, { source })
              const at = rules.map(({ text }) => start.indexOf(text))
              assert.ok(!at.includes(-1), String(at))
              assert.deepEqual(
                at,
                [...at].sort((x, y) => x - y)
              )
              for (const { text } of rules)
                assert.equal(start.split(text).length, 2)
              assert.ok(!start.includes('Not Shown'))
              assert.equal(daemon.settled.length, daemon.recorded.length)
              assert.equal(await run(core, 'postToolUse'), '')
            })
          })

      it('a start takes one ask, and its record ends with a compaction right after it', () =>
        withHook([RULE, rule('big', 12000)], async ({ core, daemon }) => {
          const event = { sessionId: 's1', source: 'new' }
          await core.addHookRules('github-cli', 'sessionStart', event, {})
          assert.equal(daemon.calls.length, 1)
          assert.equal(daemon.calls[0].whole_list, true)
          assert.deepEqual(daemon.calls[0].forget_request, ['*'])
          daemon.reset('s1')
          await core.hookReplyWritten()
          core.deferHookReplyConfirmation()
          assert.match(await run(core, 'postToolUse'), /Claim a task first/)
        }))

      for (const old of ['tracksWholeList', 'knowsWholeList'])
        it(`no rule is lost with a daemon without ${old}`, () => {
          const rules = ['a', 'b'].map((id) => rule(id, 6000, id))
          return withHook(rules, async ({ core, daemon }) => {
            daemon[old] = false
            const event = { source: 'new' }
            const texts = [await run(core, 'sessionStart', 0, event)]
            for (let i = 0; i < 2; i++)
              texts.push(await run(core, 'postToolUse'))
            const shown = (from, { text }) =>
              texts.slice(from).join('').split(text).length - 1
            // What was shown but not recorded comes once more.
            const [from, unrecorded] =
              old === 'tracksWholeList' ? [1, true] : [0, false]
            assert.deepEqual(
              rules.map((each) => shown(from, each)),
              [1, 1]
            )
            assert.equal(texts[0].includes(rules[1].text), unrecorded)
            assert.equal(await run(core, 'postToolUse'), '')
          })
        })

      it('a start whose write fails leaves every rule owed', () =>
        withHook([RULE, rule('big', 12000)], async ({ core, daemon }) => {
          const event = { sessionId: 's1', source: 'new' }
          await core.addHookRules('github-cli', 'sessionStart', event, {})
          assert.deepEqual(daemon.settled, [])
        }))
    })

    for (const source of ['startup', 'resume'])
      it(`an OpenCode start keeps its room and repeats no rule; later hooks bring the rest: ${source}`, () => {
        const long = ['a', 'b'].map((id) => rule(id, 9000, id))
        const rules = [RULE, ...long]
        return withHook(rules, async ({ core, daemon }) => {
          const texts = []
          for (const name of ['SessionStart', 'PostToolUse', 'PostToolUse']) {
            const reply = {}
            const event = { session_id: 's1', source }
            await core.addHookRules('opencode', name, event, reply)
            await core.hookReplyWritten()
            core.deferHookReplyConfirmation()
            texts.push(reply.additionalContext ?? '')
          }
          assert.ok(texts[0].length <= 6500, String(texts[0].length))
          for (const { text } of rules)
            assert.equal(texts.join('').split(text).length, 2)
          assert.ok(!daemon.calls.some((call) => call.whole_list))
        })
      })

    it('a session start without room for rules says when they come, if that fits', () =>
      withHook([RULE], async ({ core, daemon }) => {
        const LATER = 'Golden Rules will be sent on the next hook.\n'
        const run = async (harness, name, size) => {
          const reply = { additionalContext: 'h'.repeat(size) }
          await core.addHookRules(harness, name, { session_id: 's1' }, reply)
          assert.ok(reply.additionalContext.endsWith('h'.repeat(size)))
          return reply.additionalContext.slice(0, -size)
        }
        assert.equal(await run('claude', 'SessionStart', 9950), LATER)
        assert.equal(await run('claude', 'SessionStart', 9990), '')
        assert.equal(await run('claude', 'PostToolUse', 9950), '')
        // No known hard limit: the line always fits.
        assert.equal(await run('opencode', 'SessionStart', 6500), LATER)
        assert.deepEqual(daemon.calls, [])
      }))

    it('a short rule is shown where the failure line would not fit', () =>
      withHook([{ id: 'r1', text: 'Test.' }], async ({ core, daemon }) => {
        const run = async (name) => {
          const reply = { additionalContext: 'h'.repeat(9880) }
          await core.addHookRules('claude', name, { session_id: 's1' }, reply)
          assert.ok(reply.additionalContext.length <= 10_000)
          return reply.additionalContext.slice(0, -9880)
        }
        assert.match(await run('PostToolUse'), / r1 \| Test\.\n/)
        // A rule without an id fails the whole read.
        daemon.rules = [{ id: '', text: 'Test.' }]
        assert.equal(
          await run('SessionStart'),
          'Golden Rules will be sent on the next hook.\n'
        )
      }))

    it('a session start without room to name a rule over the limit says when the rules come', () =>
      withHook(
        [rule('long-rule-id', 12000)],
        async ({ core, daemon, written }) => {
          const run = async (name) => {
            const reply = { additionalContext: 'h'.repeat(9820) }
            const event = { session_id: 's1', source: 'resume' }
            await core.addHookRules('claude', name, event, reply)
            await written()
            assert.ok(Buffer.byteLength(reply.additionalContext) <= 10000)
            return reply.additionalContext.slice(0, -9820)
          }
          assert.equal(
            await run('SessionStart'),
            'Golden Rules will be sent on the next hook.\n'
          )
          assert.equal(await run('PostToolUse'), '')
          assert.ok(daemon.recorded.length > 0)
          assert.deepEqual(daemon.settled, [])
          assertAllAnswered(daemon)
        }
      ))

    it('a brief that already says the rules could not be loaded says it once', () =>
      withDaemon(
        () => ({ http: 503 }),
        async ({ core }) => {
          const brief = `${blockOf(`Some or all ${LINE}`)}the task context`
          const reply = { additionalContext: brief }
          const event = { session_id: 's1', agent_id: 'a1' }
          await core.addHookRules('claude', 'SubagentStart', event, reply)
          assert.equal(reply.additionalContext, brief)
        }
      ))

    it('only a subagent start takes a failed-read block out of the text it finds', () =>
      withHook([RULE], async ({ core }) => {
        const found = `${blockOf(`Some or all ${LINE}`)}quoted by a file memory`
        const reply = { additionalContext: found }
        const event = { session_id: 's1' }
        await core.addHookRules('claude', 'PostToolUse', event, reply)
        assert.match(reply.additionalContext, /Claim a task first/)
        assert.ok(reply.additionalContext.endsWith(found))
      }))

    it("a launch without any rule drops its brief's failed-read line", () =>
      withHook([], async ({ core }) => {
        const block = blockOf(`Some or all ${LINE}`)
        const event = { session_id: 's1', agent_id: 'a1' }
        for (const [text, want] of [
          [
            `${block}the task context`,
            { additionalContext: 'the task context' }
          ],
          [block, {}]
        ]) {
          const reply = { additionalContext: text }
          await core.addHookRules('claude', 'SubagentStart', event, reply)
          assert.deepEqual(reply, want)
        }
      }))

    it("a launch keeps its brief's failed-read line when the hook can only name a rule", () =>
      withHook([rule('big', 12000)], async ({ core }) => {
        const brief = `${blockOf(`Some or all ${LINE}`)}the task context`
        const reply = { additionalContext: brief }
        const event = { session_id: 's1', agent_id: 'a1' }
        await core.addHookRules('claude', 'SubagentStart', event, reply)
        assert.match(reply.additionalContext, /count=1 \| ids:big \|/)
        assert.ok(reply.additionalContext.endsWith(brief))
      }))

    it('a start without room sends the wildcard after the reply, a resume does not', () =>
      withHook([RULE], async ({ core, daemon, written }) => {
        const start = async (source, sessionId = 's1') => {
          const reply = { additionalContext: 'h'.repeat(9950) }
          const event = { session_id: sessionId, source }
          await core.addHookRules('claude', 'SessionStart', event, reply)
          await written()
        }
        await start('resume')
        await start('clear', null)
        assert.deepEqual(daemon.givenBack, [])
        await start('clear')
        await start('compact')
        assert.deepEqual(daemon.givenBack, ['*', '*'])
        assert.deepEqual(daemon.calls, [])
      }))

    it('an exception while asking shows the failed line and keeps the wildcard', () =>
      withHook([RULE], async ({ core, daemon, written }) => {
        const deadlineMs = {
          valueOf() {
            throw new Error('boom')
          }
        }
        const text = await core.rulesForHook({
          ...HOOK,
          room: 9000,
          contextEmptied: true,
          deadlineMs
        })
        assert.match(text, /Golden Rules could not be loaded/)
        await written()
        assert.deepEqual(daemon.givenBack, ['*'])
      }))

    it('when not every id fits, the first one and the count are shown', () =>
      withHook(
        [
          rule('big', 12000),
          rule('m'.repeat(200), 8000),
          rule('n'.repeat(200), 8000)
        ],
        async ({ core, daemon, written }) => {
          const reply = { additionalContext: 'h'.repeat(9650) }
          const event = { session_id: 's1' }
          await core.addHookRules('claude', 'PostToolUse', event, reply)
          assert.match(
            reply.additionalContext,
            /count=3 \| ids:big,\.\.\. \| not shown in this hook; read it with neurostrata_get_memory\n/
          )
          assert.ok(Buffer.byteLength(reply.additionalContext) <= 10000)
          await written()
          assertAllAnswered(daemon)
        }
      ))

    it('no call made after the reply sends a queued start report', async () => {
      const projectDir = canonicalTempDir('ns-after-reply-')
      mkdirSync(join(projectDir, '.git'))
      mkdirSync(join(projectDir, '.NeuroStrata'))
      const daemon = trackedRules([RULE])
      const giveBack = (args) => ({
        ...daemon.answer(args),
        files: (args.files ?? []).map((path) => ({
          path,
          memories: [{ id: 'm1', content: 'a fact', delivery_key: 'm1#1' }]
        }))
      })
      try {
        await withDaemon(
          daemon.answer,
          async ({ core, state }) => {
            let reports = 0
            state.onReport = () => reports++
            core.deferHookReplyConfirmation()
            await core.handleHookEvent({
              hook_event_name: 'PreToolUse',
              tool_name: 'Read',
              tool_input: { file_path: 'src/a.ts' },
              session_id: 's1'
            })
            // The stub answers 503, so the report stays queued.
            await core.lifecycleHookStep('SessionStart', {
              session_id: 's1',
              source: 'startup'
            })
            assert.ok(reports > 0)
            reports = 0
            await core.hookReplyWritten()
            core.deferHookReplyConfirmation(false)
            // The file memory's settle call, which has no time limit of its own.
            assert.equal(daemon.settled.length, 1)
            assert.equal(reports, 0)
            await core.rulesForHook({ ...HOOK, room: 9000 })
            assert.ok(reports > 0, 'the next hook sends it')
          },
          { projectDir, giveBack }
        )
      } finally {
        rmSync(projectDir, { recursive: true, force: true })
      }
    })

    it('a note whose start is answered after the hook looked for it comes with the next hook, once', async () => {
      const projectDir = canonicalTempDir('ns-late-note-')
      mkdirSync(join(projectDir, '.git'))
      mkdirSync(join(projectDir, '.NeuroStrata'))
      const daemon = trackedRules([RULE])
      const later = (ms) => new Promise((done) => setTimeout(done, ms))
      try {
        await withDaemon(
          daemon.answer,
          async ({ core, state }) => {
            const event = { session_id: 's1', source: 'startup' }
            // The stub answers 503, so both reports stay queued.
            await core.lifecycleHookStep('SessionEnd', {
              session_id: 's1',
              reason: 'other'
            })
            await core.lifecycleHookStep('SessionStart', event)
            const kinds = []
            let startAnswer
            const hookIsOver = new Promise((done) => (startAnswer = done))
            state.answerReport = async ({ kind }) => {
              kinds.push(kind)
              // The start goes out late enough to be alive after the hook.
              await (kind === 'end' ? later(800) : hookIsOver)
              return {
                ok: true,
                handoffs: [{ task_id: 't-1', note: 'stopped at the parser' }]
              }
            }
            const hook = async () => {
              const reply = {}
              await core.addHookRules('claude', 'PostToolUse', event, reply)
              const shown = reply.additionalContext ?? ''
              return shown.split('stopped at the parser').length - 1
            }
            assert.equal(await hook(), 0)
            assert.deepEqual(kinds, ['end', 'start'])
            startAnswer()
            await later(200)
            assert.equal(await hook(), 1)
            assert.deepEqual(kinds, ['end', 'start', 'start'])
            assert.equal(await hook(), 0)
            assert.equal(kinds.length, 3)
          },
          { projectDir, giveBack: daemon.answer }
        )
      } finally {
        rmSync(projectDir, { recursive: true, force: true })
      }
    })

    it('a session start with no time left still sends the wildcard after the reply', () =>
      withHook([RULE], async ({ core, daemon, written }) => {
        await core.rulesForHook({
          ...HOOK,
          room: 9000,
          contextEmptied: true,
          deadlineMs: 0
        })
        assert.deepEqual(daemon.givenBack, [])
        await written()
        assert.deepEqual(daemon.givenBack, ['*'])
        assert.deepEqual(daemon.calls, [])
      }))

    it('a settle that gets no answer ends soon', async () => {
      const daemon = trackedRules([RULE])
      await withDaemon(
        daemon.answer,
        async ({ core }) => {
          core.deferHookReplyConfirmation()
          await core.rulesForHook({ ...HOOK, sessionId: 's-slow', room: 9000 })
          const started = performance.now()
          await core.hookReplyWritten()
          core.deferHookReplyConfirmation(false)
          assert.ok(performance.now() - started < 1500)
        },
        { giveBack: () => null }
      )
    })

    it('with no known limit one long rule goes whole, several still share the normal room', () =>
      withHook(
        [rule('r1', 3000), rule('r2', 3000)],
        async ({ core, daemon, written }) => {
          const opts = { ...HOOK, room: 2000, noHardLimit: true }
          const first = await core.rulesForHook(opts)
          assert.ok(first.includes('r1 | xxx') && !first.includes('r2 | xxx'))
          await written()
          assert.match(await core.rulesForHook(opts), /r2 \| xxx/)
          await written()
          assertAllAnswered(daemon)
        }
      ))

    it('a deadline in the middle settles nothing and waits for no give-back', async () => {
      const daemon = trackedRules([rule('r1', 2500, '[')])
      let asks = 0
      const answer = (args) => {
        const reply = daemon.answer(args)
        return ++asks === 2 ? null : reply
      }
      await withDaemon(
        answer,
        async ({ core }) => {
          core.deferHookReplyConfirmation()
          const text = await core.rulesForHook({
            ...HOOK,
            room: 6000,
            deadlineMs: 400
          })
          assert.equal(text, blockOf(LINE))
          await core.hookReplyWritten()
          core.deferHookReplyConfirmation(false)
          assert.deepEqual(daemon.settled, [])
          // Only the unanswered ask carried a give-back; nothing waits for a
          // daemon that stopped answering, and what is unsettled expires there.
          assert.deepEqual(daemon.givenBack, [daemon.calls[0].request_id])
        },
        { giveBack: daemon.answer }
      )
    })

    it('a failure shows the could-not-be-loaded line', () =>
      withDaemon(
        () => ({ http: 503 }),
        async ({ core }) => {
          assert.equal(
            await core.rulesForHook({ ...HOOK, room: 9000 }),
            blockOf(LINE)
          )
        }
      ))

    it('file memory makes room for a rule that only fits without it, and is given back', async () => {
      const daemon = trackedRules([rule('r1', 6000)])
      const touch = (args) => {
        const reply = daemon.answer(args)
        if (!args.files?.length) return reply
        return {
          files: args.files.map((path) => ({
            path,
            memories: [
              {
                id: 'mem-1',
                delivery_key: 'mem-1#a',
                memory_type: 'rule',
                content: 'm'.repeat(5000)
              }
            ]
          }))
        }
      }
      await withDaemon(
        daemon.answer,
        async ({ core, calls }) => {
          core.deferHookReplyConfirmation()
          const event = {
            hook_event_name: 'PreToolUse',
            session_id: 's1',
            tool_name: 'Read',
            tool_input: { file_path: join(tmpdir(), 'a.ts') }
          }
          const reply = await core.handleHookEvent(event)
          const output = reply.hookSpecificOutput
          assert.match(output.additionalContext, /mmm/)
          const touched = calls.find((call) => call.files?.length).request_id
          await core.addHookRules('claude', 'PreToolUse', event, reply)
          assert.ok(output.additionalContext.includes('x'.repeat(6000)))
          assert.ok(!output.additionalContext.includes('mmm'))
          assert.equal(reply.systemMessage, undefined)
          assert.equal(output.permissionDecision, 'allow')
          await core.hookReplyWritten()
          core.deferHookReplyConfirmation(false)
          assert.ok(daemon.givenBack.includes(touched))
          assert.ok(!daemon.settled.includes(touched))
          assert.deepEqual(daemon.settled, [daemon.calls.at(-1).request_id])
        },
        { giveBack: touch }
      )
    })

    it('in Codex file memory stays when the rule is only named, and the rule is named once there is room', async () => {
      const daemon = trackedRules([rule('r1', 9000)])
      const touch = (args) => {
        const reply = daemon.answer(args)
        if (!args.files?.length) return reply
        return {
          files: args.files.map((path) => ({
            path,
            memories: [
              {
                id: 'mem-1',
                delivery_key: 'mem-1#a',
                memory_type: 'rule',
                content: '\u6f22'.repeat(2420)
              }
            ]
          }))
        }
      }
      await withDaemon(
        daemon.answer,
        async ({ core, calls }) => {
          core.deferHookReplyConfirmation()
          const event = {
            hook_event_name: 'PreToolUse',
            session_id: 's1',
            tool_name: 'Read',
            tool_input: { file_path: join(tmpdir(), 'a.ts') }
          }
          const reply = await core.handleHookEvent(event)
          const output = reply.hookSpecificOutput
          const memory = output.additionalContext
          assert.match(memory, /\u6f22{3}/)
          await core.addHookRules('codex', 'PreToolUse', event, reply)
          assert.equal(output.additionalContext, memory)
          const next = {}
          await core.addHookRules('codex', 'PostToolUse', event, next)
          const named = next.additionalContext ?? ''
          assert.match(named, /Not Shown\].*r1/)
          await core.hookReplyWritten()
          core.deferHookReplyConfirmation(false)
          const touched = calls.find((call) => call.files?.length).request_id
          assert.ok(daemon.settled.includes(touched))
          assert.ok(!daemon.givenBack.includes(touched))
        },
        { giveBack: touch }
      )
    })
  })
})
