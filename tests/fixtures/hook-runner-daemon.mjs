// Runs one hook event through a harness's cli-hook.mjs, as the harness does
// (a new process, the event JSON on stdin), against a recording daemon, so a
// runner test can count the daemon calls one event costs. The runner is
// spawned asynchronously: the recording daemon lives in this process and
// must keep answering while the runner waits on it.

import { spawn } from 'node:child_process'
import http from 'node:http'
import { mkdirSync, rmSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { canonicalTempDir, writeMarker } from './root-marker-layout.mjs'

const toolText = (name) => {
  if (name === 'neurostrata_guard_validate')
    return { verdict: { bucket: 'Pass' }, rule_ids_triggered: [] }
  if (name === 'neurostrata_task_list') return { tasks: [] }
  if (name === 'neurostrata_context_plan')
    return { schema_version: 'v1', items: [], files: [] }
  return {}
}

/**
 * `event(root)` builds the event for a fresh project folder `root`; `env`
 * adds to the runner's environment (`env(root)` when a function). Returns
 * the runner's exit status, stdout and stderr, and every daemon call as
 * `{ method, name, args }` (a lifecycle report has method `session/event`).
 */
export async function runHookAgainstRecordingDaemon({ runner, event, env }) {
  const calls = []
  const server = http.createServer((req, res) => {
    let text = ''
    req.on('data', (chunk) => (text += chunk))
    req.on('end', () => {
      res.setHeader('Content-Type', 'application/json')
      let body = {}
      try {
        body = JSON.parse(text)
      } catch {
        // recorded as sent
      }
      if (req.url === '/session/event') {
        calls.push({ method: 'session/event', name: body.kind, args: body })
        res.end(JSON.stringify({ ok: true, did: [], handoffs: [] }))
        return
      }
      const name = body.params?.name
      const args = body.params?.arguments ?? {}
      calls.push({ method: body.method, name, args })
      const result =
        body.method === 'tools/list'
          ? { tools: [] }
          : {
              content: [{ type: 'text', text: JSON.stringify(toolText(name)) }]
            }
      res.end(JSON.stringify({ jsonrpc: '2.0', id: body.id, result }))
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  const root = canonicalTempDir('ns-runner-daemon-')
  try {
    mkdirSync(join(root, '.git'))
    writeMarker(root, 'runner-calls')
    writeFileSync(
      join(root, '.NeuroStrata', 'neurostrata-plugin.json'),
      JSON.stringify({
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        bearerToken: 'runner-token',
        strictMode: true,
        requestTimeoutMs: 5000
      })
    )
    const childEnv = { ...process.env }
    delete childEnv.NEUROSTRATA_NAMESPACE
    delete childEnv.NEUROSTRATA_HOOK_EVENT
    delete childEnv.CLAUDE_PROJECT_DIR
    Object.assign(childEnv, typeof env === 'function' ? env(root) : (env ?? {}))
    const run = await new Promise((done, fail) => {
      const child = spawn(process.execPath, [runner], {
        cwd: root,
        env: childEnv,
        stdio: ['pipe', 'pipe', 'pipe']
      })
      let stdout = ''
      let stderr = ''
      child.stdout.on('data', (c) => (stdout += c))
      child.stderr.on('data', (c) => (stderr += c))
      const timer = setTimeout(() => child.kill(), 30000)
      child.on('error', fail)
      child.on('close', (status) => {
        clearTimeout(timer)
        done({ status, stdout, stderr })
      })
      child.stdin.end(JSON.stringify(event(root)))
    })
    return { ...run, calls }
  } finally {
    server.closeAllConnections?.()
    server.close()
    rmSync(root, { recursive: true, force: true })
  }
}

/** The checks every runner shares: one guard call with the event's session,
 *  and no task listing or capability probe. */
export function assertLeanPreToolUse(assert, run, sessionId) {
  assert.equal(run.status, 0, run.stderr)
  const named = (name) => run.calls.filter((c) => c.name === name)
  assert.deepEqual(
    run.calls.filter((c) => c.method === 'tools/list'),
    [],
    'no tools/list probe'
  )
  assert.deepEqual(named('neurostrata_task_list'), [], 'no task listing')
  const guards = named('neurostrata_guard_validate')
  assert.equal(guards.length, 1, JSON.stringify(run.calls))
  assert.equal(guards[0].args.session_id, sessionId)
}
