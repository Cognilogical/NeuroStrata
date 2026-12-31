// Tests for the harness pages script: node --test scripts/harness-pages.test.mjs
import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { loadRun } from './harness-pages.mjs'
import { REFUSED_KIND } from './smoke-model.mjs'

const tmp = () => fs.mkdtempSync(path.join(os.tmpdir(), 'harness-pages-'))

/** Writes a small run folder: run.json, capture.jsonl and request bodies. */
function writeRun(dir, { manifest = {}, capture, requests = {} } = {}) {
  fs.mkdirSync(dir, { recursive: true })
  const run = {
    log_schema: 1,
    started_at: '2026-01-01T00:00:00.000Z',
    versions: { new: '1.2.3', old: '1.1.0' },
    harnesses: [{ name: 'claude', package: 'p', version: '1', mode: 'plain' }],
    planned: [
      {
        key: 'claude/plain/first',
        harness: 'claude',
        mode: 'plain',
        scenario: 'first'
      }
    ],
    options: { skip: [] },
    outcomes: { 'claude/plain/first': 'ran' },
    markers: [],
    // sha256 of 'nobody'
    private_names_sha256: [
      '6382b3cc881412b77bfcaeed026001c00d9e3025e66c20f6e7e92f079851462a'
    ],
    private_name_lengths: [6],
    capture_incomplete: false,
    state: 'complete',
    ...manifest
  }
  const countOf = (l) => l.length
  const lines = capture ?? [
    {
      t: 'request',
      id: 0,
      model: 'claude',
      scenario: 'claude/plain/first',
      session: 'main',
      route: 'messages',
      kind: 'work',
      headers: {},
      bytes: 10,
      line: 0
    },
    {
      t: 'event',
      model: 'claude',
      scenario: 'claude/plain/first',
      session: 'main',
      name: 'prompt',
      how: 'requested'
    }
  ]
  if (!('capture_lines' in manifest)) run.capture_lines = countOf(lines)
  fs.writeFileSync(path.join(dir, 'run.json'), JSON.stringify(run))
  fs.writeFileSync(
    path.join(dir, 'capture.jsonl'),
    lines
      .map((l) => (typeof l === 'string' ? l : JSON.stringify(l)))
      .join('\n') + '\n'
  )
  const bodies = Object.keys(requests).length
    ? requests
    : {
        claude: [
          { kind: 'work', body: { messages: [], tools: [{ name: 'Read' }] } }
        ]
      }
  for (const [model, list] of Object.entries(bodies))
    fs.writeFileSync(
      path.join(dir, `${model}-requests.jsonl`),
      list.map((l) => JSON.stringify(l)).join('\n') + '\n'
    )
  return dir
}

const refuses = async (dir, word, opts = {}) =>
  assert.rejects(loadRun(dir, opts), (e) => {
    assert.match(e.message, new RegExp(word))
    assert.ok(e.message.includes(dir), `names the folder: ${e.message}`)
    return true
  })

test('loads a complete run', async () => {
  const dir = writeRun(tmp())
  const run = await loadRun(dir)
  const s = run.scenarios.get('claude/plain/first')
  assert.equal(s.requests.length, 1)
  assert.deepEqual(s.requests[0].body.tools, [{ name: 'Read' }])
  assert.equal(s.events.length, 1)
  assert.deepEqual(run.missing, [])
})

test('reads only the given run', async () => {
  const parent = tmp()
  const a = writeRun(path.join(parent, 'neurostrata-smoke-a'))
  writeRun(path.join(parent, 'neurostrata-smoke-b'), {
    manifest: {
      planned: [
        {
          key: 'codex/plain/first',
          harness: 'codex',
          mode: 'plain',
          scenario: 'first'
        }
      ],
      outcomes: { 'codex/plain/first': 'ran' }
    },
    capture: [
      {
        t: 'request',
        id: 0,
        model: 'codex',
        scenario: 'codex/plain/first',
        session: 'main',
        route: 'responses',
        kind: 'work',
        headers: {},
        bytes: 1,
        line: 0
      }
    ],
    requests: { codex: [{ kind: 'work', body: { input: [] } }] }
  })
  const run = await loadRun(a)
  assert.deepEqual([...run.scenarios.keys()], ['claude/plain/first'])
})

test('fallback layout', async () => {
  const dir = tmp()
  writeRun(path.join(dir, 'logs'))
  const run = await loadRun(dir)
  assert.equal(run.scenarios.get('claude/plain/first').requests.length, 1)
})

test('refuses no manifest', async () => {
  const dir = tmp()
  await refuses(dir, 'no run.json')
})

test('refuses wrong schema', async () => {
  for (const log_schema of [0, 2]) {
    const dir = writeRun(tmp(), { manifest: { log_schema } })
    await refuses(dir, 'log_schema')
  }
})

test('refuses a cut-off line', async () => {
  const dir = writeRun(tmp())
  fs.appendFileSync(path.join(dir, 'capture.jsonl'), '{"t":"event","name":"x"')
  await refuses(dir, 'malformed')
})

test('refuses an interrupted run', async () => {
  const dir = writeRun(tmp(), {
    manifest: {
      state: 'interrupted',
      planned: [
        {
          key: 'claude/plain/first',
          harness: 'claude',
          mode: 'plain',
          scenario: 'first'
        },
        {
          key: 'claude/plain/next',
          harness: 'claude',
          mode: 'plain',
          scenario: 'next'
        }
      ]
    }
  })
  await refuses(dir, 'interrupted')
  const run = await loadRun(dir, { partial: true })
  assert.deepEqual(run.missing, ['claude/plain/next'])
})

test('refuses failed to run', async () => {
  const dir = writeRun(tmp(), {
    manifest: { outcomes: { 'claude/plain/first': 'failed to run' } }
  })
  await refuses(dir, 'failed to run')
  const run = await loadRun(dir, { partial: true })
  assert.deepEqual(run.missing, ['claude/plain/first'])
})

test('refuses capture_incomplete', async () => {
  const dir = writeRun(tmp(), { manifest: { capture_incomplete: true } })
  await refuses(dir, 'incomplete')
  await loadRun(dir, { partial: true })
})

test('refuses oversize', async () => {
  const dir = writeRun(tmp())
  fs.appendFileSync(
    path.join(dir, 'capture.jsonl'),
    JSON.stringify({ t: 'event', data: 'x'.repeat(6e6) }) + '\n'
  )
  await refuses(dir, '5 MB')
})

test('refuses a run with skips', async () => {
  const dir = writeRun(tmp(), { manifest: { options: { skip: ['handoff'] } } })
  await refuses(dir, 'handoff')
  const run = await loadRun(dir, { partial: true })
  assert.deepEqual(run.skipped, ['handoff'])
})

// ------------------------------------------------------------ Task 5
import {
  parts,
  pieces,
  firstDifference,
  attribution,
  render,
  privacyProblems,
  publish
} from './harness-pages.mjs'
import { createHash } from 'node:crypto'

const FRAME = (rule) =>
  `[NeuroStrata Active Context] task\n[NeuroStrata Golden Rules — ALWAYS ENFORCED]\n- ${rule}\n[NeuroStrata End Active Context]`
const user = (text) => ({ role: 'user', content: text })
let ids = 0
/** A run as loadRun returns it, built in memory: scenarios is a list of
 *  { key, requests: [{ session, body, route }], events, calls, results }. */
function fakeRun({
  harness = 'claude',
  mode = 'plain',
  scenarios,
  markers = [],
  names = []
}) {
  const planned = scenarios.map((s) => ({
    key: s.key,
    harness,
    mode,
    scenario: s.key.split('/')[2]
  }))
  const map = new Map()
  for (const s of scenarios)
    map.set(s.key, {
      ...planned.find((p) => p.key === s.key),
      requests: s.requests.map((r) => ({
        t: 'request',
        id: ids++,
        model: harness,
        scenario: s.key,
        session: r.session ?? 'main',
        route: r.route ?? 'messages',
        kind: r.kind ?? 'work',
        headers: {},
        body: r.body
      })),
      calls: s.calls ?? [],
      results: s.results ?? [],
      events: s.events ?? []
    })
  return {
    dir: 'x',
    manifest: {
      log_schema: 1,
      versions: { new: '1.2.3', old: '1.1.0' },
      harnesses: [{ name: harness, package: 'pkg', version: '9', mode }],
      planned,
      outcomes: Object.fromEntries(planned.map((p) => [p.key, 'ran'])),
      markers,
      private_names_sha256: names.map((n) =>
        createHash('sha256').update(n).digest('hex')
      ),
      private_name_lengths: [...new Set(names.map((n) => n.length))],
      options: { skip: [] },
      state: 'complete'
    },
    scenarios: map,
    missing: [],
    skipped: []
  }
}
const anthropic = (system, messages, tools = [{ name: 'Read' }]) => ({
  model: 'm',
  system,
  messages,
  tools
})

test('rule added before the boundary', () => {
  const ph = new Map()
  const prev = anthropic('You are Claude.', [user('Please start.')])
  const cur = anthropic('You are Claude.\n' + FRAME('rule0123456789ab'), [
    user('Please start.')
  ])
  assert.deepEqual(firstDifference(prev, cur, ph, 'anthropic'), {
    raw: 'system',
    normalized: 'system'
  })
})

test('rule replaced is a change', () => {
  const ph = new Map()
  const a = anthropic(FRAME('rule0123456789ab'), [user('Please start.')])
  const b = anthropic(FRAME('rule111111111111'), [user('Please start.')])
  firstDifference(a, a, ph, 'anthropic')
  assert.deepEqual(firstDifference(a, b, ph, 'anthropic'), {
    raw: 'system',
    normalized: 'system'
  })
})

test('marker-only change is equal once normalized', () => {
  const a = anthropic(FRAME('rule0123456789ab'), [user('x')])
  const b = anthropic(FRAME('rule111111111111'), [user('x')])
  const [pa, pb] = [new Map(), new Map()]
  firstDifference(a, a, pa, 'anthropic')
  firstDifference(b, b, pb, 'anthropic')
  // In two runs, the same position gets the same placeholder.
  assert.deepEqual([...pa.values()], [...pb.values()])
})

test('reordered tools', () => {
  const a = anthropic('s', [user('x')], [{ name: 'A' }, { name: 'B' }])
  const b = anthropic('s', [user('x')], [{ name: 'B' }, { name: 'A' }])
  assert.equal(
    firstDifference(a, b, new Map(), 'anthropic').normalized,
    'tools'
  )
})

test('shortened history', () => {
  const a = anthropic('s', [user('1'), user('2'), user('3')])
  const b = anthropic('s', [user('1')])
  assert.equal(
    firstDifference(a, b, new Map(), 'anthropic').normalized,
    'message[1]'
  )
})

test('Anthropic order', () => {
  const a = anthropic('s', [user('x')], [{ name: 'A' }])
  const b = anthropic('t', [user('x')], [{ name: 'B' }])
  assert.equal(
    firstDifference(a, b, new Map(), 'anthropic').normalized,
    'tools'
  )
  assert.equal(firstDifference(a, a, new Map(), 'anthropic').raw, 'none')
})

test('Chat instructions', () => {
  const body = {
    tools: [{ type: 'function', function: { name: 'read' } }],
    messages: [{ role: 'developer', content: 'Be brief.' }, user('hi')]
  }
  const names = parts(body, 'chat').map((p) => p.name)
  assert.deepEqual(names, ['tools', 'instructions', 'message[1]'])
})

test('A to B to A', () => {
  const run = fakeRun({
    harness: 'opencode',
    scenarios: [
      {
        key: 'opencode/plain/two',
        requests: [
          { session: 'A', body: anthropic('s', [user('Please start.')]) },
          { session: 'B', body: anthropic('s', [user('Hello.')]) },
          {
            session: 'A',
            body: anthropic('s', [
              user('Please start.'),
              { role: 'assistant', content: 'ok' },
              user('Please go on.')
            ])
          }
        ]
      }
    ]
  })
  const page = render(run).get('opencode.md')
  // The third request is compared with the first (A), so its first change
  // is a new message, not the first message B sent.
  assert.match(page, /\| 3 \| A \|[^\n]*message\[1\] \/ message\[1\]/)
})

test('clear has no request', () => {
  const run = fakeRun({
    scenarios: [
      {
        key: 'claude/plain/clear',
        requests: [{ body: anthropic('s', [user('Please start.')]) }],
        events: [
          { name: 'prompt', how: 'requested', session: 'before-clear' },
          { name: '/clear', how: 'requested', session: 'before-clear' }
        ]
      }
    ]
  })
  const page = render(run).get('claude-code.md')
  const events = page.split('#### Events')[1]
  assert.match(events, /`\/clear` \(requested, before-clear\)/)
  assert.ok(!/\/clear[^\n]*\| 1 \|/.test(page))
})

test('code mode result', () => {
  const callId = 'call_smoke7'
  const body = {
    model: 'm',
    system: 's',
    tools: [{ name: 'execute' }],
    messages: [
      user('Please start.'),
      {
        role: 'assistant',
        content: [{ type: 'tool_use', id: callId, name: 'execute', input: {} }]
      },
      {
        role: 'user',
        content: [
          {
            type: 'tool_result',
            tool_use_id: callId,
            content: 'tasks: rule0123456789ab'
          }
        ]
      }
    ]
  }
  const run = fakeRun({
    harness: 'opencode',
    mode: 'code',
    markers: [{ kind: 'rule', value: 'rule0123456789ab' }],
    scenarios: [
      {
        key: 'opencode/code/first',
        requests: [{ body }],
        calls: [{ t: 'call', callId, fromRequest: 0, neurostrata: true }]
      }
    ]
  })
  const request = run.scenarios.get('opencode/code/first').requests[0]
  const found = pieces(request, run)
  assert.equal(found.length, 1)
  assert.equal(found[0].delivery, 'call result')
  assert.equal(found[0].where, `result:${callId}`)
  assert.equal(found[0].exact, true)
})

test('frame and loose marker pieces; own calls skipped', () => {
  const body = anthropic(FRAME('rule0123456789ab'), [
    user('Please start. note0123456789ab is here'),
    {
      role: 'assistant',
      content: [
        {
          type: 'tool_use',
          id: 'call_smoke1',
          name: 'x',
          input: { a: 'fact0123456789ab' }
        }
      ]
    }
  ])
  const run = fakeRun({
    markers: [
      { kind: 'rule', value: 'rule0123456789ab' },
      { kind: 'handoff', value: 'note0123456789ab' },
      { kind: 'fact', value: 'fact0123456789ab' }
    ],
    scenarios: [{ key: 'claude/plain/first', requests: [{ body }] }]
  })
  const found = pieces(run.scenarios.get('claude/plain/first').requests[0], run)
  assert.deepEqual(
    found.map((p) => [p.kind, p.where, p.exact]),
    [
      ['frame', 'system', true],
      ['handoff', 'message[0]', false]
    ]
  )
})

test('unknown child is not compared', () => {
  const run = fakeRun({
    scenarios: [
      {
        key: 'claude/plain/child',
        requests: [
          {
            body: {
              ...anthropic('s', [user('Please start.')]),
              metadata: { user_id: 'aaaaaaaaaaaa' }
            }
          },
          {
            body: {
              ...anthropic('s', [user('Look at it.')]),
              metadata: { user_id: 'bbbbbbbbbbbb' }
            }
          },
          {
            body: {
              ...anthropic('s', [
                user('Please start.'),
                { role: 'assistant', content: 'ok' },
                user('go')
              ]),
              metadata: { user_id: 'aaaaaaaaaaaa' }
            }
          }
        ]
      }
    ]
  })
  const reqs = run.scenarios.get('claude/plain/child').requests
  assert.equal(attribution(reqs[1], run), 'unknown')
  assert.equal(attribution(reqs[0], run), 'own')
  const page = render(run).get('claude-code.md')
  // The session's own requests come first, then the unknown one, unpaired.
  assert.match(page, /\| 2 \| main \|[^\n]*\| key A, same \|/)
  assert.match(
    page,
    /\| 3 \| main \(unknown\) \|[^\n]*\| not compared \/ not compared \| not compared \|/
  )
})

test('missing keys', () => {
  const run = fakeRun({
    scenarios: [
      {
        key: 'claude/plain/first',
        requests: [
          { body: anthropic('s', [user('Please start.')]) },
          { body: anthropic('s', [user('Please start.'), user('more')]) }
        ]
      }
    ]
  })
  const page = render(run).get('claude-code.md')
  assert.match(page, /no cache key/)
  assert.ok(!/\bequal\b/.test(page))
})

test('each section kind', () => {
  const run = fakeRun({
    scenarios: [
      {
        key: 'claude/plain/first',
        requests: [
          { body: anthropic('s', [user('Please start.')]) },
          { route: 'count_tokens', kind: 'count_tokens', body: undefined }
        ],
        events: [
          { name: 'prompt', how: 'requested', session: 'main' },
          { name: 'compaction', how: 'requested', session: 'main' },
          { name: 'subagent-spawn', how: 'observed', session: 'main' },
          { name: 'end', how: 'observed', session: 'main' }
        ]
      }
    ]
  })
  const page = render(run).get('claude-code.md')
  for (const heading of [
    '# ',
    '## first',
    '#### Requests',
    '#### Events',
    '#### Other requests',
    '## Caching',
    '## Not seen'
  ])
    assert.ok(page.includes(heading), heading)
  assert.match(page, /count_tokens: 1/)
  assert.match(
    page,
    /Billed tokens, cache hits and tokenizing: the scripted model can't show them\./
  )
})

test('two runs of the same versions give the same page', () => {
  const one = (m, key, call, path, time) =>
    fakeRun({
      markers: [{ kind: 'rule', value: m }],
      scenarios: [
        {
          key: 'claude/plain/first',
          requests: [
            {
              body: {
                ...anthropic(FRAME(m) + `\ncwd ${path} at ${time}`, [
                  user('Please start.')
                ]),
                metadata: { user_id: key }
              }
            },
            {
              body: {
                ...anthropic(FRAME(m) + `\ncwd ${path} at ${time}`, [
                  user('Please start.'),
                  {
                    role: 'assistant',
                    content: [
                      { type: 'tool_use', id: call, name: 'Read', input: {} }
                    ]
                  },
                  {
                    role: 'user',
                    content: [
                      { type: 'tool_result', tool_use_id: call, content: 'x' }
                    ]
                  }
                ]),
                metadata: { user_id: key }
              }
            }
          ]
        }
      ]
    })
  const a = render(
    one(
      'rule0123456789ab',
      'aaaaaaaaaaaa',
      'call_smoke3',
      '/tmp/neurostrata-smoke-AbC123/p',
      '2026-01-01T10:00:00.123Z'
    )
  )
  const b = render(
    one(
      'rule999999999999',
      'bbbbbbbbbbbb',
      'call_smoke9',
      '/tmp/neurostrata-smoke-ZzZ999/p',
      '2026-02-03T11:12:13.456Z'
    )
  )
  assert.equal(a.get('claude-code.md'), b.get('claude-code.md'))
})

test('codex wait is left out and noted', () => {
  const wait = 'call_smoke5'
  const base = [user('Please start.')]
  const reqs = (waited) => [
    {
      route: 'responses',
      body: { instructions: 'i', tools: [{ name: 'exec' }], input: base }
    },
    ...(waited
      ? [
          {
            route: 'responses',
            body: {
              instructions: 'i',
              tools: [{ name: 'exec' }],
              input: [
                ...base,
                {
                  type: 'function_call',
                  call_id: wait,
                  name: 'exec_command',
                  arguments: '{}'
                },
                { type: 'function_call_output', call_id: wait, output: 'slept' }
              ]
            }
          }
        ]
      : [])
  ]
  const make = (waited) =>
    fakeRun({
      harness: 'codex',
      scenarios: [
        {
          key: 'codex/plain/child',
          requests: reqs(waited),
          calls: waited
            ? [
                {
                  t: 'call',
                  callId: wait,
                  fromRequest: 0,
                  neurostrata: false,
                  driverWait: true
                }
              ]
            : []
        }
      ]
    })
  const [a, b] = [
    render(make(true)).get('codex.md'),
    render(make(false)).get('codex.md')
  ]
  assert.equal(a, b)
  assert.match(a, /the driver waited for the child/)
})

test('route labels are not paths', () => {
  assert.deepEqual(
    privacyProblems(
      '| messages | count_tokens | responses | message[1] |',
      fakeRun({ scenarios: [] })
    ),
    []
  )
})

test('refuses leftover private names', async () => {
  const run = fakeRun({ scenarios: [], names: ['someone'] })
  const leaked = 'result: someone /home/someone/x C:\\Users\\x sk-abcdefghij'
  const problems = privacyProblems(leaked, run)
  assert.ok(
    problems.some((p) => /private name/.test(p)),
    problems.join()
  )
  assert.ok(problems.some((p) => /Unix path/.test(p)))
  assert.ok(problems.some((p) => /Windows path/.test(p)))
  assert.ok(problems.some((p) => /key/.test(p)))
  const out = path.join(tmp(), 'pages')
  fs.mkdirSync(out)
  fs.writeFileSync(path.join(out, 'claude.md'), 'old')
  await assert.rejects(
    publish(new Map([['claude.md', leaked]]), out, { run }),
    (e) => /private name/.test(e.message) && /Windows path/.test(e.message)
  )
  assert.equal(fs.readFileSync(path.join(out, 'claude.md'), 'utf8'), 'old')
})

test('publish is all or nothing', async () => {
  const out = path.join(tmp(), 'pages')
  fs.mkdirSync(out)
  const names = ['claude.md', 'codex.md', 'opencode.md', 'opencode-code.md']
  for (const n of names) fs.writeFileSync(path.join(out, n), 'old')
  let writes = 0
  const writeFile = (file, text) => {
    if (++writes === 3) throw new Error('disk full')
    fs.writeFileSync(file, text)
  }
  const pages = new Map(names.map((n) => [n, 'new']))
  await assert.rejects(publish(pages, out, { writeFile }), /disk full/)
  for (const n of names)
    assert.equal(fs.readFileSync(path.join(out, n), 'utf8'), 'old')
  fs.writeFileSync(out + '.lock', String(process.pid))
  await assert.rejects(publish(pages, out, { waitMs: 200 }), /locked/)
  fs.rmSync(out + '.lock')
  await publish(pages, out)
  for (const n of names)
    assert.equal(fs.readFileSync(path.join(out, n), 'utf8'), 'new')
  assert.deepEqual(fs.readdirSync(path.dirname(out)).sort(), ['pages'])
})

test('over 200 KB', async () => {
  const out = path.join(tmp(), 'pages')
  const big =
    '# Page\n\n## first\n\nx\n\n## live\n\n' + 'yes no '.repeat(30_000)
  await assert.rejects(
    publish(new Map([['claude.md', big]]), out),
    /claude\.md is over 200 KB, in section "live"/
  )
})

test('fixtures are clean', () => {
  const root = path.join(
    path.dirname(fileURLToPath(import.meta.url)),
    'fixtures',
    'harness-pages'
  )
  const files = fs.existsSync(root)
    ? fs
        .readdirSync(root, { recursive: true })
        .filter((f) => fs.statSync(path.join(root, f)).isFile())
    : []
  const run = fakeRun({ scenarios: [] })
  for (const f of files)
    assert.deepEqual(
      privacyProblems(fs.readFileSync(path.join(root, f), 'utf8'), run),
      [],
      f
    )
})

test('a compacted session stays its own', () => {
  const run = fakeRun({
    scenarios: [
      {
        key: 'claude/plain/first',
        requests: [
          { body: anthropic('s', [user('Please start.')]) },
          {
            body: anthropic('s', [
              user('<summary>Some files were read.</summary>'),
              user('Please go on.')
            ])
          }
        ]
      }
    ]
  })
  const reqs = run.scenarios.get('claude/plain/first').requests
  assert.equal(attribution(reqs[1], run), 'own')
})

test('a compaction request is labelled', () => {
  const run = fakeRun({
    scenarios: [
      {
        key: 'claude/plain/first',
        requests: [
          { body: anthropic('s', [user('Please start.')]) },
          {
            kind: 'summary',
            body: { model: 'm', system: 's', messages: [user('Summarize.')] }
          }
        ]
      }
    ]
  })
  assert.match(
    render(run).get('claude-code.md'),
    /\| 2 \| main \| messages \(anthropic, summary\) \|/
  )
})

test('a path after a scheme keeps the scheme', async () => {
  const { normalize } = await import('./harness-pages.mjs')
  assert.equal(
    normalize('file:/tmp/a/b and C:\\x\\y', new Map()),
    'file:path#1 and path#2'
  )
})

test('long hashes get a placeholder', async () => {
  const { normalize } = await import('./harness-pages.mjs')
  assert.equal(
    normalize(`rule:${'ab'.repeat(32)} x`, new Map()),
    'rule:hash#1 x'
  )
})

test('a Codex command session number gets a placeholder', async () => {
  const { normalize } = await import('./harness-pages.mjs')
  const tag = (n) => `<command_sessions>running ${n}</command_sessions>`
  assert.equal(
    normalize(tag(87481), new Map()),
    normalize(tag(1775), new Map())
  )
  // Callers pass JSON text, where a newline before the number is `\n`.
  const json = (n) =>
    JSON.stringify({ text: `<command_sessions>\n${n}</command_sessions>` })
  assert.equal(
    normalize(json(87481), new Map()),
    normalize(json(1775), new Map())
  )
})

test('a placeholder inside a command session block is kept', async () => {
  const { normalize } = await import('./harness-pages.mjs')
  assert.equal(
    normalize(
      '<command_sessions>toolu_ABCDEFGH12 5</command_sessions>',
      new Map()
    ),
    '<command_sessions>id#1 session#1</command_sessions>'
  )
})

test('long numeric text with no command session block stays fast', async () => {
  const { normalize } = await import('./harness-pages.mjs')
  const start = Date.now()
  normalize('1 '.repeat(200000), new Map())
  // Linear code takes well under this; the old lookbehind took ~90 s.
  assert.ok(Date.now() - start < 10000)
})

test('real request shapes', () => {
  const dir = path.join(
    path.dirname(fileURLToPath(import.meta.url)),
    'fixtures',
    'harness-pages'
  )
  const load = (f) => JSON.parse(fs.readFileSync(path.join(dir, f), 'utf8'))
  for (const [file, harness, route] of [
    ['claude-first-request.json', 'claude', 'messages'],
    ['codex-first-request.json', 'codex', 'responses']
  ]) {
    const run = fakeRun({
      harness,
      scenarios: [
        {
          key: `${harness}/plain/first`,
          requests: [{ route, body: load(file) }]
        }
      ]
    })
    const found = pieces(
      run.scenarios.get(`${harness}/plain/first`).requests[0],
      run
    )
    assert.ok(
      found.some(
        (p) => p.kind === 'frame' && p.exact && p.where.startsWith('message[')
      ),
      `${file}: ${JSON.stringify(found)}`
    )
    const page = render(run).get(
      harness === 'claude' ? 'claude-code.md' : `${harness}.md`
    )
    assert.ok(page, `${file}: no page rendered`)
    assert.deepEqual(privacyProblems(page, run), [])
  }
})

// ------------------------------------------------------------ final review fixes

test('refuses a run with skipped sessions', async () => {
  const dir = writeRun(tmp(), {
    manifest: {
      planned: [
        {
          key: 'claude/plain/first',
          harness: 'claude',
          mode: 'plain',
          scenario: 'first'
        },
        {
          key: 'claude/plain/next',
          harness: 'claude',
          mode: 'plain',
          scenario: 'next'
        }
      ],
      outcomes: { 'claude/plain/first': 'ran', 'claude/plain/next': 'skipped' }
    }
  })
  await refuses(dir, 'claude/plain/next')
  const run = await loadRun(dir, { partial: true })
  assert.deepEqual(run.missing, ['claude/plain/next'])
})

test('a partial publish keeps pages it does not make', async () => {
  const out = path.join(tmp(), 'pages')
  fs.mkdirSync(out)
  fs.writeFileSync(path.join(out, 'codex.md'), 'kept')
  fs.writeFileSync(path.join(out, 'claude.md'), 'old')
  await publish(new Map([['claude.md', 'new']]), out)
  assert.equal(fs.readFileSync(path.join(out, 'codex.md'), 'utf8'), 'kept')
  assert.equal(fs.readFileSync(path.join(out, 'claude.md'), 'utf8'), 'new')
})

test('a privacy refusal names the section and the text', () => {
  const page = '# P\n\n## live\n\n| 1 | x /home/someone/project | y |\n'
  const [problem] = privacyProblems(page, fakeRun({ scenarios: [] }))
  assert.match(problem, /section "live"/)
  assert.match(problem, /\/home\/someone\/project/)
  const [key] = privacyProblems(
    '## first\n' + 'sk-abcdefghijklmnop',
    fakeRun({ scenarios: [] })
  )
  assert.match(key, /sk-abc…/)
  assert.ok(!key.includes('sk-abcdefghijklmnop'))
})

test('piece sizes are measured after placeholders', () => {
  const long = FRAME(
    'rule0123456789ab /tmp/neurostrata-smoke-AbCdEf/very/long/path/here'
  )
  const short = FRAME('rule111111111111 /tmp/x/y')
  const size = (system) => {
    const run = fakeRun({
      markers: [
        { kind: 'rule', value: 'rule0123456789ab' },
        { kind: 'rule', value: 'rule111111111111' }
      ],
      scenarios: [
        {
          key: 'claude/plain/first',
          requests: [{ body: anthropic('s', [user(system)]) }]
        }
      ]
    })
    return /frame in message\[0\] \((\d+) B/.exec(
      render(run).get('claude-code.md')
    )[1]
  }
  assert.equal(size(long), size(short))
})

test('a prefixed uuid becomes one placeholder', async () => {
  const { normalize } = await import('./harness-pages.mjs')
  assert.equal(
    normalize('thread_01234567-89ab-cdef-0123-456789abcdef done', new Map()),
    'thread_id#1 done'
  )
})

test('caching lines are readable', () => {
  const body = {
    model: 'm',
    system: [
      { type: 'text', text: 'a', cache_control: { type: 'ephemeral' } },
      { type: 'text', text: 'b', cache_control: { type: 'ephemeral' } }
    ],
    messages: [
      {
        role: 'user',
        content: [
          {
            type: 'text',
            text: 'Please start.',
            cache_control: { type: 'ephemeral' }
          }
        ]
      }
    ],
    tools: [{ name: 'Read' }]
  }
  const run = fakeRun({
    scenarios: [{ key: 'claude/plain/first', requests: [{ body }] }]
  })
  const caching = render(run)
    .get('claude-code.md')
    .split('## Caching')[1]
    .split('## Not seen')[0]
  assert.ok(!caching.includes('\\_'), caching)
  assert.match(
    caching,
    /first request 1: 3 breakpoints \(system ×2, message\[0\]\)/
  )
})

// ------------------------------------------------------------ panel round 1 fixes

test('refuses a session that ran with trouble', async () => {
  const dir = writeRun(tmp(), {
    manifest: { outcomes: { 'claude/plain/first': 'ran with trouble' } }
  })
  await refuses(dir, 'ran with trouble')
  const run = await loadRun(dir, { partial: true })
  assert.deepEqual(run.missing, ['claude/plain/first'])
})

test('partial pages name every reason', async () => {
  const dir = writeRun(tmp(), { manifest: { capture_incomplete: true } })
  const run = await loadRun(dir, { partial: true })
  assert.match(
    render(run).get('claude-code.md'),
    /Partial run[\s\S]*capture is incomplete/
  )
})

test('refuses a capture with lost lines', async () => {
  const dir = writeRun(tmp(), { manifest: { capture_lines: 5 } })
  await refuses(dir, 'capture has 2 lines, run.json says 5')
})

test('refuses a request whose stored record has no body', async () => {
  const dir = writeRun(tmp(), { requests: { claude: [{ kind: 'work' }] } })
  await refuses(dir, 'no body')
})

test('replay is judged per piece', () => {
  const frame = FRAME('rule0123456789ab')
  const msg = (cc) => ({
    role: 'user',
    content: [
      {
        type: 'text',
        text: frame,
        ...(cc ? { cache_control: { type: 'ephemeral' } } : {})
      }
    ]
  })
  const run = fakeRun({
    scenarios: [
      {
        key: 'claude/plain/first',
        requests: [
          { body: anthropic('s', [msg(true)]) },
          { body: anthropic('s', [msg(false), user('more')]) }
        ]
      }
    ]
  })
  const [a, b] = run.scenarios.get('claude/plain/first').requests
  assert.equal(pieces(b, run, a)[0].delivery, 'replay')
})

test('Codex developer messages count as instructions', () => {
  const body = {
    tools: [],
    input: [
      {
        type: 'message',
        role: 'developer',
        content: [{ type: 'input_text', text: 'aaaa' }]
      },
      {
        type: 'message',
        role: 'developer',
        content: [{ type: 'input_text', text: 'bbbb' }]
      },
      user('Please start.')
    ]
  }
  const run = fakeRun({
    harness: 'codex',
    scenarios: [
      { key: 'codex/plain/first', requests: [{ route: 'responses', body }] }
    ]
  })
  assert.match(
    render(run).get('codex.md'),
    /\| developer messages ×2, \d+ B \|/
  )
})

test('only the wait exchange is left out', () => {
  const wait = 'call_smoke5'
  const base = [user('Please start.')]
  const waitItems = [
    {
      type: 'function_call',
      call_id: wait,
      name: 'exec_command',
      arguments: '{}'
    },
    { type: 'function_call_output', call_id: wait, output: 'slept' }
  ]
  const body = (input) => ({
    instructions: 'i',
    tools: [{ name: 'exec' }],
    input
  })
  const run = fakeRun({
    harness: 'codex',
    scenarios: [
      {
        key: 'codex/plain/child',
        requests: [
          { route: 'responses', body: body(base) },
          { route: 'responses', body: body([...base, ...waitItems]) },
          {
            route: 'responses',
            body: body([...base, ...waitItems, user('more')])
          }
        ],
        calls: [
          {
            t: 'call',
            callId: wait,
            fromRequest: 0,
            neurostrata: false,
            driverWait: true
          }
        ]
      }
    ]
  })
  const page = render(run).get('codex.md')
  // Row 2 is the later request (one more message), not the wait answer.
  assert.match(
    page,
    /^\| 2 \| main \|[^\n]*\| message\[1\] \/ message\[1\] \|/m
  )
  assert.ok(!/^\| 3 \|/m.test(page))
})

test('a marker-less call result is a result', () => {
  const callId = 'call_smoke2'
  const body = anthropic('s', [
    user('Please start.'),
    {
      role: 'assistant',
      content: [{ type: 'tool_use', id: callId, name: 'x', input: {} }]
    },
    {
      role: 'user',
      content: [{ type: 'tool_result', tool_use_id: callId, content: '[]' }]
    }
  ])
  const run = fakeRun({
    scenarios: [
      {
        key: 'claude/plain/first',
        requests: [{ body }],
        calls: [{ t: 'call', callId, fromRequest: 0, neurostrata: true }]
      }
    ]
  })
  assert.equal(
    pieces(run.scenarios.get('claude/plain/first').requests[0], run)[0].kind,
    'result'
  )
})

test('publish recovers an interrupted swap and keeps unrelated folders', async () => {
  const parent = tmp()
  const out = path.join(parent, 'pages')
  // A crash left the old pages in the staging folder, with no output folder.
  fs.mkdirSync(out + '.harness-pages-old-999999')
  fs.writeFileSync(
    path.join(out + '.harness-pages-old-999999', 'hand.md'),
    'by hand'
  )
  fs.mkdirSync(out + '.old-backup')
  await publish(new Map([['claude.md', 'new']]), out + path.sep)
  assert.equal(fs.readFileSync(path.join(out, 'hand.md'), 'utf8'), 'by hand')
  assert.equal(fs.readFileSync(path.join(out, 'claude.md'), 'utf8'), 'new')
  assert.ok(fs.existsSync(out + '.old-backup'))
  assert.deepEqual(fs.readdirSync(parent).sort(), ['pages', 'pages.old-backup'])
})

// ------------------------------------------------------------ panel round 2 fixes

test('no page is named like an agent instruction file', () => {
  const run = fakeRun({ scenarios: [] })
  for (const name of render(run).keys())
    assert.ok(!/^(claude|agents)\.md$/i.test(name), name)
  assert.ok(render(run).has('claude-code.md'))
})

test('refuses a complete run without a capture count', async () => {
  const dir = writeRun(tmp())
  const run = JSON.parse(fs.readFileSync(path.join(dir, 'run.json'), 'utf8'))
  delete run.capture_lines
  fs.writeFileSync(path.join(dir, 'run.json'), JSON.stringify(run))
  await refuses(dir, 'capture line count')
})

test('refuses a null body; a partial run names a missing one', async () => {
  await refuses(
    writeRun(tmp(), { requests: { claude: [{ kind: 'work', body: null }] } }),
    'no body'
  )
  const dir = writeRun(tmp())
  fs.rmSync(path.join(dir, 'claude-requests.jsonl'))
  const run = await loadRun(dir, { partial: true })
  assert.ok(
    run.problems.some((p) => /no body/.test(p)),
    run.problems.join()
  )
})

test('a private name is found through markdown escaping', () => {
  const run = fakeRun({ scenarios: [], names: ['dev_user'] })
  assert.ok(privacyProblems('| dev\\_user |', run).length > 0)
})

test('Codex instructions in both places are both measured', () => {
  const body = {
    instructions: 'abc',
    tools: [],
    input: [
      { type: 'message', role: 'developer', content: 'extra' },
      user('Please start.')
    ]
  }
  const run = fakeRun({
    harness: 'codex',
    scenarios: [
      { key: 'codex/plain/first', requests: [{ route: 'responses', body }] }
    ]
  })
  assert.match(
    render(run).get('codex.md'),
    /\| instructions, \d+ B, and developer message, \d+ B \|/
  )
})

test('a loose marker replays whatever prose is around it', () => {
  const run = fakeRun({
    markers: [{ kind: 'fact', value: 'fact0123456789ab' }],
    scenarios: [
      {
        key: 'claude/plain/first',
        requests: [
          { body: anthropic('s', [user('one fact0123456789ab')]) },
          { body: anthropic('s', [user('two words fact0123456789ab')]) }
        ]
      }
    ]
  })
  const [a, b] = run.scenarios.get('claude/plain/first').requests
  assert.equal(pieces(b, run, a)[0].delivery, 'replay')
})

test('a session that ran in part is not called not run', async () => {
  const dir = writeRun(tmp(), {
    manifest: { outcomes: { 'claude/plain/first': 'ran with trouble' } }
  })
  const page = render(await loadRun(dir, { partial: true })).get(
    'claude-code.md'
  )
  assert.match(page, /Ran in part: first/)
  assert.ok(!/Not run: first/.test(page))
})

test('a lock left by a dead process stops publish and names the file', async () => {
  const out = path.join(tmp(), 'pages')
  fs.writeFileSync(out + '.lock', '999999')
  await assert.rejects(
    publish(new Map([['a.md', 'x']]), out, { waitMs: 200 }),
    (e) => /999999/.test(e.message) && e.message.includes(out + '.lock')
  )
  assert.ok(fs.existsSync(out + '.lock'))
})

test('refuses a served request without a body reference', async () => {
  const dir = writeRun(tmp(), {
    capture: [
      {
        t: 'request',
        id: 0,
        model: 'claude',
        scenario: 'claude/plain/first',
        session: 'main',
        route: 'messages',
        kind: 'work',
        headers: {},
        bytes: 1
      }
    ]
  })
  await refuses(dir, 'no body reference')
})

test('a session that ran in part shows its requests', async () => {
  const dir = writeRun(tmp(), {
    manifest: { outcomes: { 'claude/plain/first': 'ran with trouble' } }
  })
  const page = render(await loadRun(dir, { partial: true })).get(
    'claude-code.md'
  )
  const section = page.split('## first')[1].split('## Caching')[0]
  assert.match(section, /Ran in part/)
  assert.match(section, /^\| 1 \| main \|/m)
})

test('a private name before punctuation is found', () => {
  const run = fakeRun({ scenarios: [], names: ['dev_user'] })
  assert.ok(privacyProblems('Started with --skip dev\\_user.', run).length > 0)
})

test('a numbered backup beside the pages is kept', async () => {
  const out = path.join(tmp(), 'pages')
  fs.mkdirSync(out)
  fs.mkdirSync(out + '.old-2026')
  await publish(new Map([['a.md', 'x']]), out)
  assert.ok(fs.existsSync(out + '.old-2026'))
})

// ------------------------------------------------------------ panel round 4 fixes

test('an empty lock file is named as having no pid', async () => {
  const out = path.join(tmp(), 'pages')
  fs.writeFileSync(out + '.lock', '')
  await assert.rejects(
    publish(new Map([['a.md', 'x']]), out, { waitMs: 200 }),
    /no pid/
  )
})

test('refuses a ran session with no usable request', async () => {
  const dir = writeRun(tmp(), {
    capture: [
      {
        t: 'event',
        model: 'claude',
        scenario: 'claude/plain/first',
        session: 'main',
        name: 'prompt',
        how: 'requested'
      }
    ]
  })
  await refuses(dir, 'no request reached the model')
})

test('refuses two requests that point at one body', async () => {
  const r = (id) => ({
    t: 'request',
    id,
    model: 'claude',
    scenario: 'claude/plain/first',
    session: 'main',
    route: 'messages',
    kind: 'work',
    headers: {},
    bytes: 1,
    line: 0
  })
  await refuses(writeRun(tmp(), { capture: [r(0), r(1)] }), 'same body')
})

test('a hyphenated private name before punctuation is found', () => {
  const run = fakeRun({ scenarios: [], names: ['dev-user'] })
  assert.ok(privacyProblems('see dev-user.', run).length > 0)
})

test('a failed cleanup after the swap still publishes', async () => {
  const out = path.join(tmp(), 'pages')
  fs.mkdirSync(out)
  fs.writeFileSync(path.join(out, 'a.md'), 'old')
  const removeOld = () => {
    throw new Error('busy')
  }
  await publish(new Map([['a.md', 'new']]), out, { removeOld })
  assert.equal(fs.readFileSync(path.join(out, 'a.md'), 'utf8'), 'new')
})

// ------------------------------------------------------------ panel round 5 fixes

test('a request that is not served does not count for its session', async () => {
  const dir = writeRun(tmp(), {
    capture: [
      {
        t: 'request',
        id: 0,
        model: 'claude',
        scenario: 'claude/plain/first',
        session: 'main',
        route: 'messages',
        kind: 'count_tokens',
        headers: {},
        bytes: 10,
        line: 0
      }
    ],
    requests: { claude: [{ kind: 'count_tokens', body: { messages: [] } }] }
  })
  await refuses(dir, 'no request reached the model')
})

test('refuses a run with no session plan', async () => {
  await refuses(
    writeRun(tmp(), { manifest: { planned: undefined } }),
    'no session plan'
  )
  await refuses(
    writeRun(tmp(), { manifest: { planned: [] } }),
    'no session plan'
  )
})

test('refuses an outcome or harness the plan does not cover', async () => {
  await refuses(
    writeRun(tmp(), {
      manifest: {
        outcomes: { 'claude/plain/first': 'ran', 'claude/plain/other': 'ran' }
      }
    }),
    'not in the plan'
  )
  await refuses(
    writeRun(tmp(), {
      manifest: {
        harnesses: [
          { name: 'claude', package: 'p', version: '1', mode: 'plain' },
          { name: 'codex', package: 'p', version: '1', mode: 'plain' }
        ]
      }
    }),
    'no planned session'
  )
})

test('a private name joined to other words is found', () => {
  const run = fakeRun({ scenarios: [], names: ['dev-user', 'j.smith'] })
  for (const text of [
    'dev-user.local',
    'x.dev-user',
    '--dev-user',
    'mcp__dev-user__read',
    'j.smith-laptop'
  ])
    assert.ok(privacyProblems(text, run).length > 0, text)
  assert.deepEqual(privacyProblems('dev-users.local j.smiths', run), [])
})

test('a failed lock removal after the swap still publishes', async () => {
  const out = path.join(tmp(), 'pages')
  let tried = false
  const removeLock = () => {
    tried = true
    throw new Error('denied')
  }
  await publish(new Map([['a.md', 'new']]), out, { removeLock })
  assert.ok(tried)
  assert.equal(fs.readFileSync(path.join(out, 'a.md'), 'utf8'), 'new')
})

// ------------------------------------------------------------ panel round 6 fixes

test('refuses a planned harness with no harness entry', async () => {
  const two = {
    planned: [
      {
        key: 'claude/plain/first',
        harness: 'claude',
        mode: 'plain',
        scenario: 'first'
      },
      {
        key: 'codex/plain/first',
        harness: 'codex',
        mode: 'plain',
        scenario: 'first'
      }
    ],
    outcomes: { 'claude/plain/first': 'ran', 'codex/plain/first': 'skipped' }
  }
  await refuses(writeRun(tmp(), { manifest: two }), 'no harness entry', {
    partial: true
  })
  await refuses(
    writeRun(tmp(), { manifest: { harnesses: [] } }),
    'no harness entry',
    { partial: true }
  )
})

test('a body written in the capture itself is not used', async () => {
  const dir = writeRun(tmp(), {
    capture: [
      {
        t: 'request',
        id: 0,
        model: 'claude',
        scenario: 'claude/plain/first',
        session: 'main',
        route: 'messages',
        headers: {},
        bytes: 1,
        body: {}
      }
    ]
  })
  await refuses(dir, 'kind')
})

test('a private name that starts or ends with a separator is found', () => {
  const run = fakeRun({ scenarios: [], names: ['_dev', 'dev_'] })
  assert.ok(privacyProblems('mcp___dev__read', run).length > 0)
  assert.ok(privacyProblems('x.dev_.y', run).length > 0)
})

test('a long token full of separators is checked quickly', () => {
  const run = fakeRun({ scenarios: [], names: ['dev-user'] })
  const started = Date.now()
  assert.ok(privacyProblems('a-'.repeat(2000) + 'dev-user', run).length > 0)
  assert.ok(Date.now() - started < 2000)
})

// ------------------------------------------------------------ panel round 7 fixes

test('an inline body never stands in for a missing stored body', async () => {
  const line = {
    t: 'request',
    id: 0,
    model: 'claude',
    scenario: 'claude/plain/first',
    session: 'main',
    route: 'messages',
    kind: 'work',
    headers: {},
    bytes: 1,
    line: 0,
    body: { tools: [{ name: 'X' }] }
  }
  const dir = writeRun(tmp(), {
    capture: [line],
    requests: { claude: [{ kind: 'work' }] }
  })
  const run = await loadRun(dir, { partial: true })
  const [r] = run.scenarios.get('claude/plain/first').requests
  assert.equal(r.body, undefined)
  assert.ok(run.problems.some((p) => p.includes('has no body in')))
})

test('a long private name joined to other words is found', () => {
  const names = [
    'dev--us--east--qa--01',
    'my-big-pre-upstream-test-wt-168-round-6'
  ]
  const run = fakeRun({ scenarios: [], names })
  for (const n of names)
    assert.ok(privacyProblems(`mcp__${n}__read`, run).length > 0, n)
})

test('refuses a capture record of an unknown type', async () => {
  const dir = writeRun(tmp(), {
    capture: [
      {
        t: 'request',
        id: 0,
        model: 'claude',
        scenario: 'claude/plain/first',
        session: 'main',
        route: 'messages',
        kind: 'work',
        headers: {},
        bytes: 10,
        line: 0
      },
      { t: 'evnt', model: 'claude', name: 'prompt' }
    ]
  })
  await refuses(dir, 'unknown type', { partial: true })
})

// ------------------------------------------------------------ panel round 8 fixes

test('refuses a run without usable private-name data', async () => {
  for (const manifest of [
    { private_names_sha256: undefined },
    { private_names_sha256: [] },
    { private_names_sha256: ['zz'] },
    { private_name_lengths: undefined },
    { private_name_lengths: [0] }
  ])
    await refuses(writeRun(tmp(), { manifest }), 'private-name', {
      partial: true
    })
})

test('refuses a stored body whose kind differs from the capture', async () => {
  const dir = writeRun(tmp(), {
    requests: { claude: [{ kind: 'summary', body: { messages: [] } }] }
  })
  await refuses(dir, 'stored as summary', { partial: true })
})

test('refuses capture records that belong to no planned session', async () => {
  const req = {
    t: 'request',
    id: 0,
    model: 'claude',
    scenario: 'claude/plain/first',
    session: 'main',
    route: 'messages',
    kind: 'work',
    headers: {},
    bytes: 10,
    line: 0
  }
  await refuses(
    writeRun(tmp(), {
      capture: [
        req,
        {
          t: 'event',
          model: 'claude',
          scenario: 'claude/plain/frist',
          name: 'prompt'
        }
      ]
    }),
    'no planned session',
    { partial: true }
  )
  await refuses(
    writeRun(tmp(), {
      capture: [{ t: 'call', model: 'other', callId: 'c1', name: 'Read' }, req]
    }),
    'no planned session',
    { partial: true }
  )
})

test('a long token of many different pieces is checked quickly', () => {
  const run = fakeRun({
    scenarios: [],
    names: ['dev-user', 'some-long-folder-name-x']
  })
  const token = Array.from({ length: 50000 }, (_, i) => String(i % 10)).join(
    '-'
  )
  const started = Date.now()
  assert.deepEqual(privacyProblems(token, run), [])
  assert.ok(Date.now() - started < 2000)
})

// ------------------------------------------------------------ review of b57e318c

test('paths after a URL host, a > or a ~ and common key shapes are refused', () => {
  const run = fakeRun({ scenarios: [] })
  for (const text of [
    'see https://h/Users/shared/x',
    'out >/Users/shared/x',
    'at ~/secrets/key',
    `token github_pat_${'A1'.repeat(10)}`,
    'id AKIAABCDEFGHIJKLMNOP'
  ])
    assert.ok(privacyProblems(text, run).length > 0, text)
})

test('a spawn event with a child id does not change attribution', () => {
  const run = fakeRun({
    scenarios: [
      {
        key: 'claude/plain/child',
        requests: [
          { body: anthropic('s', [user('Please start.')]) },
          {
            body: {
              ...anthropic('s', [user('Look.')]),
              metadata: { user_id: 'child-77' }
            }
          }
        ],
        events: [
          {
            name: 'subagent-spawn',
            how: 'observed',
            session: 'main',
            data: { childId: 'child-77' }
          }
        ]
      }
    ]
  })
  const reqs = run.scenarios.get('claude/plain/child').requests
  assert.equal(attribution(reqs[1], run), 'unknown')
})

test('requests refused at the capture limit make the run partial', async () => {
  const dir = writeRun(tmp(), {
    capture: [
      {
        t: 'request',
        id: 0,
        model: 'claude',
        scenario: 'claude/plain/first',
        session: 'main',
        route: 'messages',
        kind: 'work',
        headers: {},
        bytes: 10,
        line: 0
      },
      {
        t: 'request',
        id: 1,
        model: 'claude',
        scenario: 'claude/plain/first',
        session: 'main',
        route: 'messages',
        kind: REFUSED_KIND,
        headers: {},
        bytes: 10
      }
    ]
  })
  await refuses(dir, 'refused at the capture limit')
  const run = await loadRun(dir, { partial: true })
  assert.match(
    render(run).get('claude-code.md'),
    /Partial run[\s\S]*refused at the capture limit/
  )
})

test('a page names the checks that failed for its harness', () => {
  const run = fakeRun({
    scenarios: [
      {
        key: 'claude/plain/first',
        requests: [{ body: anthropic('s', [user('Please start.')]) }]
      }
    ]
  })
  run.manifest.failed_checks = ['claude rules', 'codex mid-rule']
  const page = render(run).get('claude-code.md')
  assert.match(page, /Checks that failed for this harness in this run: rules\./)
  assert.doesNotMatch(page, /mid-rule/)
  run.manifest.failed_checks = []
  assert.match(
    render(run).get('claude-code.md'),
    /No check for this harness failed in this run\./
  )
  delete run.manifest.failed_checks
  assert.doesNotMatch(
    render(run).get('claude-code.md'),
    /Checks that failed|No check for/
  )
})

test("a harness's own reminder in a call result is not counted", () => {
  const result = (extra) => ({
    role: 'user',
    content: [
      {
        type: 'tool_result',
        tool_use_id: 'c1',
        content: [{ type: 'text', text: '{"count":2}' }, ...extra]
      }
    ]
  })
  const reminder = (text) => ({
    type: 'text',
    text: `<system-reminder>\n${text}\n</system-reminder>`
  })
  const sizeWith = (extra) => {
    const run = fakeRun({
      scenarios: [
        {
          key: 'claude/plain/live',
          requests: [{ body: anthropic('s', [result(extra)]) }],
          calls: [{ callId: 'c1', neurostrata: true }]
        }
      ]
    })
    const r = run.scenarios.get('claude/plain/live').requests[0]
    return pieces(r, run).find(
      (p) => p.where === 'result:c1' && p.delivery === 'call result'
    ).bytes
  }
  assert.equal(sizeWith([reminder('a long list of tools')]), sizeWith([]))
  assert.equal(sizeWith([reminder('1 token left')]), sizeWith([]))
})

test('a NeuroStrata frame inside a harness reminder is still a piece', () => {
  const run = fakeRun({
    scenarios: [
      {
        key: 'claude/plain/live',
        requests: [
          {
            body: anthropic('s', [
              {
                role: 'user',
                content: [
                  {
                    type: 'tool_result',
                    tool_use_id: 'c1',
                    content: [
                      { type: 'text', text: '{"count":2}' },
                      {
                        type: 'text',
                        text: `<system-reminder>\n${FRAME('keep it')}\n</system-reminder>`
                      }
                    ]
                  }
                ]
              }
            ])
          }
        ],
        calls: [{ callId: 'c1', neurostrata: true }]
      }
    ]
  })
  const r = run.scenarios.get('claude/plain/live').requests[0]
  assert.ok(
    pieces(r, run).some((p) => p.kind === 'frame' && p.where === 'result:c1')
  )
})

const reminderRun = (reminder, markers = []) => {
  const run = fakeRun({
    markers,
    scenarios: [
      {
        key: 'claude/plain/live',
        requests: [
          {
            body: anthropic('s', [
              {
                role: 'user',
                content: [
                  {
                    type: 'tool_result',
                    tool_use_id: 'c1',
                    content: [
                      { type: 'text', text: '{"count":2}' },
                      { type: 'text', text: reminder }
                    ]
                  }
                ]
              }
            ])
          }
        ],
        calls: [{ callId: 'c1', neurostrata: true }]
      }
    ]
  })
  return pieces(run.scenarios.get('claude/plain/live').requests[0], run)
}

test('a handoff inside a harness reminder is measured without its tags', () => {
  const handoff = '[NeuroStrata Handoffs] t-1: note'
  const [inReminder] = reminderRun(
    `<system-reminder>\n${handoff}\n</system-reminder>`
  ).filter((p) => p.kind === 'handoff')
  const plain = fakeRun({
    scenarios: [
      {
        key: 'claude/plain/x',
        requests: [{ body: anthropic('s', [user(handoff)]) }]
      }
    ]
  })
  const [bare] = pieces(
    plain.scenarios.get('claude/plain/x').requests[0],
    plain
  ).filter((p) => p.kind === 'handoff')
  assert.equal(inReminder.bytes, bare.bytes)
})

test('a loose marker inside a harness reminder is not a piece', () => {
  const found = reminderRun(
    '<system-reminder>\nrule0123456789ab and 1 token left\n</system-reminder>',
    [{ kind: 'rule', value: 'rule0123456789ab' }]
  )
  assert.deepEqual(
    found.filter((p) => p.delivery !== 'call result').map((p) => p.kind),
    []
  )
})

test('a handoff ends at a closing reminder tag', () => {
  const handoff = '[NeuroStrata Handoffs] t-1: note'
  const sizeOf = (text) => {
    const run = fakeRun({
      scenarios: [
        {
          key: 'claude/plain/x',
          requests: [{ body: anthropic('s', [user(text)]) }]
        }
      ]
    })
    return pieces(run.scenarios.get('claude/plain/x').requests[0], run)
      .filter((p) => p.kind === 'handoff')
      .map((p) => p.bytes)
  }
  const bare = sizeOf(handoff)
  assert.deepEqual(
    sizeOf(`<system-reminder>\n${handoff}\n</system-reminder>`),
    bare
  )
  assert.deepEqual(
    sizeOf(
      `<system-reminder>\n${handoff}\n</system-reminder>\n<system-reminder>\n1 token left\n</system-reminder>`
    ),
    bare
  )
})

// ------------------------------------------------------------ full review of e6d97dfd7

test('a handoff has one size whether a blank line, a closing tag or the end follows it', () => {
  const handoff = '[NeuroStrata Handoffs] t-1: note'
  const sizeOf = (text) => {
    const run = fakeRun({
      scenarios: [
        {
          key: 'claude/plain/x',
          requests: [{ body: anthropic('s', [user(text)]) }]
        }
      ]
    })
    return pieces(run.scenarios.get('claude/plain/x').requests[0], run)
      .filter((p) => p.kind === 'handoff')
      .map((p) => p.bytes)
  }
  const bare = sizeOf(handoff)
  assert.deepEqual(sizeOf(`${handoff}\n\nNext part.`), bare)
  assert.deepEqual(
    sizeOf(`<system-reminder>\n${handoff}\n</system-reminder>`),
    bare
  )
})

test('a key shape right after an underscore is refused', () => {
  const run = fakeRun({ scenarios: [] })
  for (const text of [
    `mcp__ghp_${'A1'.repeat(10)}__read`,
    `x_sk-${'a1'.repeat(6)}`,
    `x_github_pat_${'A1'.repeat(10)}`,
    'x_AKIAABCDEFGHIJKLMNOP_y',
    `mcp__${'ab'.repeat(16)}__read`
  ])
    assert.ok(privacyProblems(text, run).length > 0, text)
})

// ------------------------------------------------------------ review of a160c120

test('a public URL is not a path; a home folder after a URL host is', () => {
  const run = fakeRun({ scenarios: [] })
  for (const text of [
    'See https://github.com/Cognilogical/NeuroStrata for it',
    'see https://api.github.com/users/octocat'
  ])
    assert.deepEqual(privacyProblems(text, run), [], text)
  for (const text of [
    'see https://h/Users/shared/x',
    'see https://h/home/someone/x',
    'see file:///Users/shared/x',
    'see file:///home/someone/x',
    'see file:///tmp/work/x',
    'see https://localhost:8080/tmp/work',
    'see http://127.0.0.1/var/log/app',
    'see http://[::1]:8080/tmp/work',
    'see http://LocalHost:3000/var/log/app',
    'foo)/Users/secret/path',
    `token gho_${'Zz'.repeat(18)}`,
    `token ghu_${'Zz'.repeat(18)}`,
    `token ghs_${'Zz'.repeat(18)}`,
    `token ghr_${'Zz'.repeat(18)}`
  ])
    assert.ok(privacyProblems(text, run).length > 0, text)
})

test('a page reads failed checks by the check prefix run.json records', () => {
  const run = fakeRun({
    harness: 'opencode',
    scenarios: [
      {
        key: 'opencode/code/first',
        requests: [
          {
            route: 'chat',
            body: { messages: [{ role: 'user', content: 'Please start.' }] }
          }
        ]
      }
    ]
  })
  const h = run.manifest.harnesses.find((x) => x.name === 'opencode')
  h.mode = 'code'
  h.checks = 'oc-code'
  run.manifest.failed_checks = ['oc-code rules', 'opencode-code mid-rule']
  const page = [...render(run).values()].join('\n')
  assert.match(page, /Checks that failed for this harness in this run: rules\./)
  assert.doesNotMatch(page, /mid-rule/)
})

test('a page says what the run did not test, and counts model lists apart', async () => {
  const dir = writeRun(tmp(), {
    manifest: {
      harnesses: [
        {
          name: 'claude',
          package: 'p',
          version: '1',
          mode: 'plain',
          not_tested: ['the plugin file in the project folder'],
          skipped_prompts: '--approve trusts the project folder'
        }
      ]
    },
    capture: ['work', 'models'].map((kind, id) => ({
      t: 'request',
      id,
      model: 'claude',
      scenario: 'claude/plain/first',
      session: 'main',
      route: kind === 'work' ? 'messages' : 'other',
      kind,
      ...(kind === 'work' ? { line: 0 } : {})
    }))
  })
  const { loadRun, render } = await import('./harness-pages.mjs')
  const page = render(await loadRun(dir)).get('claude-code.md')
  assert.match(
    page,
    /^Not tested in this run: the plugin file in the project folder\.$/m
  )
  assert.match(
    page,
    /^Run with --skip-trust-prompts, .*: --approve trusts the project folder\.$/m
  )
  assert.match(page, /^- models: 1$/m)
  assert.doesNotMatch(page, /Partial run/)
})

test('a request between two prompts is read and labelled', async () => {
  const dir = tmp()
  const body = {
    messages: [user('Please start.'), { role: 'tool', content: 'x' }],
    tools: [{ name: 'read' }]
  }
  const request = {
    t: 'request',
    id: 1,
    model: 'pi',
    scenario: 'pi/plain/first'
  }
  writeRun(dir, {
    manifest: {
      harnesses: [{ name: 'pi', package: 'p', version: '1', mode: 'plain' }],
      planned: [
        {
          key: 'pi/plain/first',
          harness: 'pi',
          mode: 'plain',
          scenario: 'first'
        }
      ],
      outcomes: { 'pi/plain/first': 'ran' }
    },
    capture: [
      { ...request, session: 'main', route: 'chat', kind: 'step', line: 0 }
    ],
    requests: { pi: [{ kind: 'step', body }] }
  })
  const { loadRun, render } = await import('./harness-pages.mjs')
  const run = await loadRun(dir)
  assert.match(
    render(run).get('pi.md'),
    /\| 1 \| main \| chat \(chat, step\) \|/
  )
})
