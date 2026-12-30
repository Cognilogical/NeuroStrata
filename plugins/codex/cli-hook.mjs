#!/usr/bin/env node
import { createHash } from 'node:crypto'
import { execFileSync } from 'node:child_process'
import { readFileSync, realpathSync } from 'node:fs'
import { dirname } from 'node:path'
import { fileURLToPath } from 'node:url'
import plugin, {
  initialize,
  isSubagentEvent,
  readHarnessConfig,
  resolveHookProjectDir,
  usableNamespace
} from './dist/index.js'

const HARNESS = 'codex'
const RUNNER_DIR = dirname(fileURLToPath(import.meta.url))
// The bundle's optional handlers, checked before an event goes to the plugin.
import * as mod from './dist/index.js'

// Events whose reply carries no permission decision (the session events and
// PostToolUse), by the lowercase name every harness spelling folds to.
const NO_DECISION_EVENTS = {
  sessionstart: 'SessionStart',
  sessionend: 'SessionEnd',
  precompact: 'PreCompact',
  posttooluse: 'PostToolUse',
  subagentstart: 'SubagentStart'
}
// The working-set bundle marks itself with this constant; a stand-in bundle
// without it still gets the #425 route through the plugin's own handlers.
const hasWorkingSet = typeof mod.WORKING_SET_FRAME_OPEN === 'string'
// The event name for a failure reply, in the harness's own spelling.
let failedEventName
let currentEvent = null

// Rejects when the write fails, so a reply that was not written is never
// confirmed (hookReplyWritten runs only after a successful write).
const writeStdout = (text) =>
  new Promise((resolve, reject) => {
    process.stdout.write(text, (err) => (err ? reject(err) : resolve()))
  })

function asString(value) {
  return typeof value === 'string' && value.length > 0 ? value : undefined
}

// Subagent hooks share the parent's session id; core keeps them from
// using up a changed frame that the parent is owed. Classification lives in
// core so all adapters read the same host signals.
function isSubagent(event) {
  return isSubagentEvent(event)
}

// The whole ancestor walk shares one deadline (#672 PR #631 P3-12/P3-19):
// the documented SessionStart budget is 1.5 s including the lifecycle
// report, so the walk gets at most CODEX_PROCESS_WALK_BUDGET_MS across all
// its child processes — never a fresh per-step timeout that stacks to more.
const CODEX_PROCESS_WALK_BUDGET_MS = 900
const CODEX_PROCESS_STEP_TIMEOUT_MS = 300
const CODEX_PROCESS_MAX_DEPTH = 4

// The Codex process this hook runs under: the first ancestor named codex,
// at most CODEX_PROCESS_MAX_DEPTH levels up (on Windows the hook runs
// through PowerShell). It is the same across `/clear` and `/compact` and
// differs per session. One child process walks the whole chain on Windows;
// on Unix each level is one `ps`, bounded by the shared deadline.
function codexProcessId() {
  const deadline = Date.now() + CODEX_PROCESS_WALK_BUDGET_MS
  try {
    if (process.platform === 'win32') {
      const script =
        `$p = ${process.ppid}; for ($i = 0; $i -lt ${CODEX_PROCESS_MAX_DEPTH}; $i++) { ` +
        `$x = Get-CimInstance Win32_Process -Filter "ProcessId=$p"; ` +
        `if (-not $x) { break }; if ($x.Name -match 'codex') { $p; break }; ` +
        `$p = $x.ParentProcessId }`
      const out = execFileSync(
        'powershell.exe',
        ['-NoProfile', '-NonInteractive', '-Command', script],
        {
          encoding: 'utf8',
          timeout: CODEX_PROCESS_WALK_BUDGET_MS,
          windowsHide: true
        }
      ).trim()
      return /^\d+$/.test(out) ? out : undefined
    }
    let pid = process.ppid
    for (let level = 0; level < CODEX_PROCESS_MAX_DEPTH && pid > 1; level++) {
      const remaining = deadline - Date.now()
      if (remaining <= 0) return undefined
      const out = execFileSync('ps', ['-o', 'ppid=,comm=', '-p', String(pid)], {
        encoding: 'utf8',
        timeout: Math.min(CODEX_PROCESS_STEP_TIMEOUT_MS, remaining)
      }).trim()
      const [parent, ...name] = out.split(/\s+/)
      if (/codex/i.test(name.join(' '))) return String(pid)
      pid = Number(parent)
    }
  } catch {
    // No process id: the start replaces nothing, as on main.
  }
  return undefined
}

function eventName(event) {
  return (
    asString(event?.hook_event_name) ??
    asString(event?.eventName) ??
    'PreToolUse'
  )
}

function workingSetScope(projectDir, event) {
  const sessionId = asString(event?.session_id ?? event?.sessionId)
  if (!sessionId) return null
  try {
    const real = realpathSync.native(projectDir).replace(/\\/g, '/')
    const projectRoot = real.length > 1 ? real.replace(/\/+$/u, '') : real
    return {
      projectRoot,
      projectId: createHash('sha256').update(projectRoot, 'utf8').digest('hex'),
      namespace: mod.adapterStatus().namespace,
      sessionId,
      epoch: mod.currentSessionEpoch(sessionId)
    }
  } catch {
    return null
  }
}

function canonicalEventId(name, nativeId) {
  const id = asString(nativeId)
  return id ? `codex:${name}:${id}` : undefined
}

function contextEventId(event) {
  return canonicalEventId(
    eventName(event),
    event?.event_id ??
      event?.eventId ??
      event?.id ??
      event?.turn_id ??
      event?.turnId
  )
}

function resultEventId(event) {
  return canonicalEventId(
    'PostToolUse',
    event?.tool_use_id ??
      event?.toolUseId ??
      event?.tool_call_id ??
      event?.toolCallId ??
      event?.event_id ??
      event?.eventId ??
      event?.id
  )
}

function stopEventId(event) {
  return canonicalEventId(
    'Stop',
    event?.turn_id ??
      event?.turnId ??
      event?.event_id ??
      event?.eventId ??
      event?.id
  )
}

// J-17/F0222: byte-cap tool output forwarded into the working-set cycle.
const MAX_HOOK_TOOL_OUTPUT_BYTES = 16384
const HOOK_TRUNCATION_MARKER = '\n[truncated by NeuroStrata hook]'
// F0229: cut on grapheme clusters, not code points, so a ZWJ emoji or a
// combining mark is never split across the boundary. Node >= 22 always has
// Intl.Segmenter.
const HOOK_GRAPHEMES = new Intl.Segmenter(undefined, {
  granularity: 'grapheme'
})

function* hookGraphemes(text) {
  for (const { segment } of HOOK_GRAPHEMES.segment(text)) yield segment
}

function truncateHookOutput(text) {
  if (typeof text !== 'string') return text
  if (Buffer.byteLength(text) <= MAX_HOOK_TOOL_OUTPUT_BYTES) return text
  const markerBytes = Buffer.byteLength(HOOK_TRUNCATION_MARKER)
  const budget = Math.max(0, MAX_HOOK_TOOL_OUTPUT_BYTES - markerBytes)
  let used = 0
  let out = ''
  for (const char of hookGraphemes(text)) {
    const size = Buffer.byteLength(char)
    if (used + size > budget) break
    used += size
    out += char
  }
  const truncated = out + HOOK_TRUNCATION_MARKER
  if (Buffer.byteLength(truncated) <= MAX_HOOK_TOOL_OUTPUT_BYTES)
    return truncated
  let used2 = 0
  let out2 = ''
  for (const char of hookGraphemes(truncated)) {
    const size = Buffer.byteLength(char)
    if (used2 + size > MAX_HOOK_TOOL_OUTPUT_BYTES) break
    used2 += size
    out2 += char
  }
  return out2
}

function textResult(value) {
  if (typeof value === 'string') {
    return { rawText: truncateHookOutput(value), outputIsText: true }
  }
  if (
    value &&
    typeof value === 'object' &&
    Array.isArray(value.content) &&
    value.content.every(
      (part) => part && part.type === 'text' && typeof part.text === 'string'
    )
  ) {
    return {
      rawText: truncateHookOutput(
        value.content.map((part) => part.text).join('\n')
      ),
      outputIsText: true
    }
  }
  return { rawText: null, outputIsText: false }
}

function noOpReply(name) {
  if (name === 'Stop') return { continue: true }
  return { hookSpecificOutput: { hookEventName: name } }
}

async function contextReply(scope, name) {
  const output = { hookSpecificOutput: { hookEventName: name } }
  if (!scope) return output
  const cycle = await mod.runWorkingSetContextCycle(
    scope,
    contextEventId(currentEvent)
  )
  const text = await mod.workingSetInjection(scope, cycle, {
    sessionStart: name === 'SessionStart',
    subagent: isSubagent(currentEvent)
  })
  if (text) {
    output.hookSpecificOutput.additionalContext = text
  }
  return output
}

async function postToolUseReply(projectDir, event) {
  const name = 'PostToolUse'
  const output = { hookSpecificOutput: { hookEventName: name } }
  const scope = workingSetScope(projectDir, event)
  if (!scope) return output
  const before = await mod.loadWorkingSet(scope)
  const result = textResult(event.tool_response)
  const cycle = await mod.runWorkingSetToolCycle({
    scope,
    turnId: asString(event.turn_id ?? event.turnId),
    eventId: resultEventId(event),
    toolName: asString(event.tool_name ?? event.toolName) ?? '',
    toolInput: event.tool_input ?? event.toolInput ?? {},
    rawText: result.rawText,
    outputIsText: result.outputIsText,
    isError:
      event.is_error === true ||
      event.isError === true ||
      event.tool_response?.is_error === true ||
      event.tool_response?.isError === true,
    advanceTurn: false,
    subagent: isSubagent(event)
  })
  const text = await mod.workingSetInjection(scope, cycle, {
    subagent: isSubagent(event)
  })
  if (text) {
    output.hookSpecificOutput.additionalContext = text
  }
  return output
}

async function main() {
  console.log = console.error
  console.info = console.error
  console.warn = console.error

  let raw = ''
  try {
    raw = readFileSync(0, 'utf8')
  } catch {
    return
  }
  if (!raw.trim()) return
  let event
  try {
    event = JSON.parse(raw)
  } catch {
    return
  }

  failedEventName = [
    event.hook_event_name,
    event.hookEventName,
    event.eventName,
    process.env.NEUROSTRATA_HOOK_EVENT
  ].find((name) => typeof name === 'string' && name)
  const noDecisionEvent = failedEventName
    ? NO_DECISION_EVENTS[failedEventName.toLowerCase()]
    : undefined
  const handled = {
    SessionStart:
      HARNESS === 'claude' ||
      typeof mod.handleSessionStartEvent === 'function' ||
      hasWorkingSet,
    SessionEnd: typeof mod.writeSessionHandoff === 'function' || hasWorkingSet,
    PreCompact: typeof mod.writeSessionHandoff === 'function' || hasWorkingSet,
    PostToolUse:
      typeof mod.handlePostToolUseEvent === 'function' || hasWorkingSet,
    SubagentStart:
      typeof plugin?.handleHookEvent === 'function' ||
      typeof plugin?.handleClaudeHookEvent === 'function'
  }[noDecisionEvent]
  if (noDecisionEvent && !handled) {
    await writeStdout('{}')
    return
  }
  currentEvent = event
  const projectDir = resolveHookProjectDir(HARNESS, event)
  const namespace = usableNamespace(process.env.NEUROSTRATA_NAMESPACE)
  const envConfig = namespace ? { namespace } : {}
  await initialize({
    config: {
      ...envConfig,
      ...readHarnessConfig(HARNESS, projectDir, RUNNER_DIR)
    },
    // One process per event: skip the capability probe (see initialize).
    perEventProcess: true,
    projectDir
  })
  // One event per process: confirm file memory only once the reply is out.
  mod.deferHookReplyConfirmation?.()
  const handler =
    plugin.handleHookEvent ?? plugin.handleClaudeHookEvent ?? plugin
  // A bundle without working-set helpers keeps the plugin's own handling of
  // the session events and PostToolUse.
  if (!hasWorkingSet && typeof handler === 'function') {
    const out = await handler(event)
    await writeStdout(JSON.stringify(out))
    await mod.hookReplyWritten?.()
    return
  }
  const name = eventName(event)
  let out
  const waitedFrom = performance.now()
  await mod.waitForStartingDaemon?.(HARNESS, name, event)
  const waited = performance.now() - waitedFrom
  // Codex names no earlier session on `/clear`; its own process, the same
  // across `/clear` and different per session, is the key that pairs them.
  const lifecycleEnv =
    name === 'SessionStart'
      ? { ...process.env, NEUROSTRATA_HARNESS_PID: codexProcessId() }
      : process.env
  const lifecycleText =
    typeof mod.lifecycleHookStep === 'function'
      ? await mod.lifecycleHookStep(name, event, lifecycleEnv).catch(() => '')
      : ''
  if (name === 'PreToolUse') {
    out = await handler(event)
  } else if (name === 'SessionStart' || name === 'UserPromptSubmit') {
    out = await contextReply(workingSetScope(projectDir, event), name)
  } else if (name === 'PostToolUse') {
    out = await postToolUseReply(projectDir, event)
  } else if (name === 'Stop') {
    out = await handler(event)
    const scope = workingSetScope(projectDir, event)
    if (scope) {
      // Discarded Stop frame: preserve fingerprints so the next tool call
      // still carries a changed frame (F0515).
      await mod.runWorkingSetTurnBoundary(
        scope,
        stopEventId(event),
        asString(event.turn_id ?? event.turnId),
        true
      )
    }
  } else if (name === 'SubagentStart') {
    // additionalContext is the launch's Golden Rules; the spawn prompt is
    // not readable from this hook.
    out = await handler(event)
  } else {
    out = noOpReply(name)
  }
  if (lifecycleText && name.toLowerCase() === 'sessionstart') {
    const target = out.hookSpecificOutput ?? out
    target.additionalContext = target.additionalContext
      ? `${target.additionalContext}
${lifecycleText}`
      : lifecycleText
  }
  // Codex's budget starts with node, so it covers the imports too, but not the
  // wait for the daemon.
  await mod.addHookRules?.(HARNESS, name, event, out, waited)
  await writeStdout(JSON.stringify(out))
  await mod.hookReplyWritten?.()
}
main().catch(async (err) => {
  const reason = String(err)
  process.stderr.write(reason + '\n')
  // Reply in the shape of the event that failed; an event without a name is
  // a PreToolUse, as for the plugin. A PreToolUse-only deny is meaningless at
  // Stop: the host cannot apply it, so the turn could end without retry. At
  // Stop, Claude Code treats exit code 2 as a block; stdout still has to be
  // valid JSON. PowerShell can collapse nonzero exits, so the reason remains
  // on stderr as well.
  const failed = (failedEventName ?? 'PreToolUse').toLowerCase()
  if (failed === 'stop') {
    await writeStdout('{}')
    process.exitCode = 2
    return
  }
  // Only PreToolUse takes a permission decision. Every other event (the
  // session events, PostToolUse, each Copilot event but preToolUse) answers
  // `{}`, so the session and the tool result go on.
  if (failed !== 'pretooluse') {
    await writeStdout('{}')
    return
  }
  // Copilot CLI (its hooks file sets NEUROSTRATA_HOOK_EVENT) reads a
  // top-level decision on preToolUse and ignores hookSpecificOutput.
  if (process.env.NEUROSTRATA_HOOK_EVENT) {
    await writeStdout(
      JSON.stringify({
        permissionDecision: 'deny',
        permissionDecisionReason: `NeuroStrata hook runner failed: ${reason}`
      })
    )
    return
  }
  // PreToolUse: an explicit deny fails closed on every shell; no `continue`
  // — Codex rejects it on PreToolUse.
  await writeStdout(
    JSON.stringify({
      hookSpecificOutput: {
        hookEventName: 'PreToolUse',
        permissionDecision: 'deny',
        permissionDecisionReason: `NeuroStrata hook runner failed: ${reason}`
      }
    })
  )
})
