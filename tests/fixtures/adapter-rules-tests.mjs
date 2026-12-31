import test from 'node:test'
import assert from 'node:assert/strict'
import { writeFileSync } from 'node:fs'
import {
  hookRunnerHost,
  RULES_FAILED_LINE,
  RULES_STALE_LINE
} from './golden-rules-daemon.mjs'

const RULE = 'claim a task first'
const count = (text, part) => text.split(part).length - 1

/**
 * How an adapter with a hook format of its own shows the daemon's rules, each
 * hook in a process of its own. `event(name, root)` is the hook input for the
 * host's event `name`, `parse(stdout)` the reply and `text(reply)` what the
 * model sees. `later` are the hooks after the start that show text, `silent`
 * those that show none, `launch` the one at a subagent's start.
 * `startIsTracked`: false where the host may drop the start's text, so that the
 * next hook sends the rules once more. `limit`: the most the host takes
 * from one hook, as `measure` counts a reply. `compact`: the event before a compaction, for a host that
 * runs no start after it. `compacted`: the one after it, which shows text.
 * `reportsAt`: the event that reports the start, if it isn't `start`.
 * `ownTool`: hook input for a call to a NeuroStrata tool.
 */
export function adapterRulesTests({
  label,
  runner,
  event,
  env,
  parse,
  text,
  start,
  later,
  silent,
  startIsTracked = true,
  launch,
  limit,
  measure = (reply) => reply.stdout?.length ?? text(reply).length,
  compact,
  compacted,
  reportsAt = start,
  ownTool
}) {
  const withHooks = hookRunnerHost({ runner, event, env, parse })
  const rulesCalls = (state) =>
    state.calls.filter(({ trigger }) => trigger === 'golden_rules')

  test(`${label}: the start brings the rules whole, and they are not sent again`, () =>
    withHooks(async ({ state, hook }) => {
      const long = {
        id: 'rule-2',
        text: `long ${'word '.repeat(limit ? 200 : 1000)}end`
      }
      state.rules = [state.rules[0], long]
      const first = text(await hook(start))
      assert.equal(count(first, RULE), 1, first)
      assert.equal(count(first, long.text), 1, first)
      if (!startIsTracked) {
        assert.ok(rulesCalls(state).every(({ stateless }) => stateless))
        assert.equal(count(text(await hook(later[0])), RULE), 1)
      }
      for (const name of later)
        assert.equal(count(text(await hook(name)), RULE), 0, name)
    }))

  test(`${label}: a changed rule comes with the next hook that shows text`, () =>
    withHooks(async ({ state, hook }) => {
      await hook(start)
      for (const name of later) {
        state.rules = [{ id: 'rule-1', text: `corrected before ${name}` }]
        const shown = text(await hook(name))
        assert.equal(count(shown, `corrected before ${name}`), 1, shown)
        assert.equal(count(text(await hook(name)), 'corrected'), 0, name)
      }
    }))

  test(`${label}: hooks that show nothing never ask`, () =>
    withHooks(async ({ state, hook }) => {
      for (const name of silent) {
        assert.equal(count(text(await hook(name)), RULE), 0, name)
        assert.deepEqual(rulesCalls(state), [], name)
      }
      assert.equal(count(text(await hook(later[0])), RULE), 1)
    }))

  test(`${label}: a start without the daemon shows the saved rules, marked`, () =>
    withHooks(async ({ daemon, hook, sessionFile }) => {
      writeFileSync(
        sessionFile,
        JSON.stringify({
          namespace: 'hook-rules',
          golden_rules: ['[rule] rule-1: the saved rule']
        })
      )
      await daemon.stop()
      const shown = text(await hook(start))
      assert.ok(shown.includes('the saved rule'), shown)
      assert.ok(shown.includes(RULES_STALE_LINE), shown)
      assert.ok(!shown.includes(RULES_FAILED_LINE), shown)
      await daemon.listen()
      assert.equal(count(text(await hook(later[0])), RULE), 1)
    }))

  test(`${label}: a start answered late has its handoff note shown once, past hooks without text`, () =>
    withHooks(async ({ state, daemon, hook, sessionFile }) => {
      const golden_rules = ['[rule] rule-1: the saved rule']
      writeFileSync(
        sessionFile,
        JSON.stringify({ namespace: 'hook-rules', golden_rules })
      )
      state.reportReply = {
        ok: true,
        handoffs: [{ task_id: 't-1', note: 'Carry on' }]
      }
      await daemon.stop()
      assert.equal(count(text(await hook(reportsAt)), 'Carry on'), 0)
      await daemon.listen()
      for (const name of silent.filter((each) => each !== reportsAt))
        for (const extra of [{}, ownTool])
          assert.equal(count(text(await hook(name, extra)), 'Carry on'), 0)
      const shown = [await hook(later[0]), await hook(later[0])].map(text)
      assert.deepEqual(
        shown.map((each) => count(each, 'Carry on')),
        [1, 0]
      )
      assert.equal(count(shown[0], RULE), 1)
    }))

  test(`${label}: a reply that was never read gives its rules back`, () =>
    withHooks(async ({ hook }) => {
      await hook(later[0], {}, { closeStdout: true })
      assert.equal(count(text(await hook(later[0])), RULE), 1)
    }))

  if (limit)
    test(`${label}: no reply goes over the host's limit, and what waits comes later`, () =>
      withHooks(async ({ state, hook }) => {
        const rule = (id, size) => ({
          id,
          text: `${id} ${'"x'.repeat(size / 2)}.`
        })
        const fits = [1, 2, 3].map((n) => rule(`fits-${n}`, limit * 0.4))
        const tooLong = rule('too-long', limit)
        state.rules = [...fits, tooLong]
        const replies = []
        for (const name of [start, later[0], later[0], later[0]]) {
          const reply = await hook(name)
          replies.push(text(reply))
          const size = measure(reply)
          assert.ok(size <= limit, `${size} of ${limit}`)
        }
        assert.ok(!fits.every((one) => replies[0].includes(one.text)))
        for (const one of fits)
          assert.equal(count(replies.join('\n'), one.text), 1, one.id)
        assert.ok(!replies.join('\n').includes(tooLong.text))
        assert.match(replies.join('\n'), /Not Shown\][^\n]*too-long/)
      }))

  if (launch)
    test(`${label}: a subagent gets the rules once, beside its parent's`, () =>
      withHooks(async ({ hook }) => {
        const agent = { agent_id: 'agent-1' }
        await hook(start)
        assert.equal(count(text(await hook(launch, agent)), RULE), 1)
        for (const name of later) {
          assert.equal(count(text(await hook(name, agent)), RULE), 0, name)
          assert.equal(count(text(await hook(name)), RULE), 0, name)
        }
      }))

  if (compacted)
    test(`${label}: the hook after a compaction brings the rules again`, () =>
      withHooks(async ({ hook }) => {
        await hook(start)
        assert.equal(count(text(await hook(later[0])), RULE), 0)
        assert.equal(count(text(await hook(compacted)), RULE), 1)
        assert.equal(count(text(await hook(later[0])), RULE), 0)
      }))

  if (compact)
    test(`${label}: the rules come again after a compaction`, () =>
      withHooks(async ({ hook }) => {
        await hook(later[0])
        assert.equal(count(text(await hook(later[0])), RULE), 0)
        await hook(compact)
        assert.equal(count(text(await hook(later[0])), RULE), 1)
      }))
}
