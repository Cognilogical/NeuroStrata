import { describe, it } from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import {
  handleHookEvent,
  initialize,
  getTrackingState,
  resetClientForTesting,
  cachedTaskInjection,
  pendingRecallBlocks
} from './dist/index.js'

function resetModuleState() {
  resetClientForTesting()
  cachedTaskInjection.clear()
  pendingRecallBlocks.length = 0
}

function createGuardMockServer() {
  return new Promise((resolve) => {
    const server = http.createServer((req, res) => {
      if (req.method !== 'POST') {
        res.writeHead(405)
        res.end()
        return
      }
      let body = ''
      req.on('data', (chunk) => {
        body += chunk
      })
      req.on('end', () => {
        try {
          const payload = JSON.parse(body)
          const id = payload.id ?? 0
          const reply = (result, error = null) => {
            res.writeHead(200, { 'Content-Type': 'application/json' })
            res.end(
              JSON.stringify({
                jsonrpc: '2.0',
                id,
                ...(error ? { error } : { result })
              })
            )
          }
          if (payload.method === 'tools/list') {
            reply({
              tools: [
                { name: 'neurostrata_guard_validate' },
                { name: 'neurostrata_task_create' },
                { name: 'neurostrata_task_list' },
                { name: 'neurostrata_memories_for_file' }
              ]
            })
            return
          }
          if (payload.method !== 'tools/call') {
            reply(null, { code: -32601, message: 'Unknown method' })
            return
          }
          const name = payload.params?.name
          const text =
            name === 'neurostrata_task_list'
              ? JSON.stringify({ tasks: [] })
              : name === 'neurostrata_guard_validate'
                ? JSON.stringify({
                    verdict: { bucket: 'Pass' },
                    rule_ids_triggered: []
                  })
                : name === 'neurostrata_memories_for_file'
                  ? JSON.stringify({ memories: [] })
                  : JSON.stringify({})
          reply({ content: [{ type: 'text', text }] })
        } catch {
          res.writeHead(400)
          res.end()
        }
      })
    })
    server.listen(0, '127.0.0.1', () => {
      const addr = server.address()
      resolve({ server, url: `http://127.0.0.1:${addr.port}/mcp` })
    })
  })
}

describe('shell exemption checks', () => {
  for (const strictMode of [true, false]) {
    it(`Breath counter: read-only ls stays put, rm bumps it (strictMode ${strictMode})`, async () => {
      const { server, url } = await createGuardMockServer()
      try {
        resetClientForTesting()
        await initialize({
          config: {
            namespace: 'guard-breath-ns',
            endpoint: url,
            bearerToken: 'tok',
            strictMode,
            requestTimeoutMs: 2000
          },
          tool: { hook: async () => {} },
          hooks: {}
        })
        const bash = (command) =>
          handleHookEvent({
            hook_event_name: 'PreToolUse',
            tool_name: 'Bash',
            tool_input: { command }
          })
        const before = getTrackingState().mutationsSinceNote
        await bash('ls -la')
        assert.equal(getTrackingState().mutationsSinceNote, before)
        await bash('rm x')
        assert.equal(getTrackingState().mutationsSinceNote, before + 1)
      } finally {
        server.close()
        resetModuleState()
      }
    })
  }

  it('denies every find action in the predicate itself', async () => {
    // The -f token denylist masks -fls and -fprint* in every whole-command
    // verdict, so only a direct test of the predicate pins them.
    const { isFindDeniedArg } = await import('./dist/index.js')
    for (const arg of [
      '-exec',
      '-execdir',
      '-ok',
      '-okdir',
      '-delete',
      '-fls',
      '-fprint',
      '-fprint0',
      '-fprintf'
    ])
      assert.equal(isFindDeniedArg(arg), true, `${arg} must be denied`)
    for (const arg of ['-name', '-type', '-print', '-print0', '-printf', '-ls'])
      assert.equal(isFindDeniedArg(arg), false, `${arg} must be allowed`)
  })

  it('odd whitespace is JS \\s plus U+0085, minus the shell blanks', async () => {
    // Rust char::is_whitespace adds U+0085 to \s and lacks U+FEFF; the
    // kernel test checks the same set against Rust's side. `git status`
    // takes any other character in an argument, so odd whitespace alone
    // decides the verdict; chain, redirect and substitution characters and
    // LF are skipped because they refuse or split on their own.
    const f = (await import('./dist/index.js')).isZeroActionExemptShellPayload
    for (let cp = 0; cp <= 0xffff; cp++) {
      if (cp >= 0xd800 && cp <= 0xdfff) continue
      const ch = String.fromCharCode(cp)
      if (';|&<>`\n'.includes(ch)) continue
      const union = /\s/.test(ch) || ch === '\u0085'
      const blank = ch === ' ' || ch === '\t'
      assert.equal(
        f('bash', `git status x${ch}y`),
        !(union && !blank),
        `U+${cp.toString(16)}`
      )
    }
  })

  it('stays linear on long blank and env-prefix runs', async () => {
    const mod = await import('./dist/index.js')
    const f = mod.isZeroActionExemptShellPayload
    const cases = [
      ['ls' + ' '.repeat(200_000) + 'a', true],
      ['A=1 '.repeat(50_000) + 'ls', false],
      ['git ' + '-P '.repeat(50_000) + 'status', true]
    ]
    for (const [cmd, expected] of cases) {
      const started = performance.now()
      assert.equal(f('bash', cmd), expected)
      const elapsed = performance.now() - started
      // Quadratic scans took seconds here; linear ones take milliseconds.
      assert.ok(elapsed < 1000, `took ${elapsed.toFixed(0)} ms`)
    }
  })
})
