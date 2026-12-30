#!/usr/bin/env node
import { createHash } from 'node:crypto'
import { readFileSync, realpathSync } from 'node:fs'
import { dirname } from 'node:path'
import { fileURLToPath } from 'node:url'
import plugin, {
  initialize,
  readHarnessConfig,
  resolveHookProjectDir,
  usableNamespace
} from './dist/index.js'

const HARNESS = 'claude'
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
// The event being handled, so the catch can reply in the right hook shape.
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
  return mod.isSubagentEvent(event)
}

// Copilot CLI runs these hooks too and does not name its subagent events
// (captured from 1.0.129).
function nameCopilotSubagentEvent(event) {
  if (
    eventNameGiven(event) ||
    !asString(event?.agent_type) ||
    event.tool_name ||
    !mod.isClaudeHookInCopilot?.(event)
  )
    return
  event.hook_event_name =
    event.stop_reason || event.stopReason ? 'SubagentStop' : 'SubagentStart'
}

function eventNameGiven(event) {
  return asString(event?.hook_event_name) ?? asString(event?.eventName)
}

function eventName(event) {
  return eventNameGiven(event) ?? 'PreToolUse'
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
  return id ? `claude:${name}:${id}` : undefined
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
// The budget includes the truncation marker so the final result never exceeds
// MAX_HOOK_TOOL_OUTPUT_BYTES.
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

// Claude Code accepts hookSpecificOutput only on some events and rejects the
// reply on others (SessionEnd, PreCompact); an empty one carries nothing.
function noOpReply(name) {
  if (name === 'Stop' || name === 'SubagentStop') return { continue: true }
  return {}
}

// Claude Code turns a Stop/SubagentStop reply's context into a new model
// turn, so these replies must never carry wake-up context fields. The shape is
// enforced here, not by each handler: only the explicit continue flag, a
// bounded user-facing systemMessage/stopReason, and a documented block
// decision (decision: 'block' with a reason) survive. Invalid/non-string
// kept fields are dropped so they cannot throw during JSON serialization.
function stopReply(reply) {
  const out = { continue: true }
  if (!reply || typeof reply !== 'object') return out
  // Honor an explicit boolean; default only when absent.
  if (typeof reply.continue === 'boolean') out.continue = reply.continue
  if (
    typeof reply.systemMessage === 'string' &&
    reply.systemMessage.length <= 4096
  ) {
    out.systemMessage = reply.systemMessage
  }
  if (typeof reply.stopReason === 'string' && reply.stopReason.length <= 1024) {
    out.stopReason = reply.stopReason
  }
  // A block keeps Claude working: it is Stop decision control, not context
  // that wakes the model with no user message. Always supply a reason.
  if (reply.decision === 'block') {
    out.decision = 'block'
    out.reason =
      typeof reply.reason === 'string' &&
      reply.reason.length <= 1024 &&
      reply.reason
        ? reply.reason
        : 'Blocked by NeuroStrata hook'
  }
  return out
}

// In Cursor our Cursor hook shows the frame: this text may not arrive.
async function injection(scope, cycle, options) {
  if (mod.ourCursorHookRuns?.(currentEvent)) return ''
  return mod.workingSetInjection(scope, cycle, options)
}

async function contextReply(scope, name, nativeId) {
  const output = { hookSpecificOutput: { hookEventName: name } }
  if (!scope || mod.ourCursorHookRuns?.(currentEvent)) return output
  const cycle = await mod.runWorkingSetContextCycle(
    scope,
    canonicalEventId(name, nativeId)
  )
  const text = await injection(scope, cycle, {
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
    // Nothing is recorded as sent where our Cursor hook sends it.
    subagent: isSubagent(event) || !!mod.ourCursorHookRuns?.(event)
  })
  const text = await injection(scope, cycle, {
    subagent: isSubagent(event)
  })
  if (text) {
    output.hookSpecificOutput.additionalContext = text
  }
  return output
}

async function main() {
  // Redirect all diagnostic logging to stderr so stdout carries only the
  // JSON hook response (critical when this runner is invoked by a CLI hook
  // whose stdout is parsed as structured output).
  console.log = console.error
  console.info = console.error
  console.warn = console.error

  // Await the write callback so a large hook response is fully flushed before
  // the runner ends. Returning avoids process.exit with an open daemon socket.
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
  nameCopilotSubagentEvent(event)
  currentEvent = event
  // The namespace comes from the harness config the installer wrote; the
  // plugin reads NEUROSTRATA_NAMESPACE itself, after the project marker and
  // this config (the order of `neurostrata-mcp namespace resolve`).
  const projectDir = resolveHookProjectDir(HARNESS, event)
  // Pass the namespace only when it is set: an explicit undefined would
  // override the one in .NeuroStrata/neurostrata-plugin.json.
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
  const name = eventName(event)
  // A bundle without working-set helpers keeps the plugin's own handling of
  // the session events and PostToolUse, but Stop/SubagentStop reply shape is
  // the runner's contract, not the bundle's (no wake-up context fields).
  if (!hasWorkingSet && typeof handler === 'function') {
    const reply = await handler(event)
    const shaped =
      name === 'Stop' || name === 'SubagentStop' ? stopReply(reply) : reply
    await writeStdout(JSON.stringify(shaped))
    await mod.hookReplyWritten?.()
    return
  }
  let out
  await mod.waitForStartingDaemon?.(HARNESS, name, event)
  const startedAt = performance.now()
  const lifecycleText =
    typeof mod.lifecycleHookStep === 'function'
      ? await mod.lifecycleHookStep(name, event, process.env).catch(() => '')
      : ''
  if (name === 'PreToolUse') {
    out = await handler(event)
  } else if (name === 'SessionStart') {
    out = await contextReply(
      workingSetScope(projectDir, event),
      name,
      event.event_id ?? event.eventId ?? event.id
    )
  } else if (name === 'UserPromptSubmit') {
    const scope = workingSetScope(projectDir, event)
    const output = { hookSpecificOutput: { hookEventName: name } }
    if (scope) {
      const prompt = asString(event.prompt) ?? ''
      const cycle = await mod.runWorkingSetPromptCycle({
        scope,
        promptText: prompt,
        turnId: asString(event.turn_id ?? event.turnId),
        eventId: canonicalEventId(
          name,
          event.event_id ?? event.eventId ?? event.id
        )
      })
      const text = await injection(scope, cycle, {
        subagent: isSubagent(event)
      })
      if (text) {
        output.hookSpecificOutput.additionalContext = text
      }
    }
    out = output
  } else if (name === 'PostToolUse') {
    out = await postToolUseReply(projectDir, event)
  } else if (name === 'Stop') {
    const reply = await handler(event)
    const scope = workingSetScope(projectDir, event)
    if (scope) {
      await mod.runWorkingSetTurnBoundary(
        scope,
        stopEventId(event),
        asString(event.turn_id ?? event.turnId),
        true
      )
    }
    // The frame is not marked as sent, so the next tool call's reply carries
    // it; stopReply keeps this reply from waking the agent meanwhile.
    out = stopReply(reply)
  } else if (name === 'SubagentStop') {
    // Same reply-shape contract as Stop (F0518): never leak hook context.
    out = stopReply(await handler(event))
  } else if (name === 'SubagentStart') {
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
  await mod.addHookRules?.(HARNESS, name, event, out, startedAt)
  // Copilot CLI reads this event's text only from the top level.
  if (name === 'SubagentStart' && mod.isClaudeHookInCopilot?.(event))
    out = { additionalContext: out.hookSpecificOutput?.additionalContext }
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
