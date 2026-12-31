// The smoke run's capture log: one JSON line per model request, model call,
// call result and driver event, for scripts/harness-pages.mjs. It has its
// own budget and never throws, so it can't change a smoke verdict.
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'

const HEADERS = ['anthropic-beta', 'anthropic-version', 'openai-beta']
const HOW = ['requested', 'observed', 'inferred']

/** The fixed label of a model route; the path itself is never written. */
export function routeLabel(urlPath) {
  const route = String(urlPath ?? '').split('?')[0]
  if (route.endsWith('/count_tokens')) return 'count_tokens'
  if (route.endsWith('/messages')) return 'messages'
  if (route.endsWith('/responses')) return 'responses'
  if (route.endsWith('/chat/completions')) return 'chat'
  if (route.endsWith(':streamGenerateContent')) return 'gemini'
  return 'other'
}

const short = (value) =>
  createHash('sha256').update(String(value)).digest('hex').slice(0, 12)

/** A deep copy of a request body with the cache-key fields hashed, for the
 *  copy written to disk. The body the checks read is left unchanged. */
export function redactForDisk(body) {
  const walk = (v, key) => {
    if (Array.isArray(v)) return v.map((x) => walk(x))
    if (!v || typeof v !== 'object') return v
    const out = {}
    for (const [k, x] of Object.entries(v)) {
      if (k === 'prompt_cache_key' && typeof x === 'string') out[k] = short(x)
      else if (key === 'metadata' && k === 'user_id' && typeof x === 'string')
        out[k] = short(x)
      else if (key === 'cache_control' && k === 'id' && typeof x === 'string')
        out[k] = short(x)
      else out[k] = walk(x, k)
    }
    return out
  }
  return walk(body)
}

export class CaptureLog {
  constructor(dir, { maxLines = 20000, maxBytes = 20e6 } = {}) {
    this.file = path.join(dir, 'capture.jsonl')
    this.maxLines = maxLines
    this.maxBytes = maxBytes
    this.lines = 0
    this.bytes = 0
    this.nextId = 0
    this.incomplete = false
  }
  write(line) {
    try {
      const text = JSON.stringify(line) + '\n'
      const size = Buffer.byteLength(text)
      if (this.lines + 1 > this.maxLines || this.bytes + size > this.maxBytes) {
        this.incomplete = true
        return
      }
      fs.appendFileSync(this.file, text)
      this.lines += 1
      this.bytes += size
    } catch {
      this.incomplete = true
    }
  }
  /** Records one request and returns its id, reserved in arrival order. */
  request({ model, scenario, session, route, headers, body, kind, line }) {
    const id = this.nextId++
    try {
      const kept = {}
      for (const [k, v] of Object.entries(headers ?? {}))
        if (HEADERS.includes(k.toLowerCase())) kept[k.toLowerCase()] = String(v)
      this.write({
        t: 'request',
        id,
        model,
        scenario: scenario ?? null,
        session: session ?? 'unknown',
        route: routeLabel(route),
        kind,
        headers: kept,
        bytes: body === undefined ? 0 : Buffer.byteLength(JSON.stringify(body)),
        ...(line === undefined ? {} : { line })
      })
    } catch {
      this.incomplete = true
    }
    return id
  }
  call({ model, callId, fromRequest, neurostrata, driverWait }) {
    this.write({
      t: 'call',
      model,
      callId,
      fromRequest,
      neurostrata: !!neurostrata,
      ...(driverWait ? { driverWait: true } : {})
    })
  }
  result({ model, callId, inRequest }) {
    this.write({ t: 'result', model, callId, inRequest })
  }
  event({ model, scenario, session, name, how, data }) {
    this.write({
      t: 'event',
      model,
      scenario: scenario ?? null,
      session: session ?? 'unknown',
      name,
      how: HOW.includes(how) ? how : 'inferred',
      ...(data === undefined ? {} : { data })
    })
  }
}
