import assert from 'node:assert/strict'
import test from 'node:test'
import { codexTrust } from './smoke-codex-trust.mjs'

const BYPASS = '--dangerously-bypass-hook-trust'

test('a container skips the trust step of Codex', () => {
  const trust = codexTrust({ contained: true, askTrust: false })
  assert.deepEqual(trust, { args: [BYPASS] })
})

test('outside a container Codex does not run', () => {
  const trust = codexTrust({ contained: false, askTrust: false })
  assert.deepEqual(trust.args, [])
  assert.match(trust.skip, /not in a container/)
})

test('a person who is asked takes the place of the skip everywhere', () => {
  for (const contained of [true, false])
    assert.deepEqual(codexTrust({ contained, askTrust: true }), { args: [] })
})
