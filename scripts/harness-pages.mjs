#!/usr/bin/env node
// Harness pages: one page per harness and mode saying what reaches the
// model, built offline from one smoke run's logs (run.json, capture.jsonl
// and the request bodies). How to run it: docs/features-api/ops/smoke-test.md
import fs from 'node:fs'
import path from 'node:path'
import { createInterface } from 'node:readline'
import { createHash } from 'node:crypto'
import { fileURLToPath } from 'node:url'
import { parseArgs } from 'node:util'
import { markerKind } from './smoke-manifest.mjs'
import { REFUSED_KIND } from './smoke-model.mjs'

const MAX_LINE = 5 * 1024 * 1024
const MAX_FILE = 250 * 1024 * 1024
const MAX_RUN = 1024 * 1024 * 1024

class Refused extends Error {}

/** Reads a JSON-lines file one line at a time, within the limits. */
async function readLines(file, where, budget) {
  const size = fs.statSync(file).size
  if (size > MAX_FILE)
    throw new Refused(`${where}: ${path.basename(file)} is over 250 MB`)
  budget.used += size
  if (budget.used > MAX_RUN) throw new Refused(`${where}: the run is over 1 GB`)
  const out = []
  let n = 0
  const input = fs.createReadStream(file, { encoding: 'utf8' })
  for await (const line of createInterface({ input, crlfDelay: Infinity })) {
    n++
    if (!line) continue
    if (Buffer.byteLength(line) > MAX_LINE)
      throw new Refused(
        `${where}: ${path.basename(file)} line ${n} is over 5 MB`
      )
    try {
      out.push(JSON.parse(line))
    } catch {
      throw new Refused(
        `${where}: ${path.basename(file)} line ${n} is malformed or cut off`
      )
    }
  }
  return out
}

const KINDS = [
  'work',
  'step',
  'summary',
  'other',
  'count_tokens',
  'models',
  'unserved',
  REFUSED_KIND
]
/** Kinds that ask the model nothing, or got no answer. */
const NOT_SERVED = ['count_tokens', 'models', 'unserved', REFUSED_KIND]

/** Loads the run in `dir` (the folder holding run.json, or one whose logs/
 *  holds it). Refuses a run that is not whole unless `partial`. */
export async function loadRun(dir, { partial = false } = {}) {
  const at = [dir, path.join(dir, 'logs')].find((d) =>
    fs.existsSync(path.join(d, 'run.json'))
  )
  if (!at) throw new Refused(`${dir}: no run.json, so this is not a smoke run`)
  const budget = { used: 0 }
  let manifest
  try {
    const text = fs.readFileSync(path.join(at, 'run.json'), 'utf8')
    if (Buffer.byteLength(text) > MAX_LINE)
      throw new Refused(`${dir}: run.json is over 5 MB`)
    manifest = JSON.parse(text)
  } catch (e) {
    if (e instanceof Refused) throw e
    throw new Refused(`${dir}: run.json is malformed`)
  }
  if (manifest.log_schema !== 1)
    throw new Refused(
      `${dir}: log_schema ${manifest.log_schema} is not the version this script reads (1)`
    )
  // The privacy check needs the names of the run's machine.
  const hashes = manifest.private_names_sha256
  const lengths = manifest.private_name_lengths
  if (
    !Array.isArray(hashes) ||
    !hashes.length ||
    !hashes.every((h) => /^[0-9a-f]{64}$/.test(h)) ||
    !Array.isArray(lengths) ||
    !lengths.length ||
    !lengths.every((n) => Number.isInteger(n) && n > 0)
  )
    throw new Refused(
      `${dir}: run.json has no usable private-name data, so pages cannot be checked`
    )
  // Pages are built from the plan, so a run without one would render empty.
  if (!Array.isArray(manifest.planned) || !manifest.planned.length)
    throw new Refused(`${dir}: run.json has no session plan`)
  const planned = manifest.planned
  const outcomes = manifest.outcomes ?? {}
  const keys = new Set(planned.map((p) => p.key))
  const unplanned = Object.keys(outcomes).filter((k) => !keys.has(k))
  if (unplanned.length)
    throw new Refused(
      `${dir}: outcomes ${unplanned.join(', ')} are not in the plan`
    )
  for (const h of manifest.harnesses ?? [])
    if (!planned.some((p) => p.harness === h.name && p.mode === h.mode))
      throw new Refused(`${dir}: ${h.name} ${h.mode} has no planned session`)
  // A page is made per harness entry; a planned one without an entry would
  // leave the last run's page in place.
  for (const p of planned)
    if (
      !(manifest.harnesses ?? []).some(
        (h) => h.name === p.harness && h.mode === p.mode
      )
    )
      throw new Refused(`${dir}: ${p.key} has no harness entry`)
  const skipped = manifest.options?.skip ?? []
  const missing = planned.map((p) => p.key).filter((k) => outcomes[k] !== 'ran')
  const problems = []
  if (manifest.state !== 'complete')
    problems.push(`the run was ${manifest.state}`)
  const failed = planned.filter((p) => outcomes[p.key] === 'failed to run')
  if (failed.length)
    problems.push(`${failed.map((p) => p.key).join(', ')} failed to run`)
  const notRun = planned.filter(
    (p) => outcomes[p.key] !== 'ran' && outcomes[p.key] !== 'failed to run'
  )
  if (notRun.length)
    problems.push(
      `${notRun.map((p) => `${p.key} (${outcomes[p.key] ?? 'no outcome'})`).join(', ')} did not run whole`
    )
  if (manifest.capture_incomplete) problems.push('its capture is incomplete')
  if (skipped.length)
    problems.push(`it was started with --skip ${skipped.join(',')}`)
  if (problems.length && !partial)
    throw new Refused(
      `${dir}: ${problems.join('; ')}. Pages come only from a whole run; pass --partial to make pages that say what is missing`
    )

  const capture = fs.existsSync(path.join(at, 'capture.jsonl'))
    ? await readLines(path.join(at, 'capture.jsonl'), dir, budget)
    : []
  if (!capture.length && !partial)
    throw new Refused(`${dir}: capture.jsonl is missing or empty`)
  // run.json counts the lines the capture wrote; a copy that lost whole
  // lines no longer matches.
  if (capture.length !== manifest.capture_lines) {
    const lost =
      manifest.capture_lines === undefined
        ? 'run.json has no capture line count'
        : `capture has ${capture.length} lines, run.json says ${manifest.capture_lines}`
    if (!partial) throw new Refused(`${dir}: ${lost}`)
    problems.push(lost)
  }

  const scenarios = new Map(
    planned.map((p) => [
      p.key,
      { ...p, requests: [], calls: [], results: [], events: [] }
    ])
  )
  const scenarioOf = new Map()
  const refs = new Set()
  const bucket = (key, line) => {
    if (!scenarios.has(key))
      throw new Refused(
        `${dir}: a ${line.t} record of ${line.model} belongs to no planned session (${key})`
      )
    return scenarios.get(key)
  }
  const bodies = new Map()
  const bodyOf = async (model, line) => {
    if (!bodies.has(model)) {
      const file = path.join(at, `${model}-requests.jsonl`)
      bodies.set(
        model,
        fs.existsSync(file) ? await readLines(file, dir, budget) : []
      )
    }
    return bodies.get(model)[line]
  }
  for (const line of capture) {
    if (!['request', 'event', 'call', 'result'].includes(line?.t))
      throw new Refused(
        `${dir}: capture has a record of unknown type ${line?.t}`
      )
    if (line.t === 'request') {
      scenarioOf.set(line.model, line.scenario)
      if (!KINDS.includes(line.kind))
        throw new Refused(
          `${dir}: request ${line.id} has kind ${line.kind}, which this script does not know`
        )
      // Bodies come only from the requests file the capture points at.
      const { body: _inline, ...request } = line
      if (
        line.line === undefined &&
        ['work', 'step', 'summary', 'other'].includes(line.kind)
      ) {
        const none = `request ${line.id} has no body reference`
        if (!partial) throw new Refused(`${dir}: ${none}`)
        if (!problems.includes(none)) problems.push(none)
      }
      if (line.line !== undefined) {
        const ref = `${line.model}:${line.line}`
        if (refs.has(ref))
          throw new Refused(
            `${dir}: request ${line.id} points at the same body as another (${ref})`
          )
        refs.add(ref)
        const stored = await bodyOf(line.model, line.line)
        if (stored && stored.kind !== line.kind)
          throw new Refused(
            `${dir}: request ${line.id} is captured as ${line.kind} but stored as ${stored.kind}`
          )
        const body = stored?.body
        if (!body || typeof body !== 'object' || Array.isArray(body)) {
          const none = `request ${line.id} has no body in ${line.model}-requests.jsonl`
          if (!partial) throw new Refused(`${dir}: ${none}`)
          if (!problems.includes(none)) problems.push(none)
        } else request.body = body
      }
      bucket(line.scenario, line).requests.push(request)
    } else if (line.t === 'event') {
      bucket(line.scenario ?? scenarioOf.get(line.model), line).events.push(
        line
      )
    } else if (line.t === 'call') {
      bucket(scenarioOf.get(line.model), line).calls.push(line)
    } else if (line.t === 'result') {
      bucket(scenarioOf.get(line.model), line).results.push(line)
    }
  }
  // The model refuses requests past its capture limit, so later ones are
  // missing from the page.
  const refused = planned.flatMap((p) =>
    scenarios.get(p.key).requests.filter((r) => r.kind === REFUSED_KIND)
  ).length
  if (refused) {
    const lost = `${refused} request${refused === 1 ? ' was' : 's were'} refused at the capture limit`
    if (!partial) throw new Refused(`${dir}: ${lost}`)
    problems.push(lost)
  }
  // Every session that ran must show at least one request with a body.
  for (const p of planned)
    if (
      outcomes[p.key] === 'ran' &&
      !scenarios.get(p.key)?.requests.some(isServed)
    ) {
      const none = `${p.key}: no request reached the model`
      if (!partial) throw new Refused(`${dir}: ${none}`)
      problems.push(none)
    }
  return { dir, manifest, scenarios, missing, skipped, problems }
}

// ------------------------------------------------------------ analysis

/** A request the model answered, with its body: what a page shows. */
const isServed = (r) => !!r.body && !NOT_SERVED.includes(r.kind)

const API = {
  messages: 'anthropic',
  responses: 'responses',
  chat: 'chat',
  gemini: 'gemini'
}
const TITLES = {
  claude: 'Claude Code',
  codex: 'Codex',
  opencode: 'OpenCode',
  copilot: 'Copilot CLI',
  pi: 'Pi',
  hermes: 'Hermes',
  antigravity: 'Antigravity CLI',
  muse: 'Muse Code'
}
const digest = (v) =>
  createHash('sha256')
    .update(JSON.stringify(v ?? null))
    .digest('hex')
const bytes = (s) => Buffer.byteLength(s)
// A piece's size once run-specific values are placeholders, so it does not
// change from run to run.
const sized = (s) => bytes(normalize(s, new Map()))

/** A request body's parts in the order the API reads them. */
export function parts(body, api) {
  const part = (name, value) => ({
    name,
    bytes: bytes(JSON.stringify(value ?? null)),
    digest: digest(value),
    value
  })
  const out = []
  if (!body) return out
  // The scripted model keeps a Gemini request in this shape.
  if (api === 'anthropic' || api === 'gemini') {
    out.push(part('tools', body.tools ?? []), part('system', body.system ?? ''))
    ;(body.messages ?? []).forEach((m, i) => out.push(part(`message[${i}]`, m)))
  } else if (api === 'responses') {
    out.push(
      part('instructions', body.instructions ?? ''),
      part('tools', body.tools ?? [])
    )
    ;(body.input ?? []).forEach((m, i) => out.push(part(`message[${i}]`, m)))
  } else {
    const messages = body.messages ?? []
    const told = messages.filter((m) => /^(system|developer)$/.test(m.role))
    out.push(part('tools', body.tools ?? []), part('instructions', told))
    messages.forEach((m, i) => {
      if (!/^(system|developer)$/.test(m.role))
        out.push(part(`message[${i}]`, m))
    })
  }
  return out
}

// Values that change from run to run, replaced by `kind#n` in order of first
// sighting, so pages and comparisons do not depend on them.
const VARYING = [
  [
    /\b(?:liverule|newrule|rule|fact|look|note|label|edit)[0-9a-f]{12}\b/g,
    (v) => markerKind(v) ?? 'marker'
  ],
  [/\b[0-9a-f]{32,}\b/g, () => 'hash'],
  [/\b(?:call|msg|fc|ctc|resp|chat)_smoke\d+\b/g, () => 'call'],
  [
    /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/gi,
    () => 'id'
  ],
  [/\b(?:toolu|ses|prt|msg|call|thread)_[A-Za-z0-9]{8,}\b/g, () => 'id'],
  // Codex lists its running shell sessions by number: each number inside
  // the block, not one already in a placeholder.
  [/<command_sessions>[^<]*/g, () => 'session', /(?<![#\d])\d+/g],
  [
    /\d{4}-\d\d-\d\d(?:[T ]\d\d:\d\d(?::\d\d(?:\.\d+)?)?(?:Z|[+-]\d\d:?\d\d)?)?/g,
    () => 'time'
  ],
  [/(?:\b[A-Za-z]:)?(?:[\\/][\w.@~-]+){2,}[\\/]?/g, () => 'path']
]

/** `text` with each varying value replaced by its placeholder. */
export function normalize(text, placeholders) {
  let out = String(text)
  const swap = (kindOf) => (v) => {
    if (/^[a-z]+#\d+$/.test(v)) return v
    if (!placeholders.has(v)) {
      const kind = kindOf(v)
      const n = [...placeholders.values()].filter((p) =>
        p.startsWith(kind + '#')
      ).length
      placeholders.set(v, `${kind}#${n + 1}`)
    }
    return placeholders.get(v)
  }
  for (const [pattern, kindOf, inside] of VARYING)
    out = out.replace(pattern, (v) =>
      inside ? v.replace(inside, swap(kindOf)) : swap(kindOf)(v)
    )
  return out
}

/** The first part that differs between two requests of one session: raw,
 *  and once varying values are replaced. Each is a part name or `none`. */
export function firstDifference(prev, cur, placeholders, api = 'anthropic') {
  const [a, b] = [parts(prev, api), parts(cur, api)]
  const names = [...new Set([...a.map((p) => p.name), ...b.map((p) => p.name)])]
  const at = (list, name) => list.find((p) => p.name === name)
  const order = (name) =>
    name.startsWith('message[')
      ? 1000 + Number(name.slice(8, -1))
      : names.indexOf(name)
  names.sort((x, y) => order(x) - order(y))
  const first = (same) =>
    names.find((n) => {
      const [x, y] = [at(a, n), at(b, n)]
      return !x || !y || !same(x, y)
    }) ?? 'none'
  const norm = (p) => normalize(JSON.stringify(p.value ?? null), placeholders)
  return {
    raw: first((x, y) => x.digest === y.digest),
    normalized: first((x, y) => norm(x) === norm(y))
  }
}

/** Whose request this is: `own` (the session's), `inferred` (a Codex
 *  request without the parent's prompt, the rule the existing check uses)
 *  or `unknown`. */
export function attribution(request, run) {
  if (!request.body || request.session === 'unknown') return 'unknown'
  const scenario = run.scenarios.get(request.scenario)
  // Only a session that spawns a subagent has requests that are not its
  // own; elsewhere (a compaction drops the first prompt) all are.
  const spawns =
    scenario?.scenario === 'child' ||
    (scenario?.events ?? []).some((e) => e.name === 'subagent-spawn')
  if (!spawns) return 'own'
  const said = (request.body.messages ?? request.body.input ?? [])
    .filter((m) => m.role === 'user')
    .map((m) => JSON.stringify(m.content ?? ''))
  if (said.some((t) => t.includes('Please start.'))) return 'own'
  // Sessions the driver opened with another prompt (OpenCode's second
  // session) are still the driver's own.
  const firstOfSession = scenario?.requests.find(
    (r) => r.body && r.session === request.session
  )
  if (firstOfSession === request && request.session !== 'main') return 'own'
  if (API[request.route] === 'responses') return 'inferred'
  return 'unknown'
}

const callIdOf = (v) => v?.tool_use_id ?? v?.call_id ?? v?.tool_call_id
const isOwnCall = (v) =>
  /^(tool_use|function_call|custom_tool_call)$/.test(v?.type)

/** Each piece of NeuroStrata text in a request: where it landed, its size,
 *  and whether it is a call result, a replay or a first delivery. */
export function pieces(request, run, prev) {
  const body = request.body
  if (!body) return []
  const api = API[request.route] ?? 'anthropic'
  const scenario = run.scenarios.get(request.scenario)
  const ours = new Set(
    (scenario?.calls ?? []).filter((c) => c.neurostrata).map((c) => c.callId)
  )
  const markers = (run.manifest.markers ?? []).map((m) => m.value)
  // A piece is a replay when the session's previous request held the same
  // text in the same place, whatever else changed around it.
  const before = prev ? pieces(prev, run) : []
  const found = []
  const delivery = (where, part, kind, text) =>
    before.some(
      (p) => p.kind === kind && p.where === where && p.sig === digest(text)
    )
      ? 'replay'
      : 'first'
  const kindIn = (text) => {
    const m = markers.find((v) => text.includes(v))
    return (m && markerKind(m)) ?? 'result'
  }
  const scan = (text, where, part, framesOnly = false) => {
    let rest = text
    const frames = [
      /\[NeuroStrata Active Context\][\s\S]*?\[NeuroStrata End Active Context\]/g,
      // A handoff ends at a blank line, the end, or a harness's closing tag.
      /\[NeuroStrata Handoffs?\][\s\S]*?(?=\n\n|\n?<\/system-reminder>|$)/g
    ]
    for (const [i, pattern] of frames.entries())
      for (const m of rest.matchAll(pattern)) {
        found.push({
          kind: i === 0 ? 'frame' : 'handoff',
          where,
          bytes: sized(m[0]),
          exact: true,
          delivery: delivery(where, part, i === 0 ? 'frame' : 'handoff', m[0]),
          sig: digest(m[0])
        })
        rest = rest.replace(m[0], '')
      }
    // A loose marker would take the size of the whole text around it.
    if (framesOnly) return
    const looseSig = (kind) =>
      markers
        .filter((v) => rest.includes(v) && (markerKind(v) ?? 'task') === kind)
        .sort()
        .join(' ')
    const kinds = new Set()
    for (const v of markers)
      if (rest.includes(v)) kinds.add(markerKind(v) ?? 'task')
    for (const kind of kinds)
      found.push({
        kind,
        where,
        bytes: sized(text),
        exact: false,
        // A loose marker is the same piece when the same markers stand there,
        // whatever prose is around them.
        delivery: delivery(where, part, kind, looseSig(kind)),
        sig: digest(looseSig(kind))
      })
  }
  const walk = (v, where, part) => {
    if (typeof v === 'string') return scan(v, where, part)
    if (!v || typeof v !== 'object') return
    if (isOwnCall(v)) return
    const id = callIdOf(v)
    if (id && !v.name && ours.has(id)) {
      // Claude Code appends its own <system-reminder> to a tool result, with
      // content that changes from run to run. It is left out of the result's
      // size, but a NeuroStrata hook's text inside it is still scanned.
      const content = v.content ?? v.output ?? ''
      const isReminder = (c) =>
        c?.type === 'text' && /^\s*<system-reminder>/.test(c.text)
      const own = Array.isArray(content)
        ? content.filter((c) => !isReminder(c))
        : content
      if (Array.isArray(content))
        for (const c of content.filter(isReminder))
          scan(
            c.text
              .replace(/^\s*<system-reminder>\s*/, '')
              .replace(/\s*<\/system-reminder>\s*$/, ''),
            `result:${id}`,
            part,
            true
          )
      const text = JSON.stringify(own)
      found.push({
        kind: kindIn(text),
        where: `result:${id}`,
        bytes: sized(text),
        exact: true,
        delivery: 'call result',
        sig: digest(text)
      })
      return
    }
    for (const [key, x] of Object.entries(v))
      if (key !== 'tool_calls') walk(x, where, part)
  }
  for (const part of parts(body, api))
    if (part.name !== 'tools') walk(part.value, part.name, part)
  return found
}

// ------------------------------------------------------------ pages

const NOT_SEEN = [
  "Billed tokens, cache hits and tokenizing: the scripted model can't show them."
]
const NOT_SEEN_CODEX = [
  'A second prompt in one run: the current driver sends one prompt per `codex exec`.',
  "The child's task: Codex sends it in an encrypted field, so the page can't show it."
]
const esc = (s) => String(s).replace(/[|\\`*_<>]/g, (c) => `\\${c}`)
const toolNames = (body) =>
  (body?.tools ?? [])
    .map((t) => t.name ?? t.function?.name ?? t.type ?? '?')
    .filter((n) => /^[A-Za-z0-9_.:-]+$/.test(n))
const cacheKey = (body) =>
  body?.prompt_cache_key ?? body?.metadata?.user_id ?? undefined

function instructionsOf(body, api, placeholders) {
  const size = (v) =>
    bytes(
      normalize(typeof v === 'string' ? v : JSON.stringify(v), placeholders)
    )
  if (['anthropic', 'gemini'].includes(api) && body.system)
    return `system, ${size(body.system)} B`
  if (api === 'responses') {
    // Codex sends its instructions as developer messages in the input,
    // beside or instead of the top-level field.
    const places = []
    if (body.instructions)
      places.push(`instructions, ${size(body.instructions)} B`)
    for (const role of ['system', 'developer']) {
      const told = (body.input ?? []).filter((m) => m.role === role)
      if (told.length)
        places.push(
          `${role} message${told.length > 1 ? `s ×${told.length}` : ''}, ${size(told)} B`
        )
    }
    if (places.length) return places.join(', and ')
  }
  if (api === 'chat') {
    const told = (body.messages ?? []).filter((m) =>
      /^(system|developer)$/.test(m.role)
    )
    if (told.length) return `instructions, ${size(told)} B`
  }
  const first = (body.messages ?? body.input ?? [])[0]
  return first ? `first message, ${size(first)} B` : 'none'
}

/** One page per harness and mode, as Markdown. */
export function render(run) {
  const pages = new Map()
  const m = run.manifest
  for (const h of m.harnesses ?? []) {
    // claude-code.md, not claude.md: on a case-insensitive file system
    // Claude Code would read claude.md as a CLAUDE.md instructions file.
    const file = `${h.name === 'claude' ? 'claude-code' : h.name}${h.mode === 'code' ? '-code' : ''}.md`
    const title = `${TITLES[h.name] ?? h.name}${h.mode === 'code' ? ' in Code Mode' : ''}`
    const keys = new Map()
    const alias = (k) => {
      if (!keys.has(k))
        keys.set(k, `key ${String.fromCharCode(65 + keys.size)}`)
      return keys.get(k)
    }
    const out = [
      `# What ${title} sends to the model`,
      '',
      `${esc(h.package)} ${esc(h.version)}, mode ${h.mode}, with NeuroStrata ${esc(m.versions?.new)}.`,
      '',
      'Generated by `scripts/harness-pages.mjs` from one smoke run against a scripted model. Sizes are in bytes after run-specific values (markers, ids, paths, times) are replaced by placeholders such as `rule#1`. No request text is copied here.',
      ''
    ]
    if (h.skipped_prompts)
      out.push(
        `Run with --skip-trust-prompts, which skips prompts of this agent: ${esc(h.skipped_prompts)}.`,
        ''
      )
    for (const what of h.not_tested ?? [])
      out.push(`Not tested in this run: ${esc(what)}.`, '')
    // A failed check does not drop requests, so it does not make the run
    // partial; the page says which checks failed for this harness.
    if (Array.isArray(m.failed_checks)) {
      // Older runs did not record the prefix; theirs followed this form.
      const label = h.checks ?? (h.mode === 'code' ? `${h.name}-code` : h.name)
      const mine = m.failed_checks
        .filter((c) => c.startsWith(`${label} `))
        .map((c) => esc(c.slice(label.length + 1).split(':')[0]))
      out.push(
        mine.length
          ? `Checks that failed for this harness in this run: ${mine.join(', ')}.`
          : 'No check for this harness failed in this run.',
        ''
      )
    }
    const reasons = run.problems ?? []
    if (reasons.length || run.missing.length || run.skipped.length) {
      out.push('> **Partial run.**')
      for (const r of reasons)
        if (!/ did not run whole$| failed to run$|--skip /.test(r))
          out.push(`> The ${esc(r.replace(/^its /, ''))}.`)
      if (run.skipped.length)
        out.push(`> Started with --skip ${esc(run.skipped.join(','))}.`)
      const mine = run.missing.filter((k) =>
        k.startsWith(`${h.name}/${h.mode}/`)
      )
      const inPart = mine.filter((k) => m.outcomes?.[k] === 'ran with trouble')
      const notRun = mine.filter((k) => !inPart.includes(k))
      const names = (list) => list.map((k) => esc(k.split('/')[2])).join(', ')
      if (inPart.length) out.push(`> Ran in part: ${names(inPart)}.`)
      if (notRun.length) out.push(`> Not run: ${names(notRun)}.`)
      out.push('')
    }
    const planned = (m.planned ?? []).filter(
      (p) => p.harness === h.name && p.mode === h.mode
    )
    const caching = []
    let waited = false
    for (const p of planned) {
      const s = run.scenarios.get(p.key) ?? {
        requests: [],
        calls: [],
        events: []
      }
      out.push(`## ${esc(p.scenario)}`, '')
      if (m.outcomes?.[p.key] === 'ran with trouble')
        out.push(
          'Ran in part: its driver stopped early, so later requests are missing.',
          ''
        )
      else if (m.outcomes?.[p.key] !== 'ran') {
        out.push(
          `Not run in this smoke run (${esc(m.outcomes?.[p.key] ?? 'no outcome')}).`,
          ''
        )
        continue
      }
      const waits = new Set(
        (s.calls ?? []).filter((c) => c.driverWait).map((c) => c.callId)
      )
      // Only the request that answers the wait itself: its last item is
      // the wait's result.
      const carriesWait = (r) => {
        const last = (r.body?.input ?? r.body?.messages ?? []).at(-1)
        return !!last && !last.name && waits.has(callIdOf(last))
      }
      const served = s.requests.filter(isServed)
      const work = served.filter((r) => !carriesWait(r))
      // Parents' requests first, then each child's: their interleaving
      // depends on timing, not on the harness.
      const tagged = work.map((r) => ({ r, who: attribution(r, run) }))
      const rows = [
        ...tagged.filter((t) => t.who === 'own'),
        ...tagged.filter((t) => t.who !== 'own')
      ]
      const ph = new Map()
      const last = new Map()
      const seenTools = new Map()
      out.push('#### Requests', '')
      out.push(
        '| # | session | route | instructions | tools | NeuroStrata pieces | first change (raw / after placeholders) | cache key |'
      )
      out.push('|---|---|---|---|---|---|---|---|')
      rows.forEach(({ r, who }, i) => {
        const api = API[r.route] ?? 'anthropic'
        const compared = who === 'own'
        const sessionKey = `${r.session}`
        const prev = compared ? last.get(sessionKey) : undefined
        const found = pieces(r, run, prev)
        const tools = toolNames(r.body)
        let toolText
        if (!seenTools.has(sessionKey) || !compared)
          toolText = tools.length ? tools.map(esc).join(', ') : 'none'
        else {
          const before = seenTools.get(sessionKey)
          const added = tools.filter((t) => !before.includes(t))
          const gone = before.filter((t) => !tools.includes(t))
          toolText =
            added.length || gone.length
              ? [
                  ...added.map((t) => `+${esc(t)}`),
                  ...gone.map((t) => `−${esc(t)}`)
                ].join(' ')
              : before.join() === tools.join()
                ? 'same'
                : 'reordered'
        }
        if (compared) seenTools.set(sessionKey, tools)
        const pieceText = found.length
          ? found
              .map((f) => {
                const where = normalize(f.where, ph)
                const size = f.exact
                  ? `${f.bytes} B`
                  : `inside a block of ${f.bytes} B`
                return `${f.kind} in ${esc(where)} (${size}, ${f.delivery})`
              })
              .join('; ')
          : '—'
        let change = 'not compared / not compared'
        if (compared && prev) {
          const d = firstDifference(prev.body, r.body, ph, api)
          change = `${esc(d.raw)} / ${esc(d.normalized)}`
        } else if (compared) {
          normalize(JSON.stringify(r.body), ph)
          change = 'first / first'
        }
        let key = 'not compared'
        if (compared) {
          const k = cacheKey(r.body)
          const pk = prev && cacheKey(prev.body)
          key = !k
            ? 'no cache key'
            : !prev
              ? alias(k)
              : !pk
                ? `${alias(k)}, previous had none`
                : `${alias(k)}, ${k === pk ? 'same' : 'changed'}`
        }
        const session =
          who === 'own' ? esc(r.session) : `${esc(r.session)} (${who})`
        out.push(
          `| ${i + 1} | ${session} | ${r.route} (${api}${['summary', 'step'].includes(r.kind) ? `, ${r.kind}` : ''}) | ${instructionsOf(r.body, api, ph)} | ${toolText} | ${pieceText} | ${change} | ${key} |`
        )
        if (compared) last.set(sessionKey, r)
        if (api === 'anthropic') {
          const marks = parts(r.body, api)
            .map((pt) => [
              pt.name,
              (
                JSON.stringify(pt.value ?? null).match(/"cache_control":/g) ??
                []
              ).length
            ])
            .filter(([, n]) => n > 0)
          const total = marks.reduce((t, [, n]) => t + n, 0)
          if (total)
            caching.push(
              `${esc(p.scenario)} request ${i + 1}: ${total} breakpoint${total > 1 ? 's' : ''} (${marks.map(([n, k]) => (k > 1 ? `${n} ×${k}` : n)).join(', ')})`
            )
        }
      })
      if (waits.size || (p.scenario === 'child' && h.name === 'codex'))
        waited = true
      out.push('')
      out.push('#### Events', '')
      const events = (s.events ?? []).map(
        (e) => `- \`${esc(e.name)}\` (${e.how}, ${esc(e.session)})`
      )
      out.push(...(events.length ? events : ['- none recorded']), '')
      out.push('#### Other requests', '')
      const other = {}
      for (const r of s.requests)
        if (!isServed(r))
          other[r.kind === 'unserved' ? 'other' : r.kind] =
            (other[r.kind === 'unserved' ? 'other' : r.kind] ?? 0) + 1
      const list = Object.entries(other).map(([k, n]) => `- ${k}: ${n}`)
      out.push(...(list.length ? list : ['- none']), '')
      if (waited && h.name === 'codex' && p.scenario === 'child')
        out.push(
          'Where the child was still running, the driver waited for the child with a shell call; the request that carries that call is left out.',
          ''
        )
    }
    out.push('## Caching', '')
    out.push(
      'Each request is compared with the previous request of the same session, part by part in the order the API reads them. That shows what the harness changed between requests, not what a provider caches.',
      ''
    )
    out.push(
      ...(caching.length
        ? caching.map((c) => `- ${c}`)
        : ['- No explicit `cache_control` breakpoints.']),
      ''
    )
    out.push('## Not seen', '')
    for (const line of [
      ...NOT_SEEN,
      ...(h.name === 'codex' ? NOT_SEEN_CODEX : [])
    ])
      out.push(`- ${line}`)
    out.push('')
    pages.set(file, out.join('\n'))
  }
  return pages
}

// ------------------------------------------------------------ privacy, publish

/** What would make a page or fixture unsafe to commit. */
export function privacyProblems(text, run) {
  const problems = []
  const lines = String(text).split('\n')
  const hashes = new Set(run?.manifest?.private_names_sha256 ?? [])
  const lengths = run?.manifest?.private_name_lengths ?? []
  const checks = [
    [
      // Only the local host name matches in any case: public URL paths such
      // as /users/<name> on an API host stay allowed.
      /(?:^|[\s()`'"=:|,[>])~?\/[\w.@~-]+(?:\/[\w.@~-]+)+|\/\/(?:[Ll][Oo][Cc][Aa][Ll][Hh][Oo][Ss][Tt]|127(?:\.\d+){3}|\[::1\])?(?::\d+)?\/[\w.@~-]+\/[\w.@~-]+|\/\/[^\s/]+\/(?:Users|home|root)\/[\w.@~-]+/,
      'an absolute Unix path'
    ],
    [/\b[A-Za-z]:\\|\\\\[\w.-]+/, 'a Windows path'],
    [/\b[a-z][a-z0-9+.-]*:\/\/[^\s/:@]+:[^\s/@]+@/i, 'a URL with credentials'],
    [
      /(?<![A-Za-z0-9])(?:sk-[A-Za-z0-9_-]{6,}|gh[pousr]_[A-Za-z0-9]{6,}|github_pat_\w{6,}|(?:AKIA[0-9A-Z]{16}|[0-9a-fA-F]{32,})(?![A-Za-z0-9]))|[A-Za-z0-9+/]{40,}={0,2}/,
      'something shaped like a key'
    ]
  ]
  let section = 'the header'
  lines.forEach((raw, i) => {
    // Checked as a reader sees it, with markdown escapes removed.
    const line = raw.replace(/\\([\\`*_{}[\]()#+.!|<>-])/g, '$1')
    section = /^## (.+)$/.exec(line)?.[1] ?? section
    const at = `line ${i + 1}, section "${section}"`
    for (const [pattern, what] of checks) {
      const m = pattern.exec(line)
      if (!m) continue
      const found = m[0].trim()
      // A key is shown only by its first characters.
      const shown = what.includes('key') ? `${found.slice(0, 6)}…` : found
      problems.push(`${at}: ${what}: ${shown}`)
    }
    // Each token, and every run of its pieces between dots, dashes and
    // underscores, so a name joined to other words is still found.
    for (const word of (line.match(/[A-Za-z0-9._-]+/g) ?? []).flatMap((t) =>
      spans(t, lengths)
    ))
      if (hashes.has(createHash('sha256').update(word).digest('hex'))) {
        problems.push(`${at}: a private name from the run's machine`)
        break
      }
  })
  return problems
}

/** A token and each run of its neighboring pieces as long as a private
 *  name. Each separator splits, so a name that starts or ends with one is
 *  found; only spans of a name's length are hashed, which keeps long
 *  tokens cheap. */
function spans(token, lengths) {
  const sep = (i) => '._-'.includes(token[i])
  const out = [token]
  for (let s = 0; s <= token.length; s++) {
    if (s > 0 && !sep(s - 1)) continue
    for (const n of lengths) {
      const e = s + n
      if (e <= token.length && (e === token.length || sep(e)))
        out.push(token.slice(s, e))
    }
  }
  return out
}

const MAX_PAGE = 200 * 1024
const escapeRe = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
const alive = (pid) => {
  try {
    process.kill(pid, 0)
    return true
  } catch (e) {
    return e.code === 'EPERM'
  }
}
const sectionAt = (text, offset) =>
  [...text.slice(0, offset).matchAll(/^## (.+)$/gm)].at(-1)?.[1] ?? 'the header'

/** Writes all pages as one step: a lock, a temporary folder, checks, then a
 *  swap. On any failure the old pages stay. */
export async function publish(
  pages,
  outDir,
  {
    run,
    writeFile = fs.writeFileSync,
    waitMs = 10_000,
    removeOld = (dir) => fs.rmSync(dir, { recursive: true, force: true }),
    removeLock = (file) => fs.rmSync(file, { force: true })
  } = {}
) {
  outDir = path.resolve(outDir)
  fs.mkdirSync(path.dirname(outDir), { recursive: true })
  const lock = outDir + '.lock'
  const until = Date.now() + waitMs
  let fd
  for (;;) {
    try {
      fd = fs.openSync(lock, 'wx')
      fs.writeSync(fd, String(process.pid))
      break
    } catch (e) {
      if (e.code !== 'EEXIST') throw e
      let holder = 0
      try {
        holder = Number(fs.readFileSync(lock, 'utf8'))
      } catch {}
      // A lock whose process is gone is left for a person to remove:
      // taking it over automatically can let two runs in at once.
      if (holder && !alive(holder))
        throw new Error(
          `${lock} was left by process ${holder}, which is gone; delete it and run again`
        )
      if (Date.now() > until)
        throw new Error(
          holder
            ? `${outDir} is locked by another run (${lock})`
            : `${lock} has no pid (a run was stopped while taking it); delete it if no other run is writing pages`
        )
      await new Promise((ok) => setTimeout(ok, 100))
    }
  }
  const parent = path.dirname(outDir)
  const base = path.basename(outDir)
  // Staging names no person would pick, so cleanup never touches theirs.
  const tmp = `${outDir}.harness-pages-tmp-${process.pid}`
  const old = `${outDir}.harness-pages-old-${process.pid}`
  try {
    // Leftovers of a crashed run: its old pages come back if the output
    // folder is gone; only folders this script names are touched.
    const ours = (kind) =>
      fs
        .readdirSync(parent)
        .filter((f) =>
          new RegExp(`^${escapeRe(base)}\\.harness-pages-${kind}-\\d+$`).test(f)
        )
    const olds = ours('old')
    if (!fs.existsSync(outDir) && olds.length === 1)
      fs.renameSync(path.join(parent, olds[0]), outDir)
    for (const f of [
      ...ours('tmp'),
      ...(fs.existsSync(outDir) ? ours('old') : [])
    ])
      fs.rmSync(path.join(parent, f), { recursive: true, force: true })
    const problems = []
    for (const [name, text] of pages) {
      if (bytes(text) > MAX_PAGE)
        problems.push(
          `${name} is over 200 KB, in section "${sectionAt(text, MAX_PAGE)}"`
        )
      for (const p of privacyProblems(text, run)) problems.push(`${name} ${p}`)
    }
    if (problems.length)
      throw new Error(`no page written:\n${problems.join('\n')}`)
    fs.mkdirSync(tmp)
    for (const [name, text] of pages) writeFile(path.join(tmp, name), text)
    // Files this run does not make (another harness, a page written by
    // hand) stay.
    if (fs.existsSync(outDir))
      for (const f of fs.readdirSync(outDir))
        if (!pages.has(f))
          fs.cpSync(path.join(outDir, f), path.join(tmp, f), {
            recursive: true
          })
    const had = fs.existsSync(outDir)
    if (had) fs.renameSync(outDir, old)
    try {
      fs.renameSync(tmp, outDir)
    } catch (e) {
      if (had) fs.renameSync(old, outDir)
      throw e
    }
    // The pages are in place now; a leftover old folder is only noted, and
    // the next run clears it.
    if (had)
      try {
        removeOld(old)
      } catch (e) {
        console.error(`left ${old} behind: ${e.message}`)
      }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true })
    fs.closeSync(fd)
    // Whatever happened above stands; a lock left behind is only noted.
    try {
      removeLock(lock)
    } catch (e) {
      console.error(`left ${lock} behind: ${e.message}`)
    }
  }
}

async function main() {
  const { values } = parseArgs({
    options: {
      run: { type: 'string' },
      out: { type: 'string' },
      partial: { type: 'boolean', default: false }
    }
  })
  if (!values.run || !values.out) {
    console.error(
      'usage: node scripts/harness-pages.mjs --run DIR --out DIR [--partial]'
    )
    process.exit(2)
  }
  const run = await loadRun(values.run, { partial: values.partial })
  const pages = render(run)
  await publish(pages, values.out, { run })
  for (const name of pages.keys())
    console.log(`wrote ${path.join(values.out, name)}`)
}

if (
  process.argv[1] &&
  path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)
)
  main().catch((e) => {
    console.error(e.message)
    process.exit(1)
  })
