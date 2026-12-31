// Tests for the smoke run manifest: node --test scripts/smoke-manifest.test.mjs
import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  RunManifest,
  harnessRecord,
  markerKind,
  scenarioKey
} from './smoke-manifest.mjs'

const tmp = () => fs.mkdtempSync(path.join(os.tmpdir(), 'smoke-manifest-'))
const read = (dir) =>
  JSON.parse(fs.readFileSync(path.join(dir, 'run.json'), 'utf8'))
const planned = [
  {
    key: 'claude/plain/first',
    harness: 'claude',
    mode: 'plain',
    scenario: 'first'
  },
  {
    key: 'opencode/code/next',
    harness: 'opencode',
    mode: 'code',
    scenario: 'next'
  }
]
const started = (dir) => {
  const m = new RunManifest(dir)
  m.start({
    newVersion: { ok: true, text: 'neurostrata-mcp 1.2.3' },
    oldVersion: { ok: true, text: 'neurostrata-mcp 1.1.0' },
    harnesses: [
      { name: 'claude', package: '@x/claude', version: '1', mode: 'plain' }
    ],
    planned,
    privateNames: ['someone', 'home-base', 'neurostrata-smoke-abc'],
    options: { skip: [] }
  })
  return m
}

test('manifest round trip', () => {
  const dir = tmp()
  const m = started(dir)
  m.ran('claude/plain/first', 'ran')
  m.ran('opencode/code/next', 'skipped')
  m.marker('rule', 'ruleabc123')
  m.end('complete')
  const run = read(dir)
  assert.equal(run.log_schema, 1)
  assert.match(run.started_at, /^\d{4}-\d\d-\d\dT.*Z$/)
  assert.deepEqual(run.versions, { new: '1.2.3', old: '1.1.0' })
  assert.deepEqual(run.outcomes, {
    'claude/plain/first': 'ran',
    'opencode/code/next': 'skipped'
  })
  assert.deepEqual(run.markers, [{ kind: 'rule', value: 'ruleabc123' }])
  assert.equal(run.state, 'complete')
  assert.equal(run.capture_incomplete, false)
  assert.equal(run.private_names_sha256.length, 3)
  assert.deepEqual(run.private_name_lengths, [7, 9, 21])
  assert.ok(!JSON.stringify(run).includes('someone'))
  assert.ok(!fs.readdirSync(dir).some((f) => f !== 'run.json'))
  fs.rmSync(dir, { recursive: true, force: true })
})

test('interrupted is written on a signal path', () => {
  const dir = tmp()
  started(dir).end('interrupted')
  const run = read(dir)
  assert.equal(run.state, 'interrupted')
  assert.equal(run.planned.length, 2)
  assert.deepEqual(run.outcomes, {})
  fs.rmSync(dir, { recursive: true, force: true })
})

test('unreadable version', () => {
  const dir = tmp()
  const m = new RunManifest(dir)
  m.start({
    newVersion: { ok: false, text: 'exited 1: boom' },
    oldVersion: { ok: true, text: 'something else entirely' },
    harnesses: [],
    planned: [],
    privateNames: [],
    options: { skip: [] }
  })
  const text = fs.readFileSync(path.join(dir, 'run.json'), 'utf8')
  assert.equal(read(dir).versions.new, 'unavailable')
  assert.equal(read(dir).versions.old, 'unavailable')
  assert.ok(!text.includes('boom'))
  fs.rmSync(dir, { recursive: true, force: true })
})

test('marker kinds', () => {
  const cases = {
    rule: 'rule',
    newrule: 'rule',
    liverule: 'rule',
    fact: 'fact',
    look: 'file',
    note: 'handoff',
    label: 'task',
    edit: 'edit'
  }
  for (const [prefix, kind] of Object.entries(cases))
    assert.equal(markerKind(prefix + '0123456789ab'), kind, prefix)
  assert.equal(markerKind('other0123456789ab'), null)
})

test('scenario keys', () => {
  assert.equal(scenarioKey('claude', false, ''), 'claude/plain/first')
  assert.equal(scenarioKey('opencode', true, '-next'), 'opencode/code/next')
  assert.equal(scenarioKey('codex', false, '-child'), 'codex/plain/child')
})

test('capture incomplete is carried', () => {
  const dir = tmp()
  const m = started(dir)
  m.end('complete', { captureIncomplete: true })
  assert.equal(read(dir).capture_incomplete, true)
  fs.rmSync(dir, { recursive: true, force: true })
})

test('a late complete keeps interrupted', () => {
  const dir = tmp()
  const m = started(dir)
  m.end('interrupted')
  m.end('complete')
  assert.equal(read(dir).state, 'interrupted')
  fs.rmSync(dir, { recursive: true, force: true })
})

test('end records the capture line count', () => {
  const dir = tmp()
  started(dir).end('complete', { captureLines: 7 })
  assert.equal(read(dir).capture_lines, 7)
  fs.rmSync(dir, { recursive: true, force: true })
})

test('end records the failed checks', () => {
  const dir = tmp()
  started(dir).end('complete', { failedChecks: ['claude rules'] })
  assert.deepEqual(read(dir).failed_checks, ['claude rules'])
  fs.rmSync(dir, { recursive: true, force: true })
})

test('a version read after the install takes the place of the planned one', () => {
  const dir = tmp()
  const m = started(dir)
  m.data.harnesses = [
    harnessRecord({ name: 'muse', pkg: 'muse-code@newest' }),
    harnessRecord({ name: 'pi', pkg: '@x/pi@1.2.3' })
  ]
  m.installed('muse', '1.5.5-R1')
  assert.deepEqual(
    read(dir).harnesses.map((h) => h.version),
    ['1.5.5-R1', '1.2.3']
  )
  fs.rmSync(dir, { recursive: true, force: true })
})

test('a harness record says what the run leaves out, if anything', () => {
  const pi = { name: 'pi', pkg: '@x/pi@1.2.3' }
  assert.deepEqual(harnessRecord(pi, ['a']).not_tested, ['a'])
  assert.ok(!('not_tested' in harnessRecord(pi)))
  assert.equal(harnessRecord(pi, [], '--x').skipped_prompts, '--x')
  assert.ok(!('skipped_prompts' in harnessRecord(pi)))
})

test('a harness record names the prefix its check lines use', () => {
  const opencode = { name: 'opencode', pkg: 'opencode-ai@1.2.3' }
  const code = {
    name: 'opencode-code',
    pkg: 'opencode-ai@1.2.3',
    sameInstallAs: opencode
  }
  assert.deepEqual(harnessRecord(code), {
    name: 'opencode',
    package: 'opencode-ai',
    version: '1.2.3',
    mode: 'code',
    checks: 'opencode-code'
  })
  assert.equal(harnessRecord(opencode).checks, 'opencode')
})
