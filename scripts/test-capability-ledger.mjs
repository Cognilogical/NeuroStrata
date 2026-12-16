#!/usr/bin/env node
// Tests for scripts/check-capability-ledger.mjs
// Run with: node --test scripts/test-capability-ledger.mjs
import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { spawnSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'

const here = path.dirname(fileURLToPath(import.meta.url))
const script = path.join(here, 'check-capability-ledger.mjs')

function run(args, cwd) {
  return spawnSync(process.execPath, [script, ...args], {
    cwd,
    encoding: 'utf8'
  })
}
function mkrepo() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'cap-ledger-'))
  const runGit = (...a) => spawnSync('git', a, { cwd: dir, encoding: 'utf8' })
  runGit('init', '-q')
  runGit('config', 'user.email', 't@test.com')
  runGit('config', 'user.name', 'Test')
  return { dir, runGit }
}
function writeJson(file, value) {
  fs.mkdirSync(path.dirname(file), { recursive: true })
  fs.writeFileSync(file, JSON.stringify(value, null, 2) + '\n')
}
function baseLedger() {
  return {
    schema_version: 1,
    capabilities: [
      {
        id: 'fixture-memory-roundtrip',
        claim: 'Fixture persists memory across reopen.',
        entrypoints: [{ kind: 'rust_fn', file: 'src/lib.rs', symbol: 'entry' }],
        write_path: [
          { kind: 'rust_fn', file: 'src/lib.rs', symbol: 'write_it' }
        ],
        read_path: [{ kind: 'rust_fn', file: 'src/lib.rs', symbol: 'read_it' }],
        witness: { runner: 'rust-bin', target: 'demo', test: 't::it_works' },
        persistence: { probe_test: 't::it_works', reopen: true },
        mutation: {
          patch: 'tests/capability-mutations/fixture-memory-roundtrip.patch',
          expected_failure: 'CAPABILITY_FIXTURE_SENTINEL'
        },
        docs: ['docs/capabilities-ledger.md']
      }
    ]
  }
}
function writeFixtureRepo(repo) {
  const { dir } = repo
  fs.mkdirSync(path.join(dir, 'src'), { recursive: true })
  fs.mkdirSync(path.join(dir, 'tests/capability-mutations'), {
    recursive: true
  })
  fs.mkdirSync(path.join(dir, 'docs'), { recursive: true })
  fs.writeFileSync(
    path.join(dir, 'src/lib.rs'),
    'pub fn entry() -> String { write_it(); read_it() }\npub fn write_it() {}\npub fn read_it() -> String { "ok".into() }\n#[cfg(test)] mod t { #[test] fn it_works() { super::entry(); } }\n'
  )
  fs.writeFileSync(path.join(dir, 'docs/capabilities-ledger.md'), '# x\n')
  fs.writeFileSync(
    path.join(dir, 'tests/capability-mutations/fixture-memory-roundtrip.patch'),
    'diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,4 +1,4 @@\n-pub fn entry() -> String { write_it(); read_it() }\n+pub fn entry() -> String { read_it() }\n pub fn write_it() {}\n pub fn read_it() -> String { "ok".into() }\n #[cfg(test)] mod t { #[test] fn it_works() { super::entry(); } }\n'
  )
  writeJson(path.join(dir, 'docs/capabilities.json'), baseLedger())
  writeJson(path.join(dir, 'docs/capabilities.schema.json'), {
    $schema: 'https://json-schema.org/draft/2020-12/schema'
  })
  repo.runGit('add', '.')
  repo.runGit('commit', '-m', 'init')
}

test('valid ledger and citations pass', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.writeFileSync(
    path.join(repo.dir, 'CHANGELOG.md'),
    '# Changelog\n\n## Unreleased\n- Added thing [capability:fixture-memory-roundtrip]\n'
  )
  repo.runGit('add', 'CHANGELOG.md')
  repo.runGit('commit', '-m', 'changelog')
  const base = repo.runGit('rev-parse', 'HEAD^').stdout.trim()
  const r = run(
    ['validate', '--root', '.', '--base', base, '--head', 'HEAD'],
    repo.dir
  )
  assert.equal(r.status, 0, r.stderr + r.stdout)
})

test('malformed JSON fails', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.writeFileSync(path.join(repo.dir, 'docs/capabilities.json'), '{nope\n')
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /malformed JSON/)
  assert.match(r.stderr, /docs\/capabilities\.json/)
})

test('unknown fields fail', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const ledger = baseLedger()
  ledger.capabilities[0].extra = true
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /unknown field/)
})

test('duplicate IDs fail', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const ledger = baseLedger()
  ledger.capabilities.push({ ...baseLedger().capabilities[0] })
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /duplicate/)
  assert.match(r.stderr, /fixture-memory-roundtrip/)
})

test('missing anchor file fails', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const ledger = baseLedger()
  ledger.capabilities[0].entrypoints[0].file = 'src/nope.rs'
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /src\/nope\.rs/)
})

test('missing symbol fails', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const ledger = baseLedger()
  ledger.capabilities[0].entrypoints[0].symbol = 'missing_fn'
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /missing_fn/)
})

test('missing witness fails', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const ledger = baseLedger()
  ledger.capabilities[0].witness.test = 't::nope'
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /t::nope/)
})

test('persistence entry without reopen true fails', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const ledger = baseLedger()
  ledger.capabilities[0].persistence = {
    probe_test: 't::it_works',
    reopen: false
  }
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /reopen/)
})

test('changed bullet without citation fails', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.writeFileSync(
    path.join(repo.dir, 'CHANGELOG.md'),
    '# Changelog\n\n## Unreleased\n- Added thing\n'
  )
  repo.runGit('add', 'CHANGELOG.md')
  repo.runGit('commit', '-m', 'changelog')
  const base = repo.runGit('rev-parse', 'HEAD^').stdout.trim()
  const r = run(
    ['validate', '--root', '.', '--base', base, '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /CHANGELOG\.md/)
  assert.match(r.stderr, /:\d+:/)
})

test('unknown citation fails', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.writeFileSync(
    path.join(repo.dir, 'CHANGELOG.md'),
    '# Changelog\n\n## Unreleased\n- Added thing [capability:nope]\n'
  )
  repo.runGit('add', 'CHANGELOG.md')
  repo.runGit('commit', '-m', 'changelog')
  const base = repo.runGit('rev-parse', 'HEAD^').stdout.trim()
  const r = run(
    ['validate', '--root', '.', '--base', base, '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /unknown capability ID/)
  assert.match(r.stderr, /nope/)
})

test('mutation patch outside allowed dir fails', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const ledger = baseLedger()
  ledger.capabilities[0].mutation.patch = 'tmp/x.patch'
  fs.mkdirSync(path.join(repo.dir, 'tmp'), { recursive: true })
  fs.writeFileSync(
    path.join(repo.dir, 'tmp/x.patch'),
    'diff --git a/src/lib.rs b/src/lib.rs\n'
  )
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /tests\/capability-mutations\//)
})

test('mutation patch that changes tests fails', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const bad =
    'diff --git a/tests/foo_test.rs b/tests/foo_test.rs\n--- a/tests/foo_test.rs\n+++ b/tests/foo_test.rs\n@@ -1 +1 @@\n-old\n+new\n'
  fs.mkdirSync(path.join(repo.dir, 'tests'), { recursive: true })
  fs.writeFileSync(path.join(repo.dir, 'tests/foo_test.rs'), 'old\n')
  fs.writeFileSync(
    path.join(
      repo.dir,
      'tests/capability-mutations/fixture-memory-roundtrip.patch'
    ),
    bad
  )
  repo.runGit('add', '.')
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /tests/)
})

test('mutation patch that does not apply fails', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.writeFileSync(
    path.join(
      repo.dir,
      'tests/capability-mutations/fixture-memory-roundtrip.patch'
    ),
    'diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-NOT THERE\n+pub fn entry() -> String { read_it() }\n'
  )
  repo.runGit('add', '.')
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /git apply --check|does not apply/)
})

test('unknown subcommands fail closed', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  for (const cmd of ['witness', 'mutate', 'nope']) {
    const r = run(
      [cmd, '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
      repo.dir
    )
    assert.notEqual(r.status, 0, cmd)
    assert.match(r.stderr, /unknown command/)
    assert.doesNotMatch(r.stderr, /not implemented/i)
  }
})

test('no governed changes returns explicit zero result', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.equal(r.status, 0, r.stderr + r.stdout)
  assert.match(r.stdout + r.stderr, /governed changes: 0/)
})
