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
import { resolveBase } from './check-capability-ledger.mjs'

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

test('anchor file may name a module directory and resolve rust_fn in a child file', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.mkdirSync(path.join(repo.dir, 'src/module/nested'), { recursive: true })
  fs.writeFileSync(
    path.join(repo.dir, 'src/module/child.rs'),
    'pub fn child_entry() {}\n'
  )
  fs.writeFileSync(
    path.join(repo.dir, 'src/module/nested/leaf.rs'),
    'pub async fn nested_entry() {}\n'
  )
  const ledger = baseLedger()
  ledger.capabilities[0].entrypoints[0] = {
    kind: 'rust_fn',
    file: 'src/module',
    symbol: 'nested_entry'
  }
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.equal(r.status, 0, r.stderr + r.stdout)
})

test('module directory anchor resolves the module root sibling file', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.writeFileSync(
    path.join(repo.dir, 'src/module.rs'),
    'pub fn module_root_entry() {}\n'
  )
  const ledger = baseLedger()
  ledger.capabilities[0].entrypoints[0] = {
    kind: 'rust_fn',
    file: 'src/module',
    symbol: 'module_root_entry'
  }
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.equal(r.status, 0, r.stderr + r.stdout)
})

test('module directory anchor fails when the symbol is missing', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.mkdirSync(path.join(repo.dir, 'src/module'), { recursive: true })
  fs.writeFileSync(
    path.join(repo.dir, 'src/module/child.rs'),
    'pub fn child_entry() {}\n'
  )
  const ledger = baseLedger()
  ledger.capabilities[0].entrypoints[0] = {
    kind: 'rust_fn',
    file: 'src/module',
    symbol: 'missing_child_fn'
  }
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /missing_child_fn/)
})

test('module directory anchor fails when the root is missing', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const ledger = baseLedger()
  ledger.capabilities[0].entrypoints[0] = {
    kind: 'rust_fn',
    file: 'src/missing_module',
    symbol: 'entry'
  }
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /src\/missing_module/)
})

test('module directory anchor rejects malformed paths', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const cases = [
    ['src/../../escape', /stay within repository/],
    ['src\\module', /forward slashes/],
    ['/tmp/module', /repository-relative/]
  ]
  for (const [file, expected] of cases) {
    const ledger = baseLedger()
    ledger.capabilities[0].entrypoints[0] = {
      kind: 'rust_fn',
      file,
      symbol: 'entry'
    }
    writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
    const r = run(
      ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
      repo.dir
    )
    assert.notEqual(r.status, 0, file)
    assert.match(r.stderr, expected, file)
  }
})

test('directory anchor recursively resolves deeply nested rust files and fails on missing symbol', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.mkdirSync(path.join(repo.dir, 'src/module/deep/deeper'), {
    recursive: true
  })
  fs.writeFileSync(
    path.join(repo.dir, 'src/module/deep/deeper/leaf.rs'),
    'pub async fn deep_entry() {}\n'
  )
  fs.writeFileSync(
    path.join(repo.dir, 'src/module/deep/deeper/notes.txt'),
    'pub fn notes_only_entry() {}\n'
  )
  const ledger = baseLedger()
  ledger.capabilities[0].entrypoints[0] = {
    kind: 'rust_fn',
    file: 'src/module',
    symbol: 'deep_entry'
  }
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  let r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.equal(r.status, 0, r.stderr + r.stdout)

  ledger.capabilities[0].entrypoints[0].symbol = 'notes_only_entry'
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /notes_only_entry/)
  assert.match(r.stderr, /not found/)

  ledger.capabilities[0].entrypoints[0].symbol = 'missing_deep_entry'
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /missing_deep_entry/)
})

test('file anchor rejects line-comment, block-comment, and string-literal-only symbols', () => {
  const cases = [
    ['line comment', '// pub fn entry() -> String { write_it(); read_it() }\n'],
    [
      'block comment',
      '/*\npub fn entry() -> String { write_it(); read_it() }\n*/\n'
    ],
    [
      'string literal',
      'const FAKE: &str = "\npub fn entry() -> String { write_it(); read_it() }\n";\n'
    ],
    [
      'raw string literal',
      'const FAKE: &str = r#"\npub fn entry() -> String { write_it(); read_it() }\n"#;\n'
    ],
    ['char literal', "const FAKE: char = 'f';\n"]
  ]
  for (const [label, fakeEntry] of cases) {
    const repo = mkrepo()
    writeFixtureRepo(repo)
    fs.writeFileSync(
      path.join(repo.dir, 'src/lib.rs'),
      `${fakeEntry}pub fn write_it() {}\npub fn read_it() -> String { "ok".into() }\n`
    )
    const r = run(
      ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
      repo.dir
    )
    assert.notEqual(r.status, 0, label)
    assert.match(r.stderr, /entry/, label)
    assert.match(r.stderr, /not found/, label)
  }
})

test('opaque macro inputs and macro_rules definitions do not satisfy rust_fn declarations', () => {
  const cases = [
    [
      'stringify invocation',
      'const FAKE: &str = stringify!(fn entry() -> String { write_it(); read_it() });\n'
    ],
    [
      'macro_rules definition',
      'macro_rules! fake_entry { () => { pub fn entry() -> String { write_it(); read_it() } } }\n'
    ],
    [
      'item macro invocation',
      'fake_entry! { pub fn entry() -> String { write_it(); read_it() } }\n'
    ],
    [
      'attribute macro argument',
      '#[fake_macro(fn entry() -> String { write_it(); read_it() })]\npub fn other() {}\n'
    ]
  ]
  for (const [label, fakeEntry] of cases) {
    const repo = mkrepo()
    writeFixtureRepo(repo)
    fs.writeFileSync(
      path.join(repo.dir, 'src/lib.rs'),
      `${fakeEntry}pub fn write_it() {}\npub fn read_it() -> String { "ok".into() }\n`
    )
    const r = run(
      ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
      repo.dir
    )
    assert.notEqual(r.status, 0, label)
    assert.match(r.stderr, /entry/, label)
    assert.match(r.stderr, /not found/, label)
  }
})

test('file anchor accepts real declaration qualifiers and generics', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.writeFileSync(
    path.join(repo.dir, 'src/lib.rs'),
    'pub(crate) async fn entry<T: Clone>() -> String { write_it(); read_it() }\npub fn write_it() {}\npub fn read_it() -> String { "ok".into() }\n'
  )
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.equal(r.status, 0, r.stderr + r.stdout)
})

test('module directory anchor rejects comment-only and string-only symbols', () => {
  const cases = [
    ['line comment', '// pub fn module_entry() {}\n'],
    ['block comment', '/*\npub fn module_entry() {}\n*/\n'],
    ['string literal', 'const FAKE: &str = "\npub fn module_entry() {}\n";\n'],
    [
      'raw string literal',
      'const FAKE: &str = r#"\npub fn module_entry() {}\n"#;\n'
    ]
  ]
  for (const [label, content] of cases) {
    const repo = mkrepo()
    writeFixtureRepo(repo)
    fs.mkdirSync(path.join(repo.dir, 'src/module'), { recursive: true })
    fs.writeFileSync(path.join(repo.dir, 'src/module/child.rs'), content)
    const ledger = baseLedger()
    ledger.capabilities[0].entrypoints[0] = {
      kind: 'rust_fn',
      file: 'src/module',
      symbol: 'module_entry'
    }
    writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
    const r = run(
      ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
      repo.dir
    )
    assert.notEqual(r.status, 0, label)
    assert.match(r.stderr, /module_entry/, label)
    assert.match(r.stderr, /not found/, label)
  }
})

test('module directory anchor accepts a real qualified async generic declaration', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.mkdirSync(path.join(repo.dir, 'src/module/nested'), { recursive: true })
  fs.writeFileSync(
    path.join(repo.dir, 'src/module/nested/child.rs'),
    'pub(crate) async fn module_entry<T: Clone>() {}\n'
  )
  const ledger = baseLedger()
  ledger.capabilities[0].entrypoints[0] = {
    kind: 'rust_fn',
    file: 'src/module',
    symbol: 'module_entry'
  }
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.equal(r.status, 0, r.stderr + r.stdout)
})

test('symlinked anchor file is rejected', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.symlinkSync('lib.rs', path.join(repo.dir, 'src/link.rs'))
  const ledger = baseLedger()
  ledger.capabilities[0].entrypoints[0] = {
    kind: 'rust_fn',
    file: 'src/link.rs',
    symbol: 'entry'
  }
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /symlink/i)
  assert.match(r.stderr, /src\/link\.rs/)
})

test('symlinked module directory anchor is rejected', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.mkdirSync(path.join(repo.dir, 'src/real_module'), { recursive: true })
  fs.writeFileSync(
    path.join(repo.dir, 'src/real_module/child.rs'),
    'pub fn real_entry() {}\n'
  )
  fs.symlinkSync('real_module', path.join(repo.dir, 'src/linked_module'))
  const ledger = baseLedger()
  ledger.capabilities[0].entrypoints[0] = {
    kind: 'rust_fn',
    file: 'src/linked_module',
    symbol: 'real_entry'
  }
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /symlink/i)
  assert.match(r.stderr, /src\/linked_module/)
})

test('symlinked sibling module root is rejected', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.writeFileSync(
    path.join(repo.dir, 'src/real_root.rs'),
    'pub fn module_root_entry() {}\n'
  )
  fs.symlinkSync('real_root.rs', path.join(repo.dir, 'src/module.rs'))
  const ledger = baseLedger()
  ledger.capabilities[0].entrypoints[0] = {
    kind: 'rust_fn',
    file: 'src/module',
    symbol: 'module_root_entry'
  }
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /symlink/i)
  assert.match(r.stderr, /src\/module\.rs/)
})

test('symlink nested inside a module directory is rejected', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.writeFileSync(
    path.join(repo.dir, 'src/real.rs'),
    'pub fn hidden_entry() {}\n'
  )
  fs.mkdirSync(path.join(repo.dir, 'src/module'), { recursive: true })
  fs.symlinkSync('../real.rs', path.join(repo.dir, 'src/module/link.rs'))
  const ledger = baseLedger()
  ledger.capabilities[0].entrypoints[0] = {
    kind: 'rust_fn',
    file: 'src/module',
    symbol: 'hidden_entry'
  }
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /symlink/i)
  assert.match(r.stderr, /src\/module\/link\.rs/)
})

test('symlinked intermediate directory in an anchor path is rejected', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.mkdirSync(path.join(repo.dir, 'src/real_dir'), { recursive: true })
  fs.writeFileSync(
    path.join(repo.dir, 'src/real_dir/file.rs'),
    'pub fn nested_file_entry() {}\n'
  )
  fs.symlinkSync('real_dir', path.join(repo.dir, 'src/linked_dir'))
  const ledger = baseLedger()
  ledger.capabilities[0].entrypoints[0] = {
    kind: 'rust_fn',
    file: 'src/linked_dir/file.rs',
    symbol: 'nested_file_entry'
  }
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /symlink/i)
  assert.match(r.stderr, /src\/linked_dir/)
})

test('missing .rs anchor does not resolve through a .rs.rs sibling', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  fs.writeFileSync(
    path.join(repo.dir, 'src/foo.rs.rs'),
    'pub fn accidental_rs_rs_entry() {}\n'
  )
  const ledger = baseLedger()
  ledger.capabilities[0].entrypoints[0] = {
    kind: 'rust_fn',
    file: 'src/foo.rs',
    symbol: 'accidental_rs_rs_entry'
  }
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = run(
    ['validate', '--root', '.', '--base', 'HEAD', '--head', 'HEAD'],
    repo.dir
  )
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /src\/foo\.rs/)
  assert.match(r.stderr, /not found/)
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
  for (const cmd of ['nope']) {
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

test('witness runs rust and node commands from typed fields', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  // fake cargo/npm that record args
  const bin = path.join(repo.dir, 'bin')
  fs.mkdirSync(bin)
  fs.writeFileSync(
    path.join(bin, 'cargo'),
    '#!/usr/bin/env bash\necho "$@" >> "$FAKE_LOG"\nexit 0\n'
  )
  fs.writeFileSync(
    path.join(bin, 'npm'),
    '#!/usr/bin/env bash\necho "$@" >> "$FAKE_LOG"\nexit 0\n'
  )
  fs.chmodSync(path.join(bin, 'cargo'), 0o755)
  fs.chmodSync(path.join(bin, 'npm'), 0o755)
  const log = path.join(repo.dir, 'fake.log')
  const res = spawnSync(process.execPath, [script, 'witness', '--root', '.'], {
    cwd: repo.dir,
    encoding: 'utf8',
    env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, FAKE_LOG: log }
  })
  assert.equal(res.status, 0, res.stderr + res.stdout)
  const logged = fs.readFileSync(log, 'utf8')
  assert.match(
    logged,
    /test --bin demo t::it_works -- --exact --test-threads=1/
  )
})

test('witness runs node command from typed fields', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const ledger = baseLedger()
  ledger.capabilities[0].witness = {
    runner: 'node-test',
    target: 'plugins/core',
    test: 'cap fixture'
  }
  ledger.capabilities[0].persistence = null
  fs.mkdirSync(path.join(repo.dir, 'plugins/core'), { recursive: true })
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  repo.runGit('add', '.')
  repo.runGit('commit', '-m', 'node')
  const bin = path.join(repo.dir, 'bin')
  fs.mkdirSync(bin)
  fs.writeFileSync(
    path.join(bin, 'cargo'),
    '#!/usr/bin/env bash\necho "$@" >> "$FAKE_LOG"\nexit 0\n'
  )
  fs.writeFileSync(
    path.join(bin, 'npm'),
    '#!/usr/bin/env bash\necho "$@" >> "$FAKE_LOG"\nexit 0\n'
  )
  fs.chmodSync(path.join(bin, 'cargo'), 0o755)
  fs.chmodSync(path.join(bin, 'npm'), 0o755)
  const log = path.join(repo.dir, 'fake.log')
  const res = spawnSync(process.execPath, [script, 'witness', '--root', '.'], {
    cwd: repo.dir,
    encoding: 'utf8',
    env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, FAKE_LOG: log }
  })
  assert.equal(res.status, 0, res.stderr + res.stdout)
  const logged = fs.readFileSync(log, 'utf8')
  assert.match(
    logged,
    /--prefix plugins\/core test -- --test-name-pattern cap fixture/
  )
})

test('failing witness reports capability id and test name', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const bin = path.join(repo.dir, 'bin')
  fs.mkdirSync(bin)
  fs.writeFileSync(
    path.join(bin, 'cargo'),
    '#!/usr/bin/env bash\necho "FAIL BOOM" >&2\nexit 1\n'
  )
  fs.chmodSync(path.join(bin, 'cargo'), 0o755)
  const res = spawnSync(process.execPath, [script, 'witness', '--root', '.'], {
    cwd: repo.dir,
    encoding: 'utf8',
    env: { ...process.env, PATH: `${bin}:${process.env.PATH}` }
  })
  assert.notEqual(res.status, 0)
  const out = res.stderr + res.stdout
  assert.match(out, /fixture-memory-roundtrip/)
  assert.match(out, /t::it_works/)
})

test('witness dedupes identical runs across witness and persistence probe', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const bin = path.join(repo.dir, 'bin')
  fs.mkdirSync(bin)
  fs.writeFileSync(
    path.join(bin, 'cargo'),
    '#!/usr/bin/env bash\necho "$@" >> "$FAKE_LOG"\nexit 0\n'
  )
  fs.chmodSync(path.join(bin, 'cargo'), 0o755)
  const log = path.join(repo.dir, 'fake.log')
  const res = spawnSync(process.execPath, [script, 'witness', '--root', '.'], {
    cwd: repo.dir,
    encoding: 'utf8',
    env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, FAKE_LOG: log }
  })
  assert.equal(res.status, 0, res.stderr + res.stdout)
  const logged = fs.readFileSync(log, 'utf8').trim().split('\n').filter(Boolean)
  // witness and persistence.probe_test are identical in fixture -> one run
  assert.equal(logged.length, 1)
  assert.match(logged[0], /--bin demo t::it_works -- --exact --test-threads=1/)
})

const FIXTURE_PATCH =
  'tests/capability-mutations/fixture-memory-roundtrip.patch'

function installMutationCargo(repo) {
  const bin = path.join(repo.dir, 'bin')
  fs.mkdirSync(bin, { recursive: true })
  const cargo = path.join(bin, 'cargo')
  fs.writeFileSync(
    cargo,
    [
      '#!/usr/bin/env bash',
      "if grep -q 'COMPILE_BREAK' src/lib.rs; then",
      "  echo 'error[E0425]: cannot find value COMPILE_BREAK in this scope' >&2",
      '  exit 101',
      'fi',
      "if grep -q 'pub fn entry() -> String { read_it() }' src/lib.rs; then",
      "  echo 'test t::it_works ... FAILED' >&2",
      "  echo \"thread 't::it_works' panicked at 'assertion failed: CAPABILITY_FIXTURE_SENTINEL'\" >&2",
      '  exit 101',
      'fi',
      "echo 'test t::it_works ... ok'",
      'exit 0',
      ''
    ].join('\n')
  )
  fs.chmodSync(cargo, 0o755)
  return bin
}

function runMutate(repo, bin) {
  return spawnSync(process.execPath, [script, 'mutate', '--root', '.'], {
    cwd: repo.dir,
    encoding: 'utf8',
    env: bin
      ? { ...process.env, PATH: `${bin}:${process.env.PATH}` }
      : process.env
  })
}

function writePatch(repo, text) {
  fs.writeFileSync(path.join(repo.dir, FIXTURE_PATCH), text)
}

test('mutated witness expected assertion failure passes the gate', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const bin = installMutationCargo(repo)
  const r = runMutate(repo, bin)
  assert.equal(r.status, 0, r.stderr + r.stdout)
  assert.match(r.stdout, /mutate ok \(1 capability mutation/)
})

test('mutated witness pass fails the gate', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const bin = installMutationCargo(repo)
  writePatch(
    repo,
    'diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,3 +1,4 @@\n pub fn entry() -> String { write_it(); read_it() }\n pub fn write_it() {}\n+// mutation does not change behavior\n pub fn read_it() -> String { "ok".into() }\n'
  )
  const r = runMutate(repo, bin)
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /unexpected pass/)
})

test('mutated witness compile failure fails the gate', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const bin = installMutationCargo(repo)
  writePatch(
    repo,
    'diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,3 +1,4 @@\n pub fn entry() -> String { write_it(); read_it() }\n pub fn write_it() {}\n+COMPILE_BREAK\n pub fn read_it() -> String { "ok".into() }\n'
  )
  const r = runMutate(repo, bin)
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /expected failure/)
  assert.match(r.stderr, /compile/)
})

test('mutate rejects patch paths that escape or are absolute', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const bin = installMutationCargo(repo)
  const cases = [
    ['+++ b/../escape.rs', /escapes repository/],
    ['+++ /etc/passwd', /absolute path/]
  ]
  for (const [header, expected] of cases) {
    writePatch(
      repo,
      `diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n${header}\n@@ -1 +1 @@\n-x\n+y\n`
    )
    const r = runMutate(repo, bin)
    assert.notEqual(r.status, 0, header)
    assert.match(r.stderr, expected, header)
  }
})

test('mutate rejects patch that changes tests', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const bin = installMutationCargo(repo)
  fs.mkdirSync(path.join(repo.dir, 'tests'), { recursive: true })
  fs.writeFileSync(path.join(repo.dir, 'tests/foo_test.rs'), 'old\n')
  writePatch(
    repo,
    'diff --git a/tests/foo_test.rs b/tests/foo_test.rs\n--- a/tests/foo_test.rs\n+++ b/tests/foo_test.rs\n@@ -1 +1 @@\n-old\n+new\n'
  )
  const r = runMutate(repo, bin)
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /tests/)
})

test('mutate rejects patch that does not apply', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const bin = installMutationCargo(repo)
  writePatch(
    repo,
    'diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-NOT THERE\n+pub fn entry() -> String { read_it() }\n'
  )
  const r = runMutate(repo, bin)
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /does not apply|git apply --check/)
})

test('mutate rejects patch outside allowed dir', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const bin = installMutationCargo(repo)
  const ledger = baseLedger()
  ledger.capabilities[0].mutation.patch = 'tmp/x.patch'
  fs.mkdirSync(path.join(repo.dir, 'tmp'), { recursive: true })
  fs.writeFileSync(
    path.join(repo.dir, 'tmp/x.patch'),
    'diff --git a/src/lib.rs b/src/lib.rs\n'
  )
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), ledger)
  const r = runMutate(repo, bin)
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /tests\/capability-mutations\//)
})

test('mutate with empty ledger returns explicit zero result', () => {
  const repo = mkrepo()
  fs.mkdirSync(path.join(repo.dir, 'docs'), { recursive: true })
  writeJson(path.join(repo.dir, 'docs/capabilities.json'), {
    schema_version: 1,
    capabilities: []
  })
  const r = runMutate(repo, null)
  assert.equal(r.status, 0, r.stderr + r.stdout)
  assert.match(r.stdout, /mutate ok \(0 capability mutation/)
})

test('mutate --shard partitions 4 rust and 2 node capabilities evenly with 2 rust per shard', () => {
  const repo = mkrepo()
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
  const makeCap = (id, runner, testName) => {
    const patchRel = `tests/capability-mutations/${id}.patch`
    fs.writeFileSync(
      path.join(dir, patchRel),
      `diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,4 +1,4 @@\n-pub fn entry() -> String { write_it(); read_it() }\n+pub fn entry() -> String { read_it() }\n pub fn write_it() {}\n pub fn read_it() -> String { "ok".into() }\n #[cfg(test)] mod t { #[test] fn it_works() { super::entry(); } }\n`
    )
    return {
      id,
      claim: `Claim ${id}`,
      entrypoints: [{ kind: 'rust_fn', file: 'src/lib.rs', symbol: 'entry' }],
      write_path: [{ kind: 'rust_fn', file: 'src/lib.rs', symbol: 'write_it' }],
      read_path: [{ kind: 'rust_fn', file: 'src/lib.rs', symbol: 'read_it' }],
      witness: {
        runner,
        target: runner === 'rust-bin' ? 'demo' : 'plugins/core',
        test: testName
      },
      persistence: null,
      mutation: {
        patch: patchRel,
        expected_failure: 'CAPABILITY_FIXTURE_SENTINEL'
      },
      docs: ['docs/capabilities-ledger.md']
    }
  }
  const caps = [
    makeCap('node-1', 'node-test', 't::it_works'),
    makeCap('rust-1', 'rust-bin', 't::it_works'),
    makeCap('rust-2', 'rust-bin', 't::it_works'),
    makeCap('node-2', 'node-test', 't::it_works'),
    makeCap('rust-3', 'rust-bin', 't::it_works'),
    makeCap('rust-4', 'rust-bin', 't::it_works')
  ]
  writeJson(path.join(dir, 'docs/capabilities.json'), {
    schema_version: 1,
    capabilities: caps
  })
  repo.runGit('add', '.')
  repo.runGit('commit', '-m', 'mixed')

  const bin = installMutationCargo(repo)
  const npm = path.join(bin, 'npm')
  fs.writeFileSync(
    npm,
    [
      '#!/usr/bin/env bash',
      'echo "test t::it_works ... FAILED" >&2',
      'echo "CAPABILITY_FIXTURE_SENTINEL" >&2',
      'exit 1',
      ''
    ].join('\n')
  )
  fs.chmodSync(npm, 0o755)

  const seen = []
  for (let s = 1; s <= 2; s += 1) {
    const r = spawnSync(
      process.execPath,
      [script, 'mutate', '--root', '.', '--shard', `${s}/2`],
      {
        cwd: dir,
        encoding: 'utf8',
        env: { ...process.env, PATH: `${bin}:${process.env.PATH}` }
      }
    )
    assert.equal(r.status, 0, `shard ${s}: ${r.stderr + r.stdout}`)
    assert.match(r.stdout, new RegExp(`shard ${s}/2\\)`))
    const ids = [...r.stderr.matchAll(/mutate capability=([a-z0-9-]+)/g)].map(
      (m) => m[1]
    )
    const rustCount = ids.filter((id) => id.startsWith('rust-')).length
    assert.equal(rustCount, 2, `shard ${s} must run 2 rust caps, got ${ids}`)
    seen.push(...ids)
  }
  assert.deepEqual(seen.sort(), caps.map((c) => c.id).sort())
})

test('mutate --shard rejects invalid values with exit 2', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  for (const args of [
    ['mutate', '--root', '.', '--shard', '0/4'],
    ['mutate', '--root', '.', '--shard', '5/4'],
    ['mutate', '--root', '.', '--shard', '1/0'],
    ['mutate', '--root', '.', '--shard', 'abc'],
    ['mutate', '--root', '.', '--shard']
  ]) {
    const r = run(args, repo.dir)
    assert.equal(r.status, 2, `${args.join(' ')}: ${r.stderr + r.stdout}`)
    assert.match(r.stderr, /invalid --shard/)
  }
})

test('mutate --shard handles empty shard cleanly', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  const r = run(['mutate', '--root', '.', '--shard', '3/3'], repo.dir)
  assert.equal(r.status, 0, r.stderr + r.stdout)
  assert.match(r.stdout, /mutate ok \(0 capability mutation\(s\), shard 3\/3\)/)
})

for (const branch of ['main', 'master', 'develop']) {
  test(`base falls back to origin/${branch}`, () => {
    const { dir, runGit } = mkrepo()
    runGit('commit', '-q', '--allow-empty', '-m', 'one')
    runGit('update-ref', `refs/remotes/origin/${branch}`, 'HEAD')
    runGit('commit', '-q', '--allow-empty', '-m', 'two')
    assert.equal(resolveBase(dir, null), `origin/${branch}`)
    fs.rmSync(dir, { recursive: true, force: true })
  })
}
