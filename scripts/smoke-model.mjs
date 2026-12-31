// The scripted model the smoke suite talks to, importable without starting
// anything: scripts/smoke-test.mjs and its tests use it.
import fs from 'node:fs'
import http from 'node:http'
import path from 'node:path'
import { redactForDisk } from './smoke-capture.mjs'

/** The capture kind of a request refused at the capture limit; the page
 *  script reads the same constant. */
export const REFUSED_KIND = 'refused'
export const MAX_REQUESTS = 200
export const MAX_REQUEST_BYTES = 4 * 1024 * 1024
export const MAX_CAPTURE_BYTES = 200 * 1024 * 1024

/** Answers one agent session from a fixed list of turns and keeps what the
 *  agent sent. A turn is {say}, {tool, args} or a function returning one. */
/** Copilot CLI and Antigravity (`words`) ask for their summary in a request
 *  like any other, tools included; only the last message tells. */
const asksForSummary = (body, words) => {
  const last = body?.messages?.at(-1)?.content
  return (
    /^Please create a detailed summary of the conversation so far\./.test(
      last
    ) || !!words?.test(last?.[0]?.text)
  )
}

/** An agent's own helper that runs beside the conversation, told by `words`
 *  in its first input item or its last message. */
const isHelper = ({ messages, input }, words) =>
  !!words?.test(JSON.stringify([input?.[0], messages?.at(-1)]))

export class Model {
  static async start(name, turns, { logDir, capture, port = 0 } = {}) {
    const m = new Model()
    Object.assign(m, {
      name,
      turns,
      logDir,
      capture,
      requests: [],
      bytes: 0,
      calls: 0,
      memoryCalls: new Set(),
      callOf: {},
      compacting: false,
      overLimit: false,
      session: 'main',
      scenario: undefined,
      openCalls: new Set()
    })
    m.server = http.createServer((req, res) =>
      m.answer(req, res).catch((e) => {
        m.failure ??= e
        res.destroy()
      })
    )
    await new Promise((ok) => m.server.listen(port, '127.0.0.1', ok))
    m.url = `http://127.0.0.1:${m.server.address().port}`
    return m
  }
  /** What a request is. With `workPerPrompt`, for an agent whose hooks reach
   *  the model only at a prompt, the requests that follow a tool answer are
   *  steps: work request n + 1 is then the first request a hook can add to
   *  after the call made in work request n, as in the other agents. */
  kindOf(body) {
    if (this.compacting || asksForSummary(body, this.summaryWords))
      return 'summary'
    if ((body?.tools ?? []).length === 0 || isHelper(body, this.helperWords))
      return 'other'
    if (this.workPerPrompt && body.messages?.at(-1)?.role === 'tool')
      return 'step'
    return 'work'
  }
  get work() {
    return this.requests.filter((r) => r.kind === 'work')
  }
  /** Positions, in work request `at`, of the messages after the answer to
   *  the call made in request `index` that carry `word` outside the model's
   *  own calls: a fresh copy delivered with or after that answer. */
  after(at, index, word) {
    const id = this.callOf[index]
    const list = this.work[at]?.body.messages ?? this.work[at]?.body.input ?? []
    const has = (v) =>
      v && typeof v === 'object'
        ? (v.tool_use_id ?? v.call_id ?? v.tool_call_id) === id ||
          Object.values(v).some(has)
        : false
    const from = list.findIndex(has)
    if (from < 0) return []
    return list
      .map((m, i) => [i, i >= from ? this.countIn(m, word) : 0])
      .filter(([, n]) => n > 0)
      .map(([i]) => i)
  }
  /** The answer to the call the model made in work request `index`, as it
   *  stands in a later request: { text, error }, or null when absent. */
  replyTo(index) {
    const id = this.callOf[index]
    let found = null
    const look = (v) => {
      if (found || !v || typeof v !== 'object') return
      if ((v.tool_use_id ?? v.call_id ?? v.tool_call_id) === id && !v.name) {
        const text = JSON.stringify(v.content ?? v.output ?? '')
        found = {
          text,
          error: v.is_error === true || /^"?\s*error\b/i.test(text)
        }
        return
      }
      Object.values(v).forEach(look)
    }
    for (const r of this.work.slice(index + 1))
      look(r.body.messages ?? r.body.input)
    return found
  }
  /** A driver event for the capture: what produced no request, or why one
   *  came. `how` is requested, observed or inferred. */
  note(name, how, data) {
    this.capture?.event({
      model: this.name,
      scenario: this.scenario,
      session: this.session,
      name,
      how,
      data
    })
  }
  stop() {
    this.server.closeAllConnections()
    this.server.close()
  }
  async answer(req, res) {
    const chunks = []
    let size = 0
    for await (const c of req) {
      size += c.length
      if (size <= MAX_REQUEST_BYTES) chunks.push(c)
    }
    const route = req.url.split('?')[0]
    const json = (code, value) => {
      res.writeHead(code, { 'content-type': 'application/json' })
      res.end(JSON.stringify(value))
    }
    // The capture sees every request before the limits below, which it
    // neither reads nor changes.
    const seen = (kind, more = {}) =>
      this.capture?.request({
        model: this.name,
        scenario: this.scenario,
        session: this.session,
        route,
        headers: req.headers,
        kind,
        ...more
      })
    if (route.endsWith('/count_tokens')) {
      seen('count_tokens')
      return json(200, { input_tokens: 100 })
    }
    const format = [
      ['/messages', anthropicReply],
      ['/responses', responsesReply],
      ['/chat/completions', chatReply],
      [':streamGenerateContent', geminiReply]
    ].find(([end]) => route.endsWith(end))?.[1]
    const read = () => {
      const body = JSON.parse(Buffer.concat(chunks).toString())
      return format === geminiReply ? fromGemini(body) : body
    }
    // Muse Code asks for the models before its first request.
    if (req.method === 'GET' && route.endsWith('/models')) {
      seen('models')
      return json(200, {
        object: 'list',
        data: [{ id: 'smoke-model', object: 'model', context_length: 200_000 }]
      })
    }
    if (req.method !== 'POST' || !format) {
      seen('unserved')
      return json(404, { error: { message: 'not served here' } })
    }
    this.bytes += size
    const served = !(
      size > MAX_REQUEST_BYTES ||
      this.bytes > MAX_CAPTURE_BYTES ||
      this.requests.length >= MAX_REQUESTS
    )
    let peek
    try {
      peek = read()
    } catch {}
    const capId = seen(
      served ? this.kindOf(peek) : REFUSED_KIND,
      served ? { body: peek, line: this.requests.length } : { body: peek }
    )
    if (
      size > MAX_REQUEST_BYTES ||
      this.bytes > MAX_CAPTURE_BYTES ||
      this.requests.length >= MAX_REQUESTS
    ) {
      this.overLimit = true
      return json(400, { error: { message: 'capture limit reached' } })
    }
    const body = read()
    const kind = this.kindOf(body)
    this.requests.push({ kind, body })
    const at = kind === 'work' ? this.work.length - 1 : -1
    fs.appendFileSync(
      path.join(this.logDir, `${this.name}-requests.jsonl`),
      JSON.stringify({ kind, body: redactForDisk(body) }) + '\n'
    )
    this.linkResults(body, capId)
    if (kind === 'summary') this.note('compaction', 'observed')
    if (kind === 'work' && this.infersCompaction) {
      const list = body.messages ?? body.input ?? []
      const last = this.lengths?.[this.session]
      if (last !== undefined && list.length < last)
        this.note('compaction', 'inferred')
      ;(this.lengths ??= {})[this.session] = list.length
    }
    let turn = { say: kind === 'step' ? 'Next.' : 'ok' }
    if (kind === 'summary') {
      turn = { say: '<summary>Some files were read.</summary>' }
      if (this.compactsItself) this.compacting = false
    } else if (kind === 'work') {
      turn = this.turns.shift() ?? { say: 'Done.' }
      if (typeof turn === 'function') turn = await turn(at)
    }
    if (turn.spawns) this.note('subagent-spawn', 'observed')
    if (turn.fillsContext) this.compacting = this.compactsItself = true
    const id = `smoke${++this.calls}`
    if (turn.memoryCall || /neurostrata_/.test(turn.tool ?? ''))
      this.memoryCalls.add(`call_${id}`)
    if (kind === 'work' && turn.tool) this.callOf[at] = `call_${id}`
    if (turn.tool || turn.patch) {
      this.openCalls.add(`call_${id}`)
      this.capture?.call({
        model: this.name,
        callId: `call_${id}`,
        fromRequest: capId,
        neurostrata: this.memoryCalls.has(`call_${id}`),
        driverWait: !!turn.driverWait
      })
    }
    const reply = format(id, body, turn)
    if (!body.stream) return json(200, reply.whole)
    res.writeHead(200, { 'content-type': 'text/event-stream' })
    for (const [event, data] of reply.events)
      res.write(
        `${event ? `event: ${event}\n` : ''}data: ${typeof data === 'string' ? data : JSON.stringify(data)}\n\n`
      )
    res.end()
  }
  /** Writes a result line for each call of this model whose answer first
   *  appears in this request: an object carrying the call id and no name. */
  linkResults(body, inRequest) {
    if (!this.capture || inRequest === undefined) return
    const look = (v) => {
      if (!v || typeof v !== 'object') return
      const id = v.tool_use_id ?? v.call_id ?? v.tool_call_id
      if (id && !v.name && this.openCalls.has(id)) {
        this.openCalls.delete(id)
        this.capture.result({ model: this.name, callId: id, inRequest })
      }
      Object.values(v).forEach(look)
    }
    look(body.messages ?? body.input)
  }
  /** How often `word` stands in work request `index`, outside the model's own
   *  calls and the replies of the NeuroStrata tools it called: that leaves
   *  what a hook or plugin added. */
  added(index, word) {
    const body = this.work[index]?.body
    return body
      ? this.countIn(body.messages ?? body.input, word) +
          this.countIn(body.system ?? body.instructions, word)
      : 0
  }
  /** Counts of `word` (see `added`) in every request of any kind that came
   *  after work request `from` and before work request `to`, such as the
   *  compaction request. */
  addedBetween(from, to, word) {
    const at = (i) => this.requests.indexOf(this.work[i])
    const end = to < this.work.length ? at(to) : this.requests.length
    return this.requests
      .slice(at(from) + 1, end)
      .map(
        (r) =>
          this.countIn(r.body.messages ?? r.body.input, word) +
          this.countIn(r.body.system ?? r.body.instructions, word)
      )
  }
  /** Whether one string added to work request `index` (see `added`) holds
   *  every one of `words`: a note delivered whole, not cut. */
  addedTogether(index, ...words) {
    const body = this.work[index]?.body
    let found = false
    const walk = (v) => {
      if (found) return
      if (typeof v === 'string') {
        found = words.every((w) => v.includes(w))
        return
      }
      if (!v || typeof v !== 'object') return
      if (/^(tool_use|function_call|custom_tool_call)$/.test(v.type)) return
      if (this.memoryCalls.has(v.tool_use_id ?? v.call_id ?? v.tool_call_id))
        return
      for (const [key, x] of Object.entries(v))
        if (key !== 'tool_calls') walk(x)
    }
    if (body)
      for (const v of [
        body.messages ?? body.input,
        body.system ?? body.instructions
      ])
        walk(v)
    return found
  }
  /** How often `word` stands in `v`, leaving out the model's own calls and
   *  the replies of the NeuroStrata tools it called. */
  countIn(v, word) {
    if (typeof v === 'string') return v.split(word).length - 1
    if (!v || typeof v !== 'object') return 0
    if (/^(tool_use|function_call|custom_tool_call)$/.test(v.type)) return 0
    const answers = v.tool_use_id ?? v.call_id ?? v.tool_call_id
    if (this.memoryCalls.has(answers)) return 0
    return Object.entries(v).reduce(
      (n, [key, x]) => n + (key === 'tool_calls' ? 0 : this.countIn(x, word)),
      0
    )
  }
}

/** `tokens` is the size to report. `fillsContext` also expects the agent to
 *  compact before its next model call; `reportsFull` only reports the size,
 *  for an agent that compacts between prompts. */
export const tokensFor = (turn) =>
  turn.tokens ?? (turn.fillsContext || turn.reportsFull ? 60_000 : 100)

export function anthropicReply(id, body, turn) {
  const usage = { input_tokens: tokensFor(turn), output_tokens: 10 }
  const block = turn.tool
    ? { type: 'tool_use', id: `call_${id}`, name: turn.tool, input: turn.args }
    : { type: 'text', text: turn.say }
  const stop_reason = turn.tool ? 'tool_use' : 'end_turn'
  const message = {
    id: `msg_${id}`,
    type: 'message',
    role: 'assistant',
    model: body.model,
    content: [],
    stop_reason: null,
    stop_sequence: null,
    usage
  }
  const events = [
    { type: 'message_start', message },
    {
      type: 'content_block_start',
      index: 0,
      content_block: turn.tool
        ? { ...block, input: {} }
        : { ...block, text: '' }
    },
    {
      type: 'content_block_delta',
      index: 0,
      delta: turn.tool
        ? { type: 'input_json_delta', partial_json: JSON.stringify(turn.args) }
        : { type: 'text_delta', text: turn.say }
    },
    { type: 'content_block_stop', index: 0 },
    {
      type: 'message_delta',
      delta: { stop_reason, stop_sequence: null },
      usage
    },
    { type: 'message_stop' }
  ]
  return {
    whole: { ...message, content: [block], stop_reason },
    events: events.map((e) => [e.type, e])
  }
}

/** A Gemini request in the shape of the others: `system`, `messages` and
 *  `tools`, with the calls and their answers named as in OpenAI's. Text the
 *  agent put behind a tool's answer as its own system message stands apart
 *  from that answer. */
export function fromGemini({ systemInstruction, contents, tools, ...rest }) {
  const HOST = 'The following is a <SYSTEM_MESSAGE>'
  const part = (p) => {
    if (p.functionCall)
      return {
        type: 'function_call',
        call_id: p.functionCall.id,
        name: p.functionCall.name,
        arguments: p.functionCall.args
      }
    if (!p.functionResponse) return p
    const { id, response } = p.functionResponse
    const text = response?.output ?? JSON.stringify(response)
    const at = String(text).indexOf(HOST)
    return at < 0
      ? { call_id: id, output: text }
      : [
          { call_id: id, output: text.slice(0, at) },
          { type: 'text', text: text.slice(at) }
        ]
  }
  return {
    ...rest,
    stream: true,
    system: systemInstruction?.parts,
    tools: (tools ?? []).flatMap((t) => t.functionDeclarations ?? []),
    messages: (contents ?? []).map(({ role, parts }) => ({
      role,
      content: (parts ?? []).flatMap(part)
    }))
  }
}

export function geminiReply(id, body, turn) {
  const part = turn.tool
    ? {
        functionCall: { id: `call_${id}`, name: turn.tool, args: turn.args }
      }
    : { text: turn.say }
  const promptTokenCount = tokensFor(turn)
  const whole = {
    candidates: [
      {
        index: 0,
        content: { role: 'model', parts: [part] },
        finishReason: 'STOP'
      }
    ],
    usageMetadata: {
      promptTokenCount,
      candidatesTokenCount: 10,
      totalTokenCount: promptTokenCount + 10
    },
    responseId: id
  }
  return { whole, events: [['', whole]] }
}

export function responsesReply(id, body, turn) {
  const call = { call_id: `call_${id}`, name: turn.tool, status: 'completed' }
  const item = turn.patch
    ? { ...call, type: 'custom_tool_call', id: `ctc_${id}`, input: turn.patch }
    : turn.tool
      ? {
          ...call,
          type: 'function_call',
          id: `fc_${id}`,
          ...(turn.server ? { namespace: turn.server } : {}),
          arguments: JSON.stringify(turn.args)
        }
      : {
          type: 'message',
          id: `msg_${id}`,
          role: 'assistant',
          status: 'completed',
          content: [{ type: 'output_text', text: turn.say, annotations: [] }]
        }
  const input_tokens = tokensFor(turn)
  const response = {
    id: `resp_${id}`,
    object: 'response',
    created_at: 1,
    model: body.model,
    status: 'completed',
    output: [item],
    usage: {
      input_tokens,
      input_tokens_details: { cached_tokens: 0 },
      output_tokens: 10,
      output_tokens_details: { reasoning_tokens: 0 },
      total_tokens: input_tokens + 10
    }
  }
  const events = [
    {
      type: 'response.created',
      response: { ...response, status: 'in_progress', output: [], usage: null }
    },
    { type: 'response.output_item.added', output_index: 0, item },
    // Muse Code reads the text and the arguments from their own events.
    ...(turn.patch
      ? []
      : turn.tool
        ? [
            {
              type: 'response.function_call_arguments.done',
              output_index: 0,
              item_id: item.id,
              name: item.name,
              arguments: item.arguments
            }
          ]
        : [
            {
              type: 'response.output_text.done',
              output_index: 0,
              content_index: 0,
              item_id: item.id,
              text: turn.say,
              logprobs: []
            }
          ]),
    { type: 'response.output_item.done', output_index: 0, item },
    { type: 'response.completed', response }
  ]
  return {
    whole: response,
    events: events.map((e, n) => [e.type, { ...e, sequence_number: n }])
  }
}

export function chatReply(id, body, turn) {
  const message = turn.tool
    ? {
        role: 'assistant',
        content: null,
        tool_calls: [
          {
            index: 0,
            id: `call_${id}`,
            type: 'function',
            function: { name: turn.tool, arguments: JSON.stringify(turn.args) }
          }
        ]
      }
    : { role: 'assistant', content: turn.say }
  const finish_reason = turn.tool ? 'tool_calls' : 'stop'
  const base = { id: `chat_${id}`, created: 1, model: body.model }
  const prompt_tokens = tokensFor(turn)
  const usage = {
    prompt_tokens,
    completion_tokens: 10,
    total_tokens: prompt_tokens + 10
  }
  const chunk = (choice, more) => [
    '',
    {
      ...base,
      object: 'chat.completion.chunk',
      choices: [{ index: 0, ...choice }],
      ...more
    }
  ]
  return {
    whole: {
      ...base,
      object: 'chat.completion',
      choices: [{ index: 0, message, finish_reason }],
      usage
    },
    events: [
      chunk({ delta: message, finish_reason: null }),
      chunk({ delta: {}, finish_reason }, { usage }),
      ['', '[DONE]']
    ]
  }
}
