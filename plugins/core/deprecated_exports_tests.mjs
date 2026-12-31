import assert from 'node:assert/strict'
import { mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { describe, it } from 'node:test'
import {
  canonicalTempDir,
  writeMarker
} from '../../tests/fixtures/root-marker-layout.mjs'
import * as core from './dist/index.js'
import { wsScope, wsState } from './test-support.mjs'

/** An adapter built against 1.20.0 imports by name: one missing name keeps the
 *  whole plugin from loading. */
describe('exports of 1.20.0 kept for one release', () => {
  it('every name is still there', () => {
    for (const name of [
      'WORKING_SET_GOLDEN_SUMMARY_MAX_BYTES',
      'WORKING_SET_TIER0_MAX_BYTES',
      'cachedSubagentPromptByTask',
      'cachedTaskInjection',
      'enrichAndInjectSubagentPrompt',
      'recordWorkingSetFrameDelivered',
      'renderRuleWindowForTesting',
      'renderWorkingSetTier0Prefix',
      'wsDecideRuleWindow',
      'wsShaCallsForTesting'
    ])
      assert.ok(name in core, name)
    // The eleventh is a type.
    const types = readFileSync(
      new URL('./dist/index.d.ts', import.meta.url),
      'utf8'
    )
    assert.match(types, /^export interface WsRuleWindow /m)
  })

  it('working-set frames keep their old arguments and result fields, without effect', () => {
    const state = wsState(wsScope(process.cwd()))
    const plain = core.renderWorkingSetFrame(state, {})
    assert.equal(plain.goldenFingerprint, '')
    assert.equal(plain.goldenBranch, 'none')
    const old = { omitGoldenRules: true, rulesSent: 'x' }
    assert.deepEqual(core.renderWorkingSetFrame(state, {}, old), plain)
    assert.deepEqual(
      core.renderWorkingSetDeltaFrame(state, null, { omitImmortalRules: true }),
      core.renderWorkingSetDeltaFrame(state, null)
    )
    const types = readFileSync(
      new URL('./dist/index.d.ts', import.meta.url),
      'utf8'
    )
    for (const [name, count] of [
      ['omitGoldenRules\\?: boolean', 1],
      ['rulesSent\\?: string', 1],
      ['omitImmortalRules\\?: boolean', 1],
      ['goldenFingerprint\\?: string', 4],
      ['golden_injected_fingerprint\\?: string', 1],
      ['golden_injected_mac\\?: string', 1],
      ['golden_rules\\?: string\\[\\]', 1],
      ['memoryMutated\\?: boolean', 1]
    ])
      assert.equal(types.match(new RegExp(name, 'g'))?.length, count, name)
    assert.match(types, /type WorkingSetNodeKind =[^;]*'golden_rule'/)
  })

  it('a stand-in for the rules says that they are missing', () => {
    const prefix = core.renderWorkingSetTier0Prefix({}, null)
    assert.match(prefix.text, /Golden Rules could not be loaded/)
    assert.equal(prefix.usedBytes, Buffer.byteLength(prefix.text))
    assert.equal(prefix.rulesLeftOut, true)
    assert.equal(core.wsDecideRuleWindow({}).body, '')
    assert.equal(core.renderRuleWindowForTesting({}, {}, 100).branch, 'none')
  })

  it('a prompt without text, or with the context in it, is left alone', async () => {
    const done = { prompt: `${core.SUBAGENT_CONTEXT_MARKER}\nwork` }
    for (const target of [{}, done])
      assert.equal(
        await core.enrichAndInjectSubagentPrompt(target, 'ns'),
        false
      )
    assert.equal(done.prompt, `${core.SUBAGENT_CONTEXT_MARKER}\nwork`)
  })

  it('upsertWorkingSetSystemPrefix without a marker replaces its rules block', () => {
    const block = (text) =>
      `${core.WORKING_SET_TIER0_OPEN}\n${text}\n${core.WORKING_SET_TIER0_CLOSE}\n`
    const system = ['host text']
    core.upsertWorkingSetSystemPrefix(system, block('one'))
    core.upsertWorkingSetSystemPrefix(system, block('two'))
    assert.equal(system.length, 2)
    assert.equal(system[1].text, block('two'))
  })

  it('persistInjectionMarks takes its five old arguments', async () => {
    const root = canonicalTempDir('ns-old-exports-')
    try {
      writeMarker(root, 'old-exports')
      mkdirSync(join(root, '.NeuroStrata'), { recursive: true })
      const scope = wsScope(root, {
        namespace: 'old-exports',
        sessionId: 'ses-a'
      })
      const file = join(root, '.NeuroStrata', 'active_session.json')
      writeFileSync(
        file,
        JSON.stringify({ session_id: 'ses-a', working_set: wsState(scope) })
      )
      const [golden, last, delivered] = ['a', 'b', 'c'].map((c) => c.repeat(64))
      await core.persistInjectionMarks(
        scope,
        golden,
        last,
        wsState(scope),
        delivered
      )
      const saved = readFileSync(file, 'utf8')
      const { working_set: set } = JSON.parse(saved)
      assert.equal(set.last_injected_fingerprint, last)
      assert.equal(set.last_delivered_fingerprint, delivered)
      assert.ok(!saved.includes(golden))
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })
})
