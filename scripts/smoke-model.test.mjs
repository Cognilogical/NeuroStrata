// Tests for the scripted model the smoke suite talks to: node --test scripts/smoke-model.test.mjs
import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const here = path.dirname(fileURLToPath(import.meta.url))
const servers = () =>
  process.getActiveResourcesInfo().filter((r) => r === 'TCPServerWrap').length

test('imports without side effects', async () => {
  const before = fs.readdirSync(here).sort()
  const listening = servers()
  await import('./smoke-model.mjs')
  assert.deepEqual(fs.readdirSync(here).sort(), before)
  assert.equal(servers(), listening)
})

test('call ids are kept per request when turns overlap', async () => {
  const { Model } = await import('./smoke-model.mjs')
  const logDir = fs.mkdtempSync(path.join(os.tmpdir(), 'smoke-model-'))
  const model = await Model.start(
    'overlap',
    [
      async () => {
        await new Promise((ok) => setTimeout(ok, 200))
        return { tool: 'neurostrata_task_get', args: {} }
      },
      { tool: 'read', args: {} }
    ],
    { logDir }
  )
  try {
    const post = () =>
      fetch(`${model.url}/v1/messages`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({
          model: 'm',
          messages: [{ role: 'user', content: 'hi' }],
          tools: [{ name: 'read' }]
        })
      }).then((r) => r.json())
    const first = post()
    await new Promise((ok) => setTimeout(ok, 50))
    const second = post()
    const [a, b] = await Promise.all([first, second])
    assert.equal(model.callOf[0], a.content[0].id)
    assert.equal(model.callOf[1], b.content[0].id)
  } finally {
    model.stop()
    fs.rmSync(logDir, { recursive: true, force: true })
  }
})

/** A model with these turns, a way to post to it, and its end. */
async function started(turns, more = {}) {
  const { Model } = await import('./smoke-model.mjs')
  const logDir = fs.mkdtempSync(path.join(os.tmpdir(), 'smoke-model-'))
  const model = Object.assign(await Model.start('t', turns, { logDir }), more)
  return {
    model,
    post: (route, body) =>
      fetch(`${model.url}${route}`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(body)
      }).then((r) => r.text()),
    end: () => {
      model.stop()
      fs.rmSync(logDir, { recursive: true, force: true })
    }
  }
}

test('Gemini: a call, its answer and the text behind it stand apart', async () => {
  const { model, post, end } = await started([
    { tool: 'call_mcp_tool', memoryCall: true, args: { a: 1 } },
    { say: 'Done.' }
  ])
  try {
    const route = '/v1beta/models/m:streamGenerateContent?alt=sse'
    const tools = [{ functionDeclarations: [{ name: 'call_mcp_tool' }] }]
    const user = { role: 'user', parts: [{ text: 'hi' }] }
    const reply = await post(route, { contents: [user], tools })
    const { content } = JSON.parse(reply.replace(/^data: /, '')).candidates[0]
    const { id, name, args } = content.parts[0].functionCall
    assert.deepEqual([name, args], ['call_mcp_tool', { a: 1 }])
    const output =
      'word\nThe following is a <SYSTEM_MESSAGE> of a hook: word and word'
    const answer = { functionResponse: { id, name, response: { output } } }
    await post(route, {
      contents: [user, content, { role: 'model', parts: [answer] }],
      systemInstruction: { parts: [{ text: 'word' }] },
      tools
    })
    assert.equal(model.replyTo(0).text, '"word\\n"')
    // The hook's two and the system prompt's one, not the tool's own.
    assert.equal(model.added(1, 'word'), 3)
  } finally {
    end()
  }
})

test('workPerPrompt: only the first request of a prompt is work', async () => {
  const { model, post, end } = await started(
    [{ tool: 'read', args: {} }, { say: 'Done.' }],
    { workPerPrompt: true }
  )
  try {
    const ask = (...messages) =>
      post('/v1/chat/completions', { messages, tools: [{ name: 'read' }] })
    const user = { role: 'user', content: 'hi' }
    const tool = { role: 'tool', content: 'x', tool_call_id: 'call_smoke1' }
    await ask(user)
    await ask(user, tool)
    await ask(user, tool, user)
    assert.deepEqual(
      model.requests.map((r) => r.kind),
      ['work', 'step', 'work']
    )
    assert.equal(model.turns.length, 0)
  } finally {
    end()
  }
})

test("an agent's own words tell its request for a summary", async () => {
  const { Model } = await import('./smoke-model.mjs')
  const text = 'Write a continuation summary of the work.'
  const body = { messages: [{ content: [{ text }] }], tools: [{ name: 'x' }] }
  const kind = (more) => Model.prototype.kindOf.call(more, body)
  assert.equal(
    kind({ summaryWords: /Write a continuation summary/ }),
    'summary'
  )
  assert.equal(kind({}), 'work')
})

test('the list of models is answered and noted as such', async () => {
  const kinds = []
  const { model, end } = await started([], {
    capture: { request: ({ kind }) => kinds.push(kind) }
  })
  try {
    const reply = await fetch(`${model.url}/v1/models`)
    assert.equal((await reply.json()).data[0].id, 'smoke-model')
    assert.equal((await fetch(`${model.url}/v1/other`)).status, 404)
    assert.deepEqual(kinds, ['models', 'unserved'])
  } finally {
    end()
  }
})

test("an agent's own helper uses up no turn", async () => {
  const { model, post, end } = await started([{ say: 'Done.' }])
  try {
    const content = 'You are a reminder observer for the main agent.'
    const body = { input: [{ role: 'user', content }], tools: [{ name: 'x' }] }
    model.helperWords = /You are a reminder observer/
    await post('/v1/responses', body)
    assert.equal(model.requests[0].kind, 'other')
    assert.equal(model.turns.length, 1)
    // The same words mean nothing in an agent that has no such helper.
    delete model.helperWords
    await post('/v1/responses', body)
    assert.equal(model.requests[1].kind, 'work')
    assert.equal(model.turns.length, 0)
  } finally {
    end()
  }
})
