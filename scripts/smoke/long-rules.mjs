// A Golden Rule too long for a tool hook, ranked before one that fits.
import { marker, need, state } from './context.mjs'
import { judge, runSession } from './agents.mjs'
import { addClaudeHooks, longRule } from './copilot.mjs'
import { UUID, saveMemory } from './daemon.mjs'
import { clean } from './first.mjs'
import { caseProject } from './shared.mjs'

/** The two rules' sizes. A tool hook carries 10,000 characters in Claude Code,
 *  7,500 bytes in Codex, 10,240 characters in Copilot CLI, 10,000 in Hermes
 *  and 16,000 in Muse Code. */
const SIZES = {
  claude: [12_000, 8_000],
  codex: [9_000, 7_000],
  copilot: [12_000, 8_000],
  // Hermes cuts longer text, Muse Code drops it without a word.
  hermes: [12_000, 8_000],
  muse: [18_000, 12_000]
}

/** A pinned rule whose id begins as `start` says. Rules are handed out in the
 *  order of their ids, digits before letters. Ids are random, so the rule is
 *  replaced until it has such a one. */
async function rankedRule(p, size, start) {
  const word = marker('rule')
  const text = longRule(word, size)
  let id = await saveMemory(state.client, p, 'rule', text, {
    metadata: { pinned: true }
  })
  for (let tries = 0; !start.test(id); tries++) {
    need(tries < 40, 'no rule got the id this case needs')
    const reply = await state.client.call('neurostrata_supersede_memory', {
      namespace: p.ns,
      id,
      content: text,
      reason: 'another id'
    })
    const old = id
    id = reply.match(new RegExp(UUID.source, 'g'))?.find((x) => x !== old)
    need(id, `supersede_memory gave no id: ${reply.slice(0, 200)}`)
  }
  return { id, word, text }
}

/** Both rules come during the session, the long one first. */
export async function blockedRuleSession(a, beside = false) {
  const label = beside ? 'blocked-both' : 'blocked'
  const p = await caseProject(a, label)
  if (beside) await addClaudeHooks(p)
  const rules = []
  const look = () => a.look(p, p.plain)
  const turns = [
    async () => {
      const [size, fitting] = SIZES[a.name]
      const long = await rankedRule(p, size, /^[0-9]/)
      rules.push(long, await rankedRule(p, fitting, /^[a-f]/))
      return look()
    },
    look,
    look,
    { say: 'Done.' }
  ]
  const s = await runSession(a, p, turns, false, `-${label}`)
  return Object.assign(s, { project: p, rules })
}

export const blockedChecks = {
  'long-rule-ahead'(s) {
    const [long, fits] = s.rules
    judge(s, s.model.work[3], 'the session ended too soon')
    s.model.work.forEach((_, i) => {
      if (i === 0) return
      const n = s.model.added(i, fits.text)
      judge(s, n === 1, `request ${i} held the rule that fits ${n} times`)
      judge(
        s,
        s.model.added(i, `Long rule ${long.word} starts.`) === 0,
        `request ${i} held text of the rule that is too long`
      )
      judge(
        s,
        s.model.added(i, long.id) > 0,
        `request ${i} did not name the rule that is too long`
      )
    })
    clean(s)
  }
}
