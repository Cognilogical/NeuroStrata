import {
  hookRunnerHost,
  trackedRules
} from '../../tests/fixtures/golden-rules-daemon.mjs'
import { adapterRulesTests } from '../../tests/fixtures/adapter-rules-tests.mjs'
import test, { describe } from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import { spawn } from 'node:child_process'
import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  rmSync,
  writeFileSync
} from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

const HERE = dirname(fileURLToPath(import.meta.url))

function startMockDaemon(handler) {
  const calls = []
  const server = http.createServer(async (req, res) => {
    let body = ''
    for await (const chunk of req) body += chunk
    let rpc = null
    try {
      rpc = JSON.parse(body)
    } catch {
      rpc = null
    }
    if (rpc) calls.push(rpc)
    res.setHeader('Content-Type', 'application/json')
    res.end(
      JSON.stringify({
        jsonrpc: '2.0',
        id: rpc ? rpc.id : 1,
        result: handler(rpc, calls)
      })
    )
  })
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      resolve({
        calls,
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        close: () => new Promise((r) => server.close(r))
      })
    })
  })
}

function textRpc(payload) {
  return { content: [{ type: 'text', text: JSON.stringify(payload) }] }
}

/** `handler` with a daemon that has this Golden Rule. */
function servingRule(id, text, handler) {
  const rules = trackedRules([{ id, text }])
  return (rpc, calls) =>
    rpc?.params?.arguments?.trigger === 'golden_rules'
      ? textRpc(rules.answer(rpc.params.arguments))
      : handler(rpc, calls)
}

function runRunner(event, { endpoint, projectDir, hookEvent, hookEventArg }) {
  return new Promise((resolve, reject) => {
    const runnerDir = join(projectDir, '.NeuroStrata', 'plugins', 'kiro')
    mkdirSync(join(runnerDir, 'dist'), { recursive: true })
    copyFileSync(
      join(HERE, 'dist', 'index.js'),
      join(runnerDir, 'dist', 'index.js')
    )
    copyFileSync(join(HERE, 'cli-hook.mjs'), join(runnerDir, 'cli-hook.mjs'))
    writeFileSync(
      join(runnerDir, 'package.json'),
      JSON.stringify({ type: 'module' })
    )
    writeFileSync(
      join(runnerDir, 'neurostrata.json'),
      JSON.stringify({ id: 'neurostrata-kiro', namespace: 'TestNS' })
    )
    const fetchShim = join(runnerDir, 'fetch-shim.mjs')
    writeFileSync(
      fetchShim,
      'const realFetch = globalThis.fetch.bind(globalThis);\n' +
        `globalThis.fetch = (_url, opts) => realFetch(${JSON.stringify(endpoint)}, opts);\n`
    )
    const args = [
      '--import',
      pathToFileURL(fetchShim).href,
      join(runnerDir, 'cli-hook.mjs')
    ]
    if (hookEventArg) args.push('--event', hookEventArg)
    const child = spawn(process.execPath, args, {
      cwd: projectDir,
      env: {
        ...process.env,
        NEUROSTRATA_NAMESPACE: 'TestNS',
        ...(hookEvent ? { NEUROSTRATA_HOOK_EVENT: hookEvent } : {})
      },
      stdio: ['pipe', 'pipe', 'pipe']
    })
    let stdout = ''
    let stderr = ''
    child.stdout.on('data', (d) => (stdout += d))
    child.stderr.on('data', (d) => (stderr += d))
    child.on('error', reject)
    child.on('close', (code) => resolve({ code, stderr, stdout }))
    child.stdin.end(JSON.stringify(event))
  })
}

describe('@neurostrata/kiro-plugin cli-hook contract', () => {
  test('preToolUse exits 2 with stderr reason on unguarded execute_bash', async () => {
    const daemon = await startMockDaemon((rpc) => {
      if (rpc?.params?.name === 'neurostrata_guard_validate') {
        return textRpc({
          verdict: {
            bucket: 'DeterministicReject',
            reasons: ['Claim a task first'],
            constraints: []
          }
        })
      }
      return textRpc({})
    })
    const dir = mkdtempSync(join(tmpdir(), 'ns-kiro-'))
    try {
      const res = await runRunner(
        {
          session_id: 'kiro-1',
          cwd: dir,
          tool_name: 'execute_bash',
          tool_input: { command: 'rm -rf ./tmp' }
        },
        { endpoint: daemon.endpoint, projectDir: dir, hookEvent: 'preToolUse' }
      )
      assert.equal(res.code, 2)
      assert.match(res.stderr, /Claim a task first/)
      const guard = daemon.calls.find(
        (c) => c?.params?.name === 'neurostrata_guard_validate'
      )
      assert.equal(guard.params.arguments.action_type, 'bash')
      assert.equal(guard.params.arguments.is_mutating, true)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('preToolUse classifies read-only execute_bash as non-mutating and allows with exit 0', async () => {
    const daemon = await startMockDaemon((rpc) => {
      if (rpc?.params?.name === 'neurostrata_guard_validate') {
        return textRpc({
          verdict: {
            bucket: 'DeterministicAllow',
            reasons: [],
            constraints: []
          }
        })
      }
      return textRpc({})
    })
    const dir = mkdtempSync(join(tmpdir(), 'ns-kiro-'))
    try {
      const res = await runRunner(
        {
          session_id: 'kiro-2',
          cwd: dir,
          tool_name: 'execute_bash',
          tool_input: { command: 'git status' }
        },
        { endpoint: daemon.endpoint, projectDir: dir, hookEvent: 'preToolUse' }
      )
      assert.equal(res.code, 0)
      const guard = daemon.calls.find(
        (c) => c?.params?.name === 'neurostrata_guard_validate'
      )
      assert.equal(guard.params.arguments.is_mutating, false)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('agentSpawn emits Golden Rules on stdout', async () => {
    const daemon = await startMockDaemon(
      servingRule('k1', 'Kiro Golden Rule', () => textRpc({ ok: true }))
    )
    const dir = mkdtempSync(join(tmpdir(), 'ns-kiro-'))
    try {
      mkdirSync(join(dir, '.NeuroStrata'), { recursive: true })
      writeFileSync(
        join(dir, '.NeuroStrata', 'active_session.json'),
        JSON.stringify({
          namespace: 'TestNS',
          golden_rules: ['[rule] k1: Kiro Golden Rule']
        })
      )
      const res = await runRunner(
        { session_id: 'kiro-3', cwd: dir },
        { endpoint: daemon.endpoint, projectDir: dir, hookEvent: 'agentSpawn' }
      )
      assert.equal(res.code, 0)
      assert.match(res.stdout, /Kiro Golden Rule/)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('eventName prefers --event CLI arg over NEUROSTRATA_HOOK_EVENT env', async () => {
    const daemon = await startMockDaemon(
      servingRule('k1', 'CLI arg wins', () => textRpc({ ok: true }))
    )
    const dir = mkdtempSync(join(tmpdir(), 'ns-kiro-'))
    try {
      mkdirSync(join(dir, '.NeuroStrata'), { recursive: true })
      writeFileSync(
        join(dir, '.NeuroStrata', 'active_session.json'),
        JSON.stringify({
          namespace: 'TestNS',
          golden_rules: ['[rule] k1: CLI arg wins']
        })
      )
      const res = await runRunner(
        { session_id: 'kiro-4', cwd: dir },
        {
          endpoint: daemon.endpoint,
          projectDir: dir,
          hookEvent: 'stop',
          hookEventArg: 'agentSpawn'
        }
      )
      assert.equal(res.code, 0)
      assert.match(res.stdout, /CLI arg wins/)
      assert.doesNotMatch(res.stdout, /"decision":"block"/)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('preToolUse returns JSON hookSpecificOutput.updatedInput for mcp__neurostrata__neurostrata_task_claim', async () => {
    const daemon = await startMockDaemon(() => textRpc({}))
    const dir = mkdtempSync(join(tmpdir(), 'ns-kiro-'))
    try {
      const res = await runRunner(
        {
          session_id: 'kiro-claim-1',
          cwd: dir,
          tool_name: 'mcp__neurostrata__neurostrata_task_claim',
          tool_input: { namespace: 'TestNS', id: 'ns-123' }
        },
        { endpoint: daemon.endpoint, projectDir: dir, hookEvent: 'preToolUse' }
      )
      assert.equal(res.code, 0)
      const out = JSON.parse(res.stdout.trim())
      assert.equal(out.hookSpecificOutput?.permissionDecision, 'allow')
      assert.equal(
        out.hookSpecificOutput?.updatedInput?.session_id,
        'kiro-claim-1'
      )
      assert.equal(
        typeof out.hookSpecificOutput?.updatedInput?.worktree,
        'string'
      )
      assert.equal(out.hookSpecificOutput?.hookEventName, undefined)
      assert.equal(out.hookSpecificOutput?.additionalContext, undefined)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('preToolUse routes execute_pwsh to guard and blocks with exit 2 on deny', async () => {
    const daemon = await startMockDaemon((rpc) => {
      if (rpc?.params?.name === 'neurostrata_guard_validate') {
        return textRpc({
          verdict: {
            bucket: 'DeterministicReject',
            reasons: ['Claim a task first'],
            constraints: []
          }
        })
      }
      return textRpc({})
    })
    const dir = mkdtempSync(join(tmpdir(), 'ns-kiro-'))
    try {
      const res = await runRunner(
        {
          session_id: 'kiro-pwsh-1',
          cwd: dir,
          tool_name: 'execute_pwsh',
          tool_input: { script: 'Remove-Item -Recurse -Force ./tmp' }
        },
        { endpoint: daemon.endpoint, projectDir: dir, hookEvent: 'preToolUse' }
      )
      assert.equal(res.code, 2)
      assert.match(res.stderr, /Claim a task first/)
      const guard = daemon.calls.find(
        (c) => c?.params?.name === 'neurostrata_guard_validate'
      )
      assert.ok(guard, 'must call guard')
      assert.equal(guard.params.arguments.action_type, 'bash')
      assert.equal(guard.params.arguments.is_mutating, true)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('preToolUse injects subagent prompt for use_subagent and invoke_sub_agent', async () => {
    const injection =
      '### NeuroStrata Task & Graph Context (PASTE INTO ALL SUBAGENT PROMPTS)\n- Task ID: `ns-99`'
    const daemon = await startMockDaemon((rpc) => {
      if (rpc?.params?.name === 'neurostrata_task_list') {
        return textRpc({
          tasks: [
            {
              id: 'ns-99',
              status: 'in_progress',
              session_id: 'kiro-sub-1',
              subagent_prompt_injection: injection
            }
          ],
          golden_rules_prompt: injection
        })
      }
      return textRpc({})
    })
    const dir = mkdtempSync(join(tmpdir(), 'ns-kiro-'))
    try {
      for (const toolName of ['use_subagent', 'invoke_sub_agent']) {
        const res = await runRunner(
          {
            session_id: 'kiro-sub-1',
            cwd: dir,
            tool_name: toolName,
            tool_input: { prompt: 'Inspect repo' }
          },
          {
            endpoint: daemon.endpoint,
            projectDir: dir,
            hookEvent: 'preToolUse'
          }
        )
        assert.equal(res.code, 0, `${toolName} should exit 0`)
        const out = JSON.parse(res.stdout.trim())
        assert.equal(out.hookSpecificOutput?.permissionDecision, 'allow')
        const updatedPrompt = out.hookSpecificOutput?.updatedInput?.prompt
        assert.match(
          updatedPrompt ?? '',
          /NeuroStrata Task & Graph Context/,
          toolName
        )
        assert.match(updatedPrompt ?? '', /Inspect repo/, toolName)
        assert.equal(out.hookSpecificOutput?.hookEventName, undefined)
        assert.equal(out.hookSpecificOutput?.additionalContext, undefined)
      }
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('postToolUse emits structured JSON hookSpecificOutput.additionalContext when non-empty', async () => {
    const daemon = await startMockDaemon(
      servingRule('k1', 'Kiro Golden Rule', (rpc) => {
        if (rpc?.params?.name === 'neurostrata_session_report') {
          return textRpc({ ok: true })
        }
        if (rpc?.params?.name === 'neurostrata_memories_for_file') {
          return textRpc({
            memories: [
              {
                id: 'rule-1',
                memory_type: 'rule',
                content: 'Always check graph before editing.'
              }
            ]
          })
        }
        return textRpc({})
      })
    )
    const dir = mkdtempSync(join(tmpdir(), 'ns-kiro-'))
    try {
      mkdirSync(join(dir, '.NeuroStrata'), { recursive: true })
      writeFileSync(
        join(dir, '.NeuroStrata', 'active_session.json'),
        JSON.stringify({
          namespace: 'TestNS',
          golden_rules: ['[rule] k1: Kiro Golden Rule']
        })
      )
      const res = await runRunner(
        {
          session_id: 'kiro-post-1',
          cwd: dir,
          tool_name: 'fs_read',
          tool_input: { path: join(dir, 'README.md') },
          tool_response: 'hello'
        },
        { endpoint: daemon.endpoint, projectDir: dir, hookEvent: 'postToolUse' }
      )
      assert.equal(res.code, 0)
      assert.ok(res.stdout.trim().length > 0)
      const out = JSON.parse(res.stdout.trim())
      assert.equal(out.hookSpecificOutput?.hookEventName, 'PostToolUse')
      assert.equal(typeof out.hookSpecificOutput?.additionalContext, 'string')
      assert.match(out.hookSpecificOutput.additionalContext, /Kiro Golden Rule/)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('PreToolUse deny guards all Kiro V3 write-family tools with normalized path', async () => {
    const cases = [
      {
        toolName: 'fs_write',
        input: { path: '/tmp/ns-kiro-fw-write.txt', content: 'x' }
      },
      {
        toolName: 'fs_append',
        input: { file_path: '/tmp/ns-kiro-fw-append.txt', content: 'x' }
      },
      {
        toolName: 'str_replace',
        input: { filePath: '/tmp/ns-kiro-fw-replace.txt', old: 'a', new: 'b' }
      },
      {
        toolName: 'delete_file',
        input: { target_file: '/tmp/ns-kiro-fw-delete.txt' }
      }
    ]
    for (const c of cases) {
      const daemon = await startMockDaemon((rpc) => {
        if (rpc?.params?.name === 'neurostrata_guard_validate') {
          return textRpc({
            verdict: {
              bucket: 'DeterministicReject',
              reasons: ['Claim a task first'],
              constraints: []
            }
          })
        }
        return textRpc({})
      })
      const dir = mkdtempSync(join(tmpdir(), 'ns-kiro-'))
      try {
        const res = await runRunner(
          {
            session_id: `kiro-fw-${c.toolName}`,
            cwd: dir,
            tool_name: c.toolName,
            tool_input: c.input
          },
          {
            endpoint: daemon.endpoint,
            projectDir: dir,
            hookEvent: 'preToolUse'
          }
        )
        assert.equal(res.code, 2, c.toolName)
        assert.match(res.stderr, /Claim a task first/, c.toolName)
        const guards = daemon.calls.filter(
          (r) => r?.params?.name === 'neurostrata_guard_validate'
        )
        assert.equal(guards.length, 1, `${c.toolName} guard call count`)
        const payload = JSON.stringify(guards[0].params.arguments)
        const expectedPath =
          c.input.path ??
          c.input.file_path ??
          c.input.filePath ??
          c.input.target_file
        assert.ok(
          payload.includes(expectedPath),
          `${c.toolName} normalized path`
        )
      } finally {
        await daemon.close()
        rmSync(dir, { recursive: true, force: true })
      }
    }
  })

  test('PreToolUse allow does not leak synthetic path when only file_path is native', async () => {
    const cases = [
      {
        toolName: 'fs_write',
        input: { file_path: '/tmp/ns-kiro-leak-write.txt', content: 'x' }
      },
      {
        toolName: 'str_replace',
        input: {
          file_path: '/tmp/ns-kiro-leak-replace.txt',
          old: 'a',
          new: 'b'
        }
      },
      {
        toolName: 'fs_read',
        input: { file_path: '/tmp/ns-kiro-leak-read.txt' }
      },
      {
        toolName: 'read_file',
        input: { file_path: '/tmp/ns-kiro-leak-readfile.txt' }
      }
    ]
    for (const c of cases) {
      const daemon = await startMockDaemon((rpc) => {
        if (rpc?.params?.name === 'neurostrata_guard_validate') {
          return textRpc({
            verdict: {
              bucket: 'DeterministicAllow',
              reasons: [],
              constraints: []
            }
          })
        }
        return textRpc({})
      })
      const dir = mkdtempSync(join(tmpdir(), 'ns-kiro-'))
      try {
        const res = await runRunner(
          {
            session_id: `kiro-leak-${c.toolName}`,
            cwd: dir,
            tool_name: c.toolName,
            tool_input: c.input
          },
          {
            endpoint: daemon.endpoint,
            projectDir: dir,
            hookEvent: 'preToolUse'
          }
        )
        assert.equal(res.code, 0, c.toolName)
        assert.equal(
          res.stdout,
          '',
          `${c.toolName} should not emit updatedInput or synthetic path`
        )
      } finally {
        await daemon.close()
        rmSync(dir, { recursive: true, force: true })
      }
    }
  })

  test('PascalCase --event triggers work for SessionStart/PreToolUse/PostToolUse/Stop and agentSpawn alias', async () => {
    const daemon = await startMockDaemon(
      servingRule('p1', 'PascalCase', (rpc) => {
        if (rpc?.params?.name === 'neurostrata_guard_validate') {
          return textRpc({
            verdict: {
              bucket: 'DeterministicAllow',
              reasons: [],
              constraints: []
            }
          })
        }
        return textRpc({ ok: true })
      })
    )
    const dir = mkdtempSync(join(tmpdir(), 'ns-kiro-'))
    try {
      mkdirSync(join(dir, '.NeuroStrata'), { recursive: true })
      writeFileSync(
        join(dir, '.NeuroStrata', 'active_session.json'),
        JSON.stringify({
          namespace: 'TestNS',
          golden_rules: ['[rule] p1: PascalCase']
        })
      )

      const start = await runRunner(
        { session_id: 'kiro-pc-1', cwd: dir },
        {
          endpoint: daemon.endpoint,
          projectDir: dir,
          hookEventArg: 'SessionStart'
        }
      )
      assert.equal(start.code, 0)
      assert.match(start.stdout, /PascalCase/)

      const pre = await runRunner(
        {
          session_id: 'kiro-pc-1',
          cwd: dir,
          tool_name: 'execute_bash',
          tool_input: { command: 'git status' }
        },
        {
          endpoint: daemon.endpoint,
          projectDir: dir,
          hookEventArg: 'PreToolUse'
        }
      )
      assert.equal(pre.code, 0)

      const post = await runRunner(
        {
          session_id: 'kiro-pc-1',
          cwd: dir,
          tool_name: 'fs_read',
          tool_input: { path: join(dir, 'README.md') },
          tool_response: 'ok'
        },
        {
          endpoint: daemon.endpoint,
          projectDir: dir,
          hookEventArg: 'PostToolUse'
        }
      )
      assert.equal(post.code, 0)

      const stop = await runRunner(
        { session_id: 'kiro-pc-1', cwd: dir },
        { endpoint: daemon.endpoint, projectDir: dir, hookEventArg: 'Stop' }
      )
      assert.equal(stop.code, 0)
      assert.equal(stop.stdout.trim(), '{}')

      const alias = await runRunner(
        { session_id: 'kiro-pc-1', cwd: dir },
        {
          endpoint: daemon.endpoint,
          projectDir: dir,
          hookEventArg: 'agentSpawn'
        }
      )
      assert.equal(alias.code, 0)
      assert.match(alias.stdout, /PascalCase/)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })
})

const kiroRules = {
  label: 'kiro',
  runner: () => join(HERE, 'cli-hook.mjs'),
  event: (hook_event_name) => ({
    hook_event_name,
    session_id: 'ses-kiro',
    tool_name: 'execute_bash',
    tool_input: { command: 'npm test' },
    tool_response: 'ok'
  }),
  // A start prints plain text, a tool hook JSON.
  parse: (stdout) =>
    stdout.startsWith('{')
      ? { ...JSON.parse(stdout), stdout }
      : { plain: stdout, stdout },
  text: (reply) =>
    reply.plain ?? reply.hookSpecificOutput?.additionalContext ?? '',
  start: 'agentSpawn',
  later: ['postToolUse'],
  ownTool: {
    tool_name: 'mcp__neurostrata__neurostrata_get_snapshot',
    tool_input: { namespace: 'hook-rules' }
  },
  silent: ['preToolUse', 'stop'],
  limit: 3000,
  compacted: 'PostCompact'
}
adapterRulesTests(kiroRules)

const { runner, event, parse, text } = kiroRules
const withHooks = hookRunnerHost({ runner, event, parse })

test('with a full frame, six notes and text that JSON escapes, Kiro gets the rules first and 3,000 characters at most', () =>
  withHooks(async ({ state, hook }) => {
    const rule = (id, word) => ({ id, text: `${word} ${'"\\'.repeat(40)}` })
    state.rules = Array.from({ length: 40 }, (_, k) =>
      rule(`r-${k}`, `is ${k}`)
    )
    state.reportReply = {
      ok: true,
      handoffs: [1, 2, 3, 4, 5, 6].map((k) => ({
        task_id: `t-${k}`,
        note: `Note ${k} ${'n'.repeat(550)}`
      }))
    }
    const shown = async (...args) => {
      const reply = await hook(...args)
      const { length } = reply.stdout
      assert.ok(length <= 3000, `${args[0]}: ${length} characters`)
      return text(reply)
    }
    const start = await shown('agentSpawn')
    assert.match(start, /- r-0 \| is 0 /)
    for (let k = 1; k <= 6; k++) assert.match(start, new RegExp(`\\bt-${k}\\b`))
    const read = (k) => ({
      tool_name: 'fs_read',
      tool_input: { path: `src/${'long-folder-name/'.repeat(12)}file-${k}.ts` }
    })
    const all = [start]
    for (let k = 0; k < 16; k++)
      all.push(await shown('postToolUse', read(Math.min(k, 2))))
    const together = all.join('\n')
    for (const { id, text: whole } of state.rules)
      assert.equal(together.split(`- ${id} | ${whole}`).length - 1, 1, id)
    // The frame had no room at first and has not changed since.
    assert.match(all.slice(3).join('\n'), /file-2\.ts/)
    for (let k = 3; k < 16; k++) await shown('postToolUse', read(k))
    state.rules[7] = rule('r-7', 'corrected')
    assert.match(await shown('postToolUse', read(16)), /- r-7 \| corrected /)
    // The compaction took the frame too: a cut one now, all that fits later.
    state.rules = state.rules.slice(0, 4)
    const compacted = await shown('PostCompact')
    assert.match(compacted, /- r-0 \| is 0 /)
    assert.match(compacted, /\[Root\] file:/)
    const later = await shown('postToolUse', read(16))
    const files = (reply) => reply.split('[Root] file:').length - 1
    assert.ok(files(later) > files(compacted), later)
  }))
