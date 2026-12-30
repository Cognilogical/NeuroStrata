// Loaded into the agent's Node processes by `slowLookup`: while the file
// SMOKE_SLOW_LOOKUP names exists, a `neurostrata_task_list` call gets no answer
// for longer than a plugin waits. Every other call goes to the daemon at once.
import fs from 'node:fs'
import { setTimeout as sleep } from 'node:timers/promises'

const file = process.env.SMOKE_SLOW_LOOKUP
const real = globalThis.fetch
globalThis.fetch = async (url, init) => {
  const body = typeof init?.body === 'string' ? init.body : ''
  if (body.includes('"neurostrata_task_list"') && fs.existsSync(file)) {
    fs.appendFileSync(file, 'held\n')
    await sleep(8000, undefined, { signal: init.signal ?? undefined })
  }
  return real(url, init)
}
