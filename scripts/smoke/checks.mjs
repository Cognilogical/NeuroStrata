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
import { moreChecks } from './more-cases.mjs'
import { clearChecks, sharedChecks } from './shared.mjs'

/** `moot`: why this agent cannot run the session at all in this run. */
export async function agentChecks(a, session, checks, moot) {
  // The first check of an agent also waits for its install and runs its
  // session; the later ones only read what that session recorded. An
  // installer of its own may take 13 minutes, and must fail with its own words.
  const limit = (a.installer ? 20 : 13) * MINUTE
  for (const [name, needs] of checks) {
    const judged = async () => {
      const s = await session()
      const checks = { ...firstChecks, ...nextChecks, ...liveChecks }
      // A case with a project of its own is judged against that project.
      await (
        checks[name] ??
        moreChecks[name] ??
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
    }
    await check(`${a.name} ${name}`, needs, limit, judged, { moot })
  }
}

/** Runs `fn` on the first call only; later calls share its result. */
export const once = (fn) => {
  let result
  return () => (result ??= fn())
}
