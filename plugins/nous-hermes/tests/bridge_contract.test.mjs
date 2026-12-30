import test from 'node:test'
import assert from 'node:assert/strict'
import { runBridge } from '../dist/bridge.mjs'

test('guard deny maps to block result', async () => {
  const out = await runBridge({
    v: 1,
    op: 'before_tool',
    hook: 'pre_tool_call',
    payload: { tool: 'write' },
    config: { strictMode: true },
    projectRoot: '/tmp/p'
  })
  assert.equal(out.ok, true)
  assert.equal(out.result.decision, 'block')
})
