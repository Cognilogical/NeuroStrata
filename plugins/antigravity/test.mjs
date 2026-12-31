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
  appendFileSync,
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync
} from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { buildOverwrite } from './cli-hook.mjs'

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
    const result = handler(rpc, calls)
    res.setHeader('Content-Type', 'application/json')
    res.end(
      JSON.stringify({
        jsonrpc: '2.0',
        id: rpc ? rpc.id : 1,
        result
      })
    )
  })
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      const addr = server.address()
      resolve({
        calls,
        endpoint: `http://127.0.0.1:${addr.port}/mcp`,
        close: () => new Promise((r) => server.close(r))
      })
    })
  })
}

function runCliHook(event, { endpoint, projectDir }) {
  return new Promise((resolve, reject) => {
    const runnerDir = join(projectDir, '.NeuroStrata', 'plugins', 'antigravity')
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
      JSON.stringify({ id: 'neurostrata-antigravity', namespace: 'TestNS' })
    )
    const fetchShim = join(runnerDir, 'fetch-shim.mjs')
    writeFileSync(
      fetchShim,
      'const realFetch = globalThis.fetch.bind(globalThis);\n' +
        `globalThis.fetch = (_url, opts) => realFetch(${JSON.stringify(endpoint)}, opts);\n`
    )
    const child = spawn(
      process.execPath,
      [
        '--import',
        pathToFileURL(fetchShim).href,
        join(runnerDir, 'cli-hook.mjs')
      ],
      {
        cwd: projectDir,
        env: { ...process.env, NEUROSTRATA_NAMESPACE: 'TestNS' },
        stdio: ['pipe', 'pipe', 'pipe']
      }
    )
    let stdout = ''
    let stderr = ''
    child.stdout.on('data', (d) => (stdout += d))
    child.stderr.on('data', (d) => (stderr += d))
    child.on('error', reject)
    child.on('close', (code) => {
      try {
        resolve({
          code,
          stderr,
          stdout,
          json: stdout.trim() ? JSON.parse(stdout) : null
        })
      } catch (e) {
        reject(
          new Error(`invalid stdout JSON (${e}): ${stdout}\nstderr: ${stderr}`)
        )
      }
    })
    child.stdin.end(JSON.stringify(event))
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

describe('@neurostrata/antigravity-plugin cli-hook contract', () => {
  test('PreToolUse denies mutating run_command with strict protojson', async () => {
    const daemon = await startMockDaemon((rpc) => {
      if (rpc?.params?.name === 'neurostrata_guard_validate') {
        return textRpc({
          verdict: {
            bucket: 'DeterministicReject',
            reasons: ['No active task claimed for mutation'],
            constraints: []
          }
        })
      }
      return textRpc({})
    })
    const dir = mkdtempSync(join(tmpdir(), 'ns-agy-test-'))
    try {
      const res = await runCliHook(
        {
          hookEventName: 'PreToolUse',
          conversationId: 'agy-conv-1',
          cwd: dir,
          stepIdx: 1,
          toolCall: {
            id: 'tc-1',
            name: 'run_command',
            args: { CommandLine: 'rm -rf ./build' }
          }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(res.code, 0)
      assert.equal(res.json.decision, 'deny')
      assert.match(res.json.reason, /No active task claimed/)
      assert.equal('hookSpecificOutput' in res.json, false)
      const guardCall = daemon.calls.find(
        (c) => c?.params?.name === 'neurostrata_guard_validate'
      )
      assert.ok(guardCall, 'must call neurostrata_guard_validate')
      assert.equal(guardCall.params.arguments.action_type, 'bash')
      assert.equal(guardCall.params.arguments.is_mutating, true)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('PreToolUse marks read-only run_command as shell-exempt (is_mutating: false)', async () => {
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
    const dir = mkdtempSync(join(tmpdir(), 'ns-agy-test-'))
    try {
      const res = await runCliHook(
        {
          hookEventName: 'PreToolUse',
          conversationId: 'agy-conv-2',
          cwd: dir,
          toolCall: {
            id: 'tc-2',
            name: 'run_command',
            args: { CommandLine: 'git status' }
          }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(res.code, 0)
      assert.equal(res.json.decision, 'allow')
      assert.equal('overwrite' in res.json, false)
      const guardCall = daemon.calls.find(
        (c) => c?.params?.name === 'neurostrata_guard_validate'
      )
      assert.ok(guardCall)
      assert.equal(guardCall.params.arguments.is_mutating, false)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('PreToolUse stamps session_id and worktree onto mcp_neurostrata_neurostrata_task_claim via overwrite', async () => {
    const daemon = await startMockDaemon(() => textRpc({}))
    const dir = mkdtempSync(join(tmpdir(), 'ns-agy-test-'))
    try {
      const res = await runCliHook(
        {
          hookEventName: 'PreToolUse',
          conversationId: 'agy-conv-3',
          cwd: dir,
          toolCall: {
            id: 'tc-3',
            name: 'mcp_neurostrata_neurostrata_task_claim',
            args: { namespace: 'TestNS', id: 'ns-123' }
          }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(res.code, 0)
      assert.equal(res.json.decision, 'allow')
      assert.equal(res.json.overwrite?.session_id, 'agy-conv-3')
      assert.equal(typeof res.json.overwrite?.worktree, 'string')
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('PreToolUse injects subagent_prompt_injection into invoke_subagent Prompt and delegate_task task', async () => {
    const injection =
      '### NeuroStrata Task & Graph Context (PASTE INTO ALL SUBAGENT PROMPTS)\n- Task ID: `ns-99`'
    const daemon = await startMockDaemon((rpc) => {
      if (rpc?.params?.name === 'neurostrata_task_list') {
        return textRpc({
          tasks: [
            {
              id: 'ns-99',
              status: 'in_progress',
              session_id: 'agy-conv-4',
              subagent_prompt_injection: injection
            }
          ],
          golden_rules_prompt: injection
        })
      }
      return textRpc({})
    })
    const dir = mkdtempSync(join(tmpdir(), 'ns-agy-test-'))
    try {
      const subRes = await runCliHook(
        {
          hookEventName: 'PreToolUse',
          conversationId: 'agy-conv-4',
          cwd: dir,
          toolCall: {
            id: 'tc-4',
            name: 'invoke_subagent',
            args: {
              TypeName: 'research',
              Role: 'Scout',
              Prompt: 'Inspect repo'
            }
          }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(subRes.code, 0)
      assert.equal(subRes.json.decision, 'allow')
      assert.ok(
        subRes.json.overwrite?.Prompt?.includes(
          '### NeuroStrata Task & Graph Context'
        )
      )
      assert.ok(subRes.json.overwrite?.Prompt?.includes('Inspect repo'))
      assert.equal('prompt' in (subRes.json.overwrite ?? {}), false)

      const delRes = await runCliHook(
        {
          hookEventName: 'PreToolUse',
          conversationId: 'agy-conv-4',
          cwd: dir,
          toolCall: {
            id: 'tc-5',
            name: 'mcp_t3-code_delegate_task',
            args: { task: 'Review diff', toolSummary: 'Review' }
          }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(delRes.code, 0)
      assert.equal(delRes.json.decision, 'allow')
      assert.ok(
        delRes.json.overwrite?.task?.includes(
          '### NeuroStrata Task & Graph Context'
        )
      )
      assert.ok(delRes.json.overwrite?.task?.includes('Review diff'))
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('PreToolUse on delegate_task never sends unscoped include_prompt_injection when active_session has no task_id', async () => {
    const taskBlock = '### Task ns-live Block'
    const rulesOnly = '### Golden Rules Only'
    const daemon = await startMockDaemon((rpc) => {
      if (rpc?.params?.name === 'neurostrata_task_list') {
        const args = rpc.params.arguments ?? {}
        if (args.include_prompt_injection === true && !args.query) {
          throw new Error('unscoped include_prompt_injection: true forbidden')
        }
        const tasks = [
          {
            id: 'ns-other',
            status: 'in_progress',
            session_id: 'other-conv',
            ...(args.include_prompt_injection
              ? { subagent_prompt_injection: '### Other Block' }
              : {})
          },
          {
            id: 'ns-live',
            status: 'in_progress',
            session_id: 'agy-conv-live',
            ...(args.include_prompt_injection
              ? { subagent_prompt_injection: taskBlock }
              : {})
          }
        ]
        const q =
          typeof args.query === 'string' ? args.query.toLowerCase() : null
        return textRpc({
          tasks: tasks.filter((t) => {
            if (typeof args.id === 'string' && args.id && t.id !== args.id)
              return false
            if (!q) return true
            const hay = [t.id, t.title, t.content, t.description]
              .filter((v) => typeof v === 'string')
              .join('\n')
              .toLowerCase()
            return hay.includes(q)
          }),
          golden_rules_prompt: rulesOnly
        })
      }
      return textRpc({})
    })
    const dir = mkdtempSync(join(tmpdir(), 'ns-agy-unscoped-'))
    try {
      mkdirSync(join(dir, '.NeuroStrata'), { recursive: true })
      writeFileSync(
        join(dir, '.NeuroStrata', 'active_session.json'),
        JSON.stringify({
          namespace: 'TestNS',
          sessions: {
            'agy-conv-live': { proof: true },
            'agy-conv-none': { proof: true }
          }
        })
      )

      const liveRes = await runCliHook(
        {
          hookEventName: 'PreToolUse',
          conversationId: 'agy-conv-live',
          cwd: dir,
          toolCall: {
            id: 'tc-live',
            name: 'mcp_t3-code_delegate_task',
            args: { task: 'Check live task', toolSummary: 'Live' }
          }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(liveRes.code, 0)
      assert.equal(liveRes.json.decision, 'allow')
      assert.ok(liveRes.json.overwrite?.task?.includes(taskBlock))
      const liveCalls = daemon.calls.filter(
        (c) => c?.params?.name === 'neurostrata_task_list'
      )
      assert.equal(liveCalls.length, 2)
      assert.equal(
        liveCalls[0].params.arguments.include_prompt_injection,
        false
      )
      assert.equal(liveCalls[0].params.arguments.query, undefined)
      assert.equal(liveCalls[1].params.arguments.include_prompt_injection, true)
      assert.equal(liveCalls[1].params.arguments.query, 'ns-live')

      daemon.calls.length = 0
      const noneRes = await runCliHook(
        {
          hookEventName: 'PreToolUse',
          conversationId: 'agy-conv-none',
          cwd: dir,
          toolCall: {
            id: 'tc-none',
            name: 'mcp_t3-code_delegate_task',
            args: { task: 'Check rules only', toolSummary: 'Rules' }
          }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(noneRes.code, 0)
      assert.equal(noneRes.json.decision, 'allow')
      assert.ok(noneRes.json.overwrite?.task?.includes(rulesOnly))
      const noneCalls = daemon.calls.filter(
        (c) => c?.params?.name === 'neurostrata_task_list'
      )
      assert.equal(noneCalls.length, 2)
      assert.equal(
        noneCalls[0].params.arguments.include_prompt_injection,
        false
      )
      assert.equal(noneCalls[0].params.arguments.query, undefined)
      assert.equal(noneCalls[1].params.arguments.include_prompt_injection, true)
      assert.match(noneCalls[1].params.arguments.query, /^__ns_rules_only_/)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('SessionStart emits injectSteps systemMessage with handoffs and Golden Rules', async () => {
    const daemon = await startMockDaemon(
      servingRule('r1', 'Always verify before push', (rpc) => {
        if (rpc?.params?.name === 'neurostrata_session_report') {
          return textRpc({
            ok: true,
            handoffs: [{ task_id: 'ns-42', note: 'Finished step 1' }]
          })
        }
        return textRpc({})
      })
    )
    const dir = mkdtempSync(join(tmpdir(), 'ns-agy-test-'))
    try {
      mkdirSync(join(dir, '.NeuroStrata'), { recursive: true })
      writeFileSync(
        join(dir, '.NeuroStrata', 'active_session.json'),
        JSON.stringify({
          namespace: 'TestNS',
          golden_rules: ['[rule] r1: Always verify before push']
        })
      )
      const res = await runCliHook(
        {
          hookEventName: 'SessionStart',
          conversationId: 'agy-conv-5',
          cwd: dir,
          workspacePaths: [dir]
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(res.code, 0)
      assert.ok(Array.isArray(res.json.injectSteps))
      const msg = res.json.injectSteps[0]?.systemMessage?.systemMessage ?? ''
      assert.match(msg, /Always verify before push/)
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('PostToolUse returns {} without overwriteResult and Stop returns {} on normal completion', async () => {
    const daemon = await startMockDaemon(() => textRpc({}))
    const dir = mkdtempSync(join(tmpdir(), 'ns-agy-test-'))
    try {
      const postRes = await runCliHook(
        {
          hookEventName: 'PostToolUse',
          conversationId: 'agy-conv-6',
          cwd: dir,
          stepIdx: 2,
          toolCall: {
            id: 'tc-6',
            name: 'read_file',
            args: { Path: join(dir, 'README.md') }
          }
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(postRes.code, 0)
      assert.deepEqual(postRes.json, {})

      const stopRes = await runCliHook(
        {
          hookEventName: 'Stop',
          conversationId: 'agy-conv-6',
          cwd: dir,
          executionNum: 1,
          terminationReason: 'NO_TOOL_CALL',
          continuationActive: false
        },
        { endpoint: daemon.endpoint, projectDir: dir }
      )
      assert.equal(stopRes.code, 0)
      assert.deepEqual(stopRes.json, {})
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('buildOverwrite maps updated command to Antigravity CommandLine', () => {
    const out = buildOverwrite(
      { CommandLine: 'echo hi', Cwd: '/tmp' },
      { command: 'echo safe', Cwd: '/tmp' },
      undefined
    )
    assert.deepEqual(out, { CommandLine: 'echo safe' })
  })

  test('symlinked cli-hook.mjs entrypoint executes main and emits valid JSON', async () => {
    const daemon = await startMockDaemon(() => textRpc({}))
    const dir = mkdtempSync(join(tmpdir(), 'ns-agy-sym-'))
    try {
      const runnerDir = join(dir, '.NeuroStrata', 'plugins', 'antigravity')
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
        JSON.stringify({ id: 'neurostrata-antigravity', namespace: 'TestNS' })
      )
      const fetchShim = join(runnerDir, 'fetch-shim.mjs')
      writeFileSync(
        fetchShim,
        'const realFetch = globalThis.fetch.bind(globalThis);\n' +
          `globalThis.fetch = (_url, opts) => realFetch(${JSON.stringify(daemon.endpoint)}, opts);\n`
      )

      const symlinkRoot = join(dir, 'symlink-root')
      symlinkSync(
        join(dir, '.NeuroStrata'),
        symlinkRoot,
        process.platform === 'win32' ? 'junction' : 'dir'
      )
      const symlinkRunner = join(
        symlinkRoot,
        'plugins',
        'antigravity',
        'cli-hook.mjs'
      )

      const res = await new Promise((resolve, reject) => {
        const child = spawn(
          process.execPath,
          ['--import', pathToFileURL(fetchShim).href, symlinkRunner],
          {
            cwd: dir,
            env: { ...process.env, NEUROSTRATA_NAMESPACE: 'TestNS' },
            stdio: ['pipe', 'pipe', 'pipe']
          }
        )
        let stdout = ''
        let stderr = ''
        child.stdout.on('data', (d) => (stdout += d))
        child.stderr.on('data', (d) => (stderr += d))
        child.on('error', reject)
        child.on('close', (code) => {
          try {
            resolve({
              code,
              stderr,
              stdout,
              json: stdout.trim() ? JSON.parse(stdout) : null
            })
          } catch (e) {
            reject(
              new Error(
                `invalid stdout JSON (${e}): ${stdout}\nstderr: ${stderr}`
              )
            )
          }
        })
        child.stdin.end(
          JSON.stringify({
            hookEventName: 'PostToolUse',
            conversationId: 'agy-symlink-1',
            cwd: dir,
            toolCall: {
              id: 'tc-sym-1',
              name: 'read_file',
              args: { Path: join(dir, 'README.md') }
            }
          })
        )
      })

      assert.equal(res.code, 0)
      assert.deepEqual(res.json, {})
    } finally {
      await daemon.close()
      rmSync(dir, { recursive: true, force: true })
    }
  })
})

const agyRules = {
  label: 'antigravity',
  runner: () => join(HERE, 'cli-hook.mjs'),
  event: (name, root) => ({
    hookEventName: name.split(' ')[0],
    conversationId: 'ses-antigravity',
    workspacePaths: [root],
    ...(name.startsWith('PreInvocation')
      ? { invocationNum: Number(name.split(' ')[1]) }
      : {}),
    toolCall: { name: 'run_command', args: { CommandLine: 'npm test' } }
  }),
  text: (reply) =>
    (reply.injectSteps ?? [])
      .map((step) => step.systemMessage.systemMessage)
      .join(''),
  start: 'SessionStart',
  later: ['PreInvocation 0', 'PreInvocation 3'],
  silent: ['PreToolUse', 'PostToolUse', 'Stop'],
  ownTool: {
    toolCall: {
      name: 'mcp__neurostrata__neurostrata_get_snapshot',
      args: { namespace: 'hook-rules' }
    }
  }
}
adapterRulesTests(agyRules)

const { runner, event, text } = agyRules
const withHooks = hookRunnerHost({ runner, event })

test('call_mcp_tool: ours gets the session id inside Arguments, others stay untouched', () =>
  withHooks(async ({ hook }) => {
    const call = (ServerName, ToolName, Arguments) => ({
      toolCall: {
        name: 'call_mcp_tool',
        args: { ServerName, ToolName, Arguments }
      }
    })
    const Arguments = { id: 't-1', session_id: 'made-up-id', assignee: 'me' }
    const claim = call('neurostrata', 'neurostrata_task_claim', Arguments)
    const { decision, overwrite } = await hook('PreToolUse', claim)
    assert.equal(decision, 'allow')
    assert.deepEqual(Object.keys(overwrite), ['Arguments'])
    assert.equal(overwrite.Arguments.session_id, 'ses-antigravity')
    assert.equal(overwrite.Arguments.id, 't-1')
    assert.equal(overwrite.Arguments.assignee, 'me')
    for (const other of [
      call('files', 'write_file', { path: 'a.txt', content: 'x' }),
      call('files', 'neurostrata_task_claim', Arguments),
      call('neurostrata', 'other', {}),
      call('neurostrata', 'neurostrata_task_claim', '{"id":"t-1"}'),
      call('neurostrata', 'neurostrata_task_claim', [Arguments])
    ])
      for (const name of ['PreToolUse', 'PostToolUse'])
        assert.deepEqual(await hook(name, other), {})
    // Only a subagent's call has an agent id: one that was made up goes.
    const right = { id: 't-1', session_id: 'ses-antigravity' }
    const task = (args) => call('neurostrata', 'neurostrata_task_get', args)
    assert.deepEqual(
      (await hook('PreToolUse', task({ ...right, agent_id: 'me' }))).overwrite,
      { Arguments: right }
    )
    assert.equal((await hook('PreToolUse', task(right))).overwrite, undefined)
    const bare = call('neurostrata', 'neurostrata_task_claim')
    const { Arguments: added } = (await hook('PreToolUse', bare)).overwrite
    assert.equal(added.session_id, 'ses-antigravity')
  }))

test('a file that a tool read is in the working set of the next model call, once', () =>
  withHooks(async ({ hook, root, sessionFile }) => {
    writeFileSync(
      sessionFile,
      JSON.stringify({
        namespace: 'hook-rules',
        session_id: 'ses-antigravity',
        task_id: 'task-1',
        status: 'in_progress'
      })
    )
    await hook('SessionStart')
    await hook('PreInvocation 0')
    const args = { Path: join(root, 'src', 'seen.rs') }
    const read = { toolCall: { name: 'read_file', args } }
    assert.equal(text(await hook('PostToolUse', read)), '')
    const shown = []
    for (const name of ['PreInvocation 1', 'PreInvocation 2'])
      shown.push(text(await hook(name)).includes('src/seen.rs'))
    assert.deepEqual(shown, [true, false])
  }))

test('a hook of ours that fails does not deny the call of another server', () =>
  withHooks(async ({ hook, root }) => {
    const plugin = join(root, '.NeuroStrata', 'plugins', 'antigravity')
    mkdirSync(plugin, { recursive: true })
    writeFileSync(join(plugin, 'neurostrata.json'), '{broken')
    const args = { ServerName: 'files', ToolName: 'write_file', Arguments: {} }
    const toolCall = { name: 'call_mcp_tool', args }
    for (const name of ['PreToolUse', 'PostToolUse'])
      assert.deepEqual(await hook(name, { toolCall }), {})
    // Our own tools, commands and edits stay closed, as before.
    assert.equal((await hook('PreToolUse')).decision, 'deny')
  }))

test('a CHECKPOINT in the transcript brings every rule again, once each', () =>
  withHooks(async ({ state, hook, root }) => {
    const transcriptPath = join(root, 'transcript_full.jsonl')
    const add = (...rows) =>
      appendFileSync(
        transcriptPath,
        rows.map((row) => `${JSON.stringify(row)}\n`).join('')
      )
    const shows = async (extra = { transcriptPath }) =>
      text(await hook('PreInvocation 3', extra)).split('claim a task first')
        .length - 1
    const compactions = () =>
      state.reports.filter(({ kind }) => kind === 'compact').length
    // No file yet, a folder, and text that only looks like a checkpoint.
    assert.equal(await shows(), 1)
    assert.equal(await shows({ transcriptPath: root }), 0)
    add({ type: 'USER', content: '{"type":"CHECKPOINT"}' })
    add({ type: 'TOOL', args: { type: 'CHECKPOINT' } })
    assert.equal(await shows(), 0)
    assert.equal(compactions(), 0)
    for (let k = 1; k <= 2; k++) {
      add({ type: 'CHECKPOINT', k }, { type: 'USER', content: 'on' })
      assert.deepEqual([await shows(), await shows()], [1, 0])
      assert.equal(compactions(), k)
    }
    // A line that is still being written counts when it is complete.
    appendFileSync(transcriptPath, '{"type":"CHECK')
    assert.equal(await shows(), 0)
    appendFileSync(transcriptPath, 'POINT"}\n')
    assert.deepEqual([await shows(), await shows()], [1, 0])
    // Far back in a long file, and in one that began anew.
    add({ type: 'CHECKPOINT' }, { type: 'TOOL', out: 'x'.repeat(3e6) })
    assert.deepEqual([await shows(), await shows()], [1, 0])
    writeFileSync(transcriptPath, '{"type":"CHECKPOINT"}\n')
    assert.deepEqual([await shows(), await shows()], [1, 0])
    // More behind it than one hook reads.
    add({ type: 'CHECKPOINT' }, { type: 'TOOL', out: 'x'.repeat(9e6) })
    assert.deepEqual([await shows(), await shows()], [1, 0])
    // Two hooks at once: a repeat is fine, a loss is not.
    add({ type: 'CHECKPOINT' })
    const both = await Promise.all([shows(), shows()])
    assert.ok(both.includes(1), String(both))
  }))

test('the session file keeps the transcript ends of the newest 50 conversations', () =>
  withHooks(async ({ hook, root, sessionFile }) => {
    const transcriptPath = join(root, 'transcript_full.jsonl')
    writeFileSync(transcriptPath, '{"type":"USER"}\n')
    // The daemon may write the keys in another order: the time counts.
    const old = Array.from({ length: 60 }, (_, k) => [
      `c-${k}`,
      { end: 1, at: 1000 - k }
    ])
    writeFileSync(
      sessionFile,
      JSON.stringify({
        namespace: 'hook-rules',
        transcript_ends: Object.fromEntries(old)
      })
    )
    await hook('PreInvocation 0', { transcriptPath })
    const { transcript_ends: ends } = JSON.parse(
      readFileSync(sessionFile, 'utf8')
    )
    assert.equal(Object.keys(ends).length, 50)
    assert.ok(ends['ses-antigravity'].end > 1 && ends['c-0'] && !ends['c-59'])
  }))
