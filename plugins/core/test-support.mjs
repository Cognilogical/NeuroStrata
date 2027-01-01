import http from 'node:http'
import { createHash } from 'node:crypto'
import { mkdirSync, realpathSync, writeFileSync } from 'node:fs'
import { join, isAbsolute, relative, sep } from 'node:path'
import {
  resetClientForTesting,
  cachedTaskInjection,
  pendingRecallBlocks
} from './dist/index.js'

// ──────────────────────────────────────────────────────────────────────
// Mock local HTTP JSON-RPC daemon (healthy round-trip + fail paths)
// ──────────────────────────────────────────────────────────────────────

function makeMockRpcResponse(id, resultObj, errorObj = null) {
  return JSON.stringify({
    jsonrpc: '2.0',
    id,
    ...(errorObj ? { error: errorObj } : { result: resultObj })
  })
}

// The daemon's `resolved_path`: project-relative with `/` under a root, the
// path itself outside every root. `root: null` replies without the field.
function mockResolvedPath(path, root) {
  const rel = relative(root, path)
  return rel !== '' && !rel.startsWith('..') && !isAbsolute(rel)
    ? rel.split(sep).join('/')
    : path
}

function createMockDaemonServer({
  returnTask = null,
  guardReject = false,
  root = process.cwd(),
  ledger = null,
  oldPlanner = false,
  taskListMode = 'ok',
  taskListHandler = null,
  conceptualBridges = null,
  goldenRulesPrompt = null
} = {}) {
  const counters = {
    memoriesForFile: 0,
    memoriesForFileLookups: 0,
    toolsList: 0,
    taskList: 0,
    guardValidate: 0,
    taskCandidates: 0,
    memoriesForFilePaths: [],
    contextPlanArgs: [],
    guardArgs: [],
    guardBodies: [],
    taskListArgs: []
  }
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
          const method = payload.method
          const respond = (resultObj, errorObj = null) => {
            res.writeHead(200, { 'Content-Type': 'application/json' })
            res.end(makeMockRpcResponse(id, resultObj, errorObj))
          }
          if (method !== 'tools/list' && method !== 'tools/call') {
            respond(null, { code: -32601, message: 'Unknown method' })
            return
          }
          const params = payload.params ?? {}
          const name = params.name ?? params.arguments?.name
          if (method === 'tools/list') {
            counters.toolsList++
            respond({
              tools: [
                { name: 'neurostrata_guard_validate' },
                { name: 'neurostrata_task_create' },
                { name: 'neurostrata_task_list' },
                { name: 'neurostrata_memories_for_file' }
              ]
            })
            return
          }
          if (
            name === 'neurostrata_memories_for_file' ||
            name === 'neurostrata_context_plan'
          ) {
            const args = params.arguments ?? {}
            if (name === 'neurostrata_context_plan')
              counters.contextPlanArgs.push(args)
            const paths =
              name === 'neurostrata_context_plan'
                ? (args.files ?? [])
                : [args.path].filter((p) => typeof p === 'string')
            if (name === 'neurostrata_memories_for_file')
              counters.memoriesForFileLookups++
            counters.memoriesForFile += paths.length
            counters.memoriesForFilePaths.push(...paths)
            const bodyFor = (path) => ({
              ...(root !== null
                ? { resolved_path: mockResolvedPath(path, root) }
                : {}),
              memories: [
                {
                  id: 'mem-rule-1',
                  valid_from: '2026-01-01T00:00:00Z',
                  memory_type: 'rule',
                  content: 'Always claim a task before editing files.',
                  delivery_key: 'mem-rule-1#abc'
                }
              ]
            })
            respond({
              content: [
                {
                  type: 'text',
                  text: JSON.stringify(
                    name !== 'neurostrata_context_plan'
                      ? bodyFor(args.path)
                      : oldPlanner
                        ? { items: [] }
                        : {
                            ...(ledger
                              ? mockLedgerReply(ledger, args, bodyFor)
                              : fileTouchReply(args, bodyFor)),
                            ...(conceptualBridges
                              ? { conceptual_bridges: conceptualBridges }
                              : {})
                          }
                  )
                }
              ]
            })
            return
          }
          if (name === 'neurostrata_task_list') {
            counters.taskList++
            const args = params.arguments ?? {}
            counters.taskListArgs.push(args)
            if (typeof taskListHandler === 'function') {
              respond({
                content: [
                  { type: 'text', text: JSON.stringify(taskListHandler(args)) }
                ]
              })
              return
            }
            if (taskListMode === 'rpc-error') {
              respond(null, { code: -32000, message: 'task_list exploded' })
              return
            }
            const text =
              taskListMode === 'malformed'
                ? 'not-json'
                : taskListMode === 'malformed-shape'
                  ? JSON.stringify({ unexpected: true })
                  : JSON.stringify({
                      ...(goldenRulesPrompt
                        ? { golden_rules_prompt: goldenRulesPrompt }
                        : {}),
                      tasks:
                        taskListMode === 'missing-injection'
                          ? [
                              {
                                id: 'task-d1',
                                session_id: 'sess-d1',
                                status: 'in_progress'
                              }
                            ]
                          : taskListMode === 'empty'
                            ? []
                            : taskListMode === 'whitespace-injection'
                              ? [
                                  {
                                    id: 'task-d1',
                                    session_id: 'sess-d1',
                                    status: 'in_progress',
                                    subagent_prompt_injection: '  \n  '
                                  }
                                ]
                              : (returnTask ?? [
                                  {
                                    id: 'task-d1',
                                    status: 'in_progress',
                                    subagent_prompt_injection:
                                      '### Injected daemon context'
                                  }
                                ])
                    })
            respond({ content: [{ type: 'text', text }] })
            return
          }
          if (name === 'neurostrata_task_candidates') {
            counters.taskCandidates++
            respond({
              content: [
                { type: 'text', text: JSON.stringify({ recorded: true }) }
              ]
            })
            return
          }
          if (name === 'neurostrata_guard_validate') {
            counters.guardValidate++
            counters.guardArgs.push(params.arguments ?? {})
            counters.guardBodies.push(body)
            // `guardReject` may be a boolean or a getter, so a test can flip the
            // verdict between two calls against the same mock daemon.
            const reject =
              typeof guardReject === 'function' ? guardReject() : guardReject
            if (reject) {
              respond({
                content: [
                  {
                    type: 'text',
                    text: JSON.stringify({
                      verdict: {
                        bucket: 'DeterministicReject',
                        reasons: ['claim a task first']
                      },
                      rule_ids_triggered: []
                    })
                  }
                ]
              })
              return
            }
            respond({
              content: [
                {
                  type: 'text',
                  text: JSON.stringify({
                    verdict: { bucket: 'SandboxPassHighFidelity' },
                    rule_ids_triggered: []
                  })
                }
              ]
            })
            return
          }
          respond(null, { code: -32601, message: 'Unknown tool' })
        } catch {
          res.writeHead(400)
          res.end()
        }
      })
    })
    server.listen(0, '127.0.0.1', () => {
      const addr = server.address()
      resolve({ server, url: `http://127.0.0.1:${addr.port}/mcp`, counters })
    })
  })
}

/** The daemon's file_touch reply: one entry per file, holding the body
 *  `bodyFor(path)` neurostrata_memories_for_file would answer it. */
function fileTouchReply(args, bodyFor) {
  return {
    files: (args.files ?? []).map((path) => ({ path, ...bodyFor(path) }))
  }
}

/** A file_touch reply as DeliveredLedger shapes it, in `ledger` (a Map by
 *  session): memories the session holds are left out, forget_request gives
 *  keys back, and a request given up before its reply records nothing. */
function mockLedgerReply(ledger, args, bodyFor) {
  const st = ledger.get(args.session_id) ?? {
    delivered: new Set(),
    givenUp: new Set(),
    recorded: new Map(),
    epoch: 1
  }
  ledger.set(args.session_id, st)
  st.pending ??= new Map()
  st.epoch ??= 1
  // As the daemon: a caller whose known_epoch differs may hold a stale view,
  // so nothing is suppressed for its reply (F0373).
  const staleEpoch =
    args.known_epoch !== undefined && args.known_epoch !== st.epoch
  for (const r of [args.forget_request ?? []].flat()) {
    if (r === '*') {
      // Wildcard recovery: forget everything recorded for the session.
      st.delivered.clear()
      st.pending.clear()
      st.recorded.clear()
      st.givenUp.clear()
      continue
    }
    const keys = st.recorded.get(r)
    if (keys) for (const k of keys) st.delivered.delete(k)
    else st.givenUp.add(r)
    st.pending.delete(r)
  }
  // A pending call's keys count once it is settled.
  for (const r of args.settled ?? []) {
    for (const k of st.pending.get(r) ?? []) st.delivered.add(k)
    st.pending.delete(r)
  }
  const files = (args.files ?? []).map((path) => {
    const body = bodyFor(path)
    const memories = staleEpoch
      ? (body.memories ?? [])
      : (body.memories ?? []).filter((m) => !st.delivered.has(m.delivery_key))
    return { path, ...body, memories }
  })
  const sent = files.flatMap((f) => f.memories.map((m) => m.delivery_key))
  if (!st.givenUp.has(args.request_id)) {
    if (args.pending && args.request_id) st.pending.set(args.request_id, sent)
    else for (const k of sent) st.delivered.add(k)
    if (args.request_id) st.recorded.set(args.request_id, sent)
  }
  return { files, context_epoch: st.epoch }
}

function resetModuleState() {
  resetClientForTesting()
  cachedTaskInjection.clear()
  pendingRecallBlocks.length = 0
}

const wsHash = (value) => createHash('sha256').update(value).digest('hex')
const wsCanonicalRoot = (root) => {
  const normalized = realpathSync.native(root).replace(/\\/g, '/')
  return normalized.length > 1 ? normalized.replace(/\/+$/u, '') : normalized
}
const wsScope = (root, overrides = {}) => ({
  projectRoot: root,
  projectId: wsHash(wsCanonicalRoot(root)),
  namespace: 'NeuroStrata',
  sessionId: 'session-ws',
  epoch: 0,
  ...overrides
})
const wsNode = (id, kind, overrides = {}) => {
  const value = {
    id,
    kind,
    label: id,
    summary: `summary:${id}`,
    governing_ids: [],
    byte_cost: 64,
    last_touched_turn: 0,
    expand_tool:
      kind === 'golden_rule'
        ? 'neurostrata_get_snapshot'
        : kind === 'file' || kind === 'symbol'
          ? 'neurostrata_memories_for_file'
          : 'neurostrata_get_memory',
    ...overrides
  }
  if (kind === 'golden_rule' || kind === 'task_header') {
    value.byte_cost = Buffer.byteLength(
      `[Root] ${id} | ${value.summary} | expand:${value.expand_tool}\n`
    )
  } else if (kind === 'file' || kind === 'symbol') {
    value.byte_cost = Buffer.byteLength(
      `[Root] ${id} | ${value.summary} | expand:${value.expand_tool}\n`
    )
  } else {
    value.byte_cost = Buffer.byteLength(
      `[Young] ${id} | ${value.summary} | expand:${value.expand_tool}\n`
    )
  }
  return value
}
// Task headers too big to leave room even for the line naming the Golden
// Rules: the frame still leads with a whole rule and names the rest.
const wsBigTaskHeaders = () =>
  Array.from({ length: 3 }, (_, i) =>
    wsNode(`task:hdr-${i}-${'h'.repeat(900)}`, 'task_header', {
      summary: 'h'.repeat(512)
    })
  )
const wsState = (scope, overrides = {}) => ({
  version: 1,
  project_id: scope.projectId,
  namespace: scope.namespace,
  session_id: scope.sessionId,
  epoch: scope.epoch,
  turn_seq: 0,
  rule_window_seq: 0,
  active_turn_id: null,
  recent_event_ids: [],
  max_frame_bytes: 4096,
  max_idle_turns: 3,
  used_frame_bytes: 0,
  frame_fingerprint: '0'.repeat(64),
  last_injected_fingerprint: '0'.repeat(64),
  golden_injected_fingerprint: '0'.repeat(64),
  golden_injected_mac: '',
  last_delivered_fingerprint: '',
  roots: [],
  young_gen: [],
  evicted_stubs: [],
  edges: [],
  tool_output_stubs: [],
  tool_output_digests: [],
  ...overrides
})
const wsParent = (root, state, extra = {}) => {
  const dir = join(root, '.NeuroStrata')
  mkdirSync(dir, { recursive: true })
  const path = join(dir, 'active_session.json')
  writeFileSync(
    path,
    JSON.stringify(
      {
        namespace: state.namespace,
        session_id: state.session_id,
        task_id: 'task-parent',
        status: 'in_progress',
        golden_rules: ['always claim first'],
        owner_field: { preserved: true },
        working_set: state,
        ...extra
      },
      null,
      2
    )
  )
  return path
}

export {
  makeMockRpcResponse,
  mockResolvedPath,
  createMockDaemonServer,
  fileTouchReply,
  mockLedgerReply,
  resetModuleState,
  wsHash,
  wsCanonicalRoot,
  wsScope,
  wsNode,
  wsBigTaskHeaders,
  wsState,
  wsParent
}
