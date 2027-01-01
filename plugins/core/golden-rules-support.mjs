import {
  refusedGet,
  toolCallResult
} from '../../tests/fixtures/golden-rules-daemon.mjs'
import {
  sessionReportCall,
  sessionReportReply
} from '../../tests/fixtures/hook-runner-daemon.mjs'
import {
  __giveBackTest,
  WORKING_SET_TIER0_OPEN,
  WORKING_SET_TIER0_CLOSE
} from './dist/index.js'
import { resetModuleState } from './test-support.mjs'
import { canonicalTempDir } from '../../tests/fixtures/root-marker-layout.mjs'
import { mkdirSync, rmSync } from 'node:fs'
import http from 'node:http'
import { join } from 'node:path'

export const NS = 'rules-ns'
export const LINE =
  'Golden Rules could not be loaded; they will be sent when NeuroStrata answers.'
export const RULE = { id: 'rule-1', text: 'Claim a task first.' }
export const ruleRow = (rule) => ({
  ...rule,
  memory_type: 'rule',
  delivery_key: `${rule.id}#abc`
})
export const okReply = (extra = {}) => ({
  ok: true,
  trigger: 'golden_rules',
  golden_rules: [ruleRow(RULE)],
  not_shown: [],
  give_backs_applied: true,
  tracked: true,
  ...extra
})
export const isRulesCall = (args) => args.trigger === 'golden_rules'
export const failed = (reason) => ({ status: 'failed', reason })
export const giveBacks = __giveBackTest
export const queueOf = (session) =>
  giveBacks.failed().get(giveBacks.giveBackKey(NS, session)) ?? []
export const ids = (count) =>
  Array.from({ length: count }, (_, i) => `req-${i}`)

/** A stub daemon. `answer(args, token)` returns the tool's reply object, or
 *  `{ http }` for a bare status, `{ raw }` for the exact tool text,
 *  `{ rpcError }` for a JSON-RPC error, or null to never answer.
 *  `giveBack` answers the other context_plan calls the same way. Lifecycle
 *  reports get what `state.answerReport(report)` returns, else a 503, or no
 *  answer while `state.stallReports` is set. Without `projectDir` the project is
 *  a new folder, so that no session file of this checkout is read. */
export async function withDaemon(
  answer,
  run,
  { projectDir, giveBack = () => ({ files: [] }) } = {}
) {
  const ownDir = projectDir ? null : canonicalTempDir('ns-rules-project-')
  if (ownDir) mkdirSync(join(ownDir, '.git'))
  const calls = []
  const state = { stallReports: false }
  const server = http.createServer((req, res) => {
    if (refusedGet(req, res)) return
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', async () => {
      const report = sessionReportCall(raw)
      if (report) {
        state.onReport?.(req.headers.authorization?.replace('Bearer ', ''))
        if (state.stallReports) return
        if (state.answerReport) {
          const reply = await state.answerReport(report.report)
          res.writeHead(200, { 'Content-Type': 'application/json' })
          res.end(JSON.stringify(sessionReportReply(report.id, reply)))
          return
        }
        res.writeHead(503)
        res.end()
        return
      }
      const payload = JSON.parse(raw)
      if (payload.params?.name !== 'neurostrata_context_plan') {
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(
          JSON.stringify({
            jsonrpc: '2.0',
            id: payload.id,
            result: { tools: [] }
          })
        )
        return
      }
      const args = payload.params.arguments
      calls.push(args)
      const token = req.headers.authorization?.replace('Bearer ', '')
      const reply = await (isRulesCall(args) ? answer : giveBack)(args, token)
      if (reply === null) return
      if (reply.http) {
        res.writeHead(reply.http)
        res.end()
        return
      }
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(
        JSON.stringify({
          jsonrpc: '2.0',
          id: payload.id,
          ...(reply.rpcError
            ? { error: reply.rpcError }
            : {
                result:
                  reply.raw === undefined
                    ? toolCallResult(reply)
                    : { content: [{ type: 'text', text: reply.raw }] }
              })
        })
      )
    })
  })
  await new Promise((done) => server.listen(0, '127.0.0.1', done))
  giveBacks.failed().clear()
  giveBacks.resetEvicted()
  const core = await import('./dist/index.js')
  try {
    core.resetClientForTesting()
    await core.initialize({
      config: {
        namespace: NS,
        endpoint: `http://127.0.0.1:${server.address().port}/mcp`,
        bearerToken: 'tok',
        strictMode: false,
        requestTimeoutMs: 2000
      },
      projectDir: projectDir ?? ownDir,
      tool: { hook: async () => {} },
      hooks: {}
    })
    await run({ core, calls, server, state })
  } finally {
    server.closeAllConnections()
    server.close()
    giveBacks.failed().clear()
    giveBacks.resetEvicted()
    resetModuleState()
    if (ownDir) rmSync(ownDir, { recursive: true, force: true })
  }
}

export const tracked = { namespace: NS, sessionId: 's1', mode: 'tracked' }

export const STALE =
  'NeuroStrata is not answering; these rules may be out of date.'
export const FIXED = { id: 'rule-1', text: 'Claim a task, then edit.' }
export const whole = (rules, extra = {}) => ({
  ok: true,
  trigger: 'golden_rules',
  whole_list: true,
  golden_rules: rules.map(ruleRow),
  not_shown: [],
  give_backs_applied: false,
  ...extra
})
export const blockOf = (...lines) =>
  `${WORKING_SET_TIER0_OPEN}\n${lines.map((line) => `${line}\n`).join('')}${WORKING_SET_TIER0_CLOSE}\n`
export const lineOf = (rule) => `  - ${rule.id} | ${rule.text}`
export const ask = (core) => core.currentRulesBlock(NS, '/project')
