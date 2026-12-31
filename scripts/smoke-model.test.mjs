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
