// Runs the checks of one agent session.
import { MINUTE, check } from './context.mjs'
import { blockedChecks } from './long-rules.mjs'
import {
  againChecks,
  bothChecks,
  compactedChecks,
  longChecks,
  manyChecks
} from './copilot.mjs'
import { firstChecks, liveChecks, nextChecks } from './first.mjs'
import { heldCallChecks } from './held-call.mjs'
import { frozenChecks, outageChecks, resumeChecks } from './outage.mjs'
import { clearChecks, sharedChecks } from './shared.mjs'

export async function agentChecks(a, session, checks) {
  // The first check of an agent also waits for its install and runs its
  // session; the later ones only read what that session recorded.
  for (const [name, needs] of checks)
    await check(`${a.name} ${name}`, needs, 13 * MINUTE, async () => {
      const s = await session()
      const checks = { ...firstChecks, ...nextChecks, ...liveChecks }
      // A case with a project of its own is judged against that project.
      await (
        checks[name] ??
        clearChecks[name] ??
        outageChecks[name] ??
        frozenChecks[name] ??
        heldCallChecks[name] ??
        resumeChecks[name] ??
        bothChecks[name] ??
        compactedChecks[name] ??
        manyChecks[name.replace(/-both$/, '')] ??
        longChecks[name.replace(/-both$/, '')] ??
        againChecks[name] ??
        blockedChecks[name.replace(/-both$/, '')] ??
        sharedChecks[name]
      )(s, a, s.project ?? a.project)
    })
}

/** Runs `fn` on the first call only; later calls share its result. */
export const once = (fn) => {
  let result
  return () => (result ??= fn())
}
