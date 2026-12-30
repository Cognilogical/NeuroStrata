// Loaded into the agent's Node processes by `holdingCall`: while the file
// SMOKE_HELD_LOG exists, the daemon call SMOKE_HELD_CALL names gets no answer
// for longer than a plugin waits. Every other call goes to the daemon at once.
// A hook that made such a call writes its time and its output to that file.
import fs from 'node:fs'
import { setTimeout as sleep } from 'node:timers/promises'

const file = process.env.SMOKE_HELD_LOG
// A tool's name, or `<tool>:<kind of the report>`.
const [tool, kind] = process.env.SMOKE_HELD_CALL.split(':')

function isHeld(body) {
  if (typeof body !== 'string' || !body.includes(tool)) return false
  const { name, arguments: args } = JSON.parse(body).params ?? {}
  return name === tool && (!kind || args?.report?.kind === kind)
}

let held = false
let output = ''
const real = globalThis.fetch
globalThis.fetch = async (url, init) => {
  if (isHeld(init?.body) && fs.existsSync(file)) {
    held = true
    await sleep(8000, undefined, { signal: init.signal ?? undefined })
  }
  return real(url, init)
}
const write = process.stdout.write
process.stdout.write = function (chunk, ...rest) {
  output += chunk
  return write.call(this, chunk, ...rest)
}
process.on('exit', () => {
  if (!held || !fs.existsSync(file)) return
  const ms = Math.round(performance.now())
  fs.appendFileSync(file, `${JSON.stringify({ ms, output })}\n`)
})
