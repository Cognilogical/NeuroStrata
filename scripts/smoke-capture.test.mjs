// Tests for the smoke capture log: node --test scripts/smoke-capture.test.mjs
import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { CaptureLog, routeLabel, redactForDisk } from './smoke-capture.mjs'
import { Model, MAX_REQUEST_BYTES, REFUSED_KIND } from './smoke-model.mjs'

const tmp = () => fs.mkdtempSync(path.join(os.tmpdir(), 'smoke-capture-'))
const lines = (dir) =>
  fs
    .readFileSync(path.join(dir, 'capture.jsonl'), 'utf8')
    .split('\n')
    .filter(Boolean)
    .map((l) => JSON.parse(l))
const post = (url, route, body) =>
  fetch(url + route, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body)
  }).then((r) => r.json())

test('routeLabel', () => {
  assert.equal(routeLabel('/v1/messages'), 'messages')
  assert.equal(routeLabel('/x/v1/chat/completions?y=1'), 'chat')
  assert.equal(routeLabel('/v1/messages/count_tokens'), 'count_tokens')
  assert.equal(routeLabel('/v1/responses'), 'responses')
  assert.equal(routeLabel('/v1/models/m:streamGenerateContent?a=b'), 'gemini')
  assert.equal(routeLabel('/etc/passwd'), 'other')
})

test('redactForDisk hides cache keys', () => {
  const body = {
    prompt_cache_key: 'SENTINEL-KEY-1',
    metadata: { user_id: 'SENTINEL-KEY-2' },
    system: [
      {
        type: 'text',
        text: 'x',
        cache_control: { type: 'ephemeral', id: 'SENTINEL-KEY-3' }
      }
    ]
  }
  const copy = structuredClone(body)
  const dir = tmp()
  const file = path.join(dir, 'out.json')
  fs.writeFileSync(file, JSON.stringify(redactForDisk(body)))
  const text = fs.readFileSync(file, 'utf8')
  assert.ok(!text.includes('SENTINEL'), text)
  assert.match(text, /"prompt_cache_key":"[0-9a-f]{12}"/)
  assert.deepEqual(body, copy)
  fs.rmSync(dir, { recursive: true, force: true })
})

test('drops auth headers', () => {
  const dir = tmp()
  const log = new CaptureLog(dir)
  log.request({
    model: 'm',
    route: '/v1/messages',
    headers: {
      authorization: 'Bearer s',
      'x-api-key': 'k',
      'anthropic-beta': 'b1'
    },
    kind: 'work'
  })
  const [line] = lines(dir)
  assert.deepEqual(line.headers, { 'anthropic-beta': 'b1' })
  fs.rmSync(dir, { recursive: true, force: true })
})

test('own budget', () => {
  const dir = tmp()
  const log = new CaptureLog(dir, { maxLines: 3 })
  for (let i = 0; i < 3; i++)
    log.event({ model: 'm', name: 'prompt', how: 'requested' })
  assert.equal(log.incomplete, false)
  assert.doesNotThrow(() =>
    log.event({ model: 'm', name: 'prompt', how: 'requested' })
  )
  assert.equal(log.incomplete, true)
  assert.equal(lines(dir).length, 3)
  // A write that fails (here: the folder is gone) marks the log, never throws.
  const gone = path.join(dir, 'missing', 'deeper')
  const broken = new CaptureLog(gone)
  assert.doesNotThrow(() =>
    broken.request({ model: 'm', route: '/v1/messages', kind: 'work' })
  )
  assert.equal(broken.incomplete, true)
  fs.rmSync(dir, { recursive: true, force: true })
})

test('model counts every route', async () => {
  const dir = tmp()
  const capture = new CaptureLog(dir)
  const model = await Model.start('routes', [{ say: 'hi' }], {
    logDir: dir,
    capture
  })
  try {
    await post(model.url, '/v1/messages/count_tokens', { messages: [] })
    await post(model.url, '/v1/unknown', {})
    await post(model.url, '/v1/messages', {
      model: 'm',
      prompt_cache_key: 'SENTINEL-KEY-4',
      messages: [{ role: 'user', content: 'hi' }],
      tools: [{ name: 'read' }]
    })
    const reqs = lines(dir).filter((l) => l.t === 'request')
    assert.deepEqual(
      reqs.map((r) => r.route),
      ['count_tokens', 'other', 'messages']
    )
    assert.deepEqual(
      reqs.map((r) => r.id),
      [0, 1, 2]
    )
    assert.equal(reqs[2].line, 0)
    assert.equal(model.requests.length, 1)
    const disk = fs.readFileSync(
      path.join(dir, 'routes-requests.jsonl'),
      'utf8'
    )
    assert.ok(!disk.includes('SENTINEL'))
    assert.equal(model.requests[0].body.prompt_cache_key, 'SENTINEL-KEY-4')
  } finally {
    model.stop()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('a request past the capture limit is logged refused, without a line', async () => {
  const dir = tmp()
  const capture = new CaptureLog(dir)
  const model = await Model.start('limit', [{ say: 'hi' }], {
    logDir: dir,
    capture
  })
  try {
    const reply = await post(model.url, '/v1/messages', {
      model: 'm',
      messages: [{ role: 'user', content: 'x'.repeat(MAX_REQUEST_BYTES) }]
    })
    assert.equal(reply.error.message, 'capture limit reached')
    assert.ok(model.overLimit)
    const [req] = lines(dir).filter((l) => l.t === 'request')
    // The page reader looks for exactly this: the refused kind, no body line.
    assert.equal(req.kind, REFUSED_KIND)
    assert.equal(req.line, undefined)
    assert.equal(model.requests.length, 0)
  } finally {
    model.stop()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('call and result links', async () => {
  const dir = tmp()
  const capture = new CaptureLog(dir)
  const model = await Model.start(
    'links',
    [{ tool: 'neurostrata_task_get', args: {} }, { say: 'done' }],
    { logDir: dir, capture }
  )
  try {
    const user = { role: 'user', content: 'hi' }
    const first = await post(model.url, '/v1/messages', {
      model: 'm',
      messages: [user],
      tools: [{ name: 'read' }]
    })
    const use = first.content[0]
    await post(model.url, '/v1/messages', {
      model: 'm',
      messages: [
        user,
        { role: 'assistant', content: [use] },
        {
          role: 'user',
          content: [{ type: 'tool_result', tool_use_id: use.id, content: 'r' }]
        }
      ],
      tools: [{ name: 'read' }]
    })
    const all = lines(dir)
    const calls = all.filter((l) => l.t === 'call')
    const results = all.filter((l) => l.t === 'result')
    assert.equal(calls.length, 1)
    assert.equal(results.length, 1)
    assert.equal(calls[0].callId, use.id)
    assert.equal(calls[0].fromRequest, 0)
    assert.equal(calls[0].neurostrata, true)
    assert.equal(results[0].callId, use.id)
    assert.equal(results[0].inRequest, 1)
  } finally {
    model.stop()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('counts the lines it wrote', () => {
  const dir = tmp()
  const log = new CaptureLog(dir)
  log.event({ model: 'm', name: 'prompt', how: 'requested' })
  log.request({ model: 'm', route: '/v1/messages', kind: 'work' })
  assert.equal(log.lines, 2)
  fs.rmSync(dir, { recursive: true, force: true })
})
