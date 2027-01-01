#!/usr/bin/env node
import { createHash } from 'node:crypto'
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

const HARNESS = 'github-cli'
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

function eventName(event) {
  return (
    asString(process.env.NEUROSTRATA_HOOK_EVENT) ??
    asString(event?.hook_event_name) ??
    asString(event?.eventName) ??
    'PreToolUse'
  )
}

function workingSetScope(projectDir, event) {
  const sessionId = asString(event?.sessionId ?? event?.session_id)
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

function canonicalEventId(name, nativeId) {
  const id = asString(nativeId)
  return id ? `github-cli:${name}:${id}` : undefined
}

function contextEventId(event) {
  return canonicalEventId(
    eventName(event),
    event?.eventId ?? event?.event_id ?? event?.id
  )
}

function resultEventId(event) {
  return canonicalEventId(
    'postToolUse',
    event?.toolCallId ??
      event?.tool_call_id ??
      event?.toolUseId ??
      event?.tool_use_id ??
      event?.eventId ??
      event?.event_id ??
      event?.id
  )
}

function stopEventId(event) {
  return canonicalEventId(
    'agentStop',
    event?.turnId ??
      event?.turn_id ??
      event?.eventId ??
      event?.event_id ??
      event?.id
  )
}

function noOpReply(name) {
  if (name === 'Stop') return { continue: true }
  return {}
}

// A Stop reply can wake the agent as a new turn, so a handler may not smuggle
// context fields into it. Keep only the explicit continue flag, the bounded
// user-facing fields, and a documented block decision, at any depth the
// handler returned them (F0475, the same rule as Claude's stopReply).
function stopReply(reply) {
  const out = { continue: true }
  if (!reply || typeof reply !== 'object') return out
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

// A host may send tool arguments as a JSON string (Copilot's `toolArgs`).
// Core reads `tool_input` with firstRecord, which discards a string, so parse
// it here before the event is normalized. Text that is not a JSON object stays
// as sent: a raw patch body is forwarded to the guard as text (#333/B2).
function normalizedToolInput(event) {
  const raw =
    event.toolArgs ??
    event.tool_args ??
    event.tool_input ??
    event.input ??
    event.args ??
    {}
  if (typeof raw !== 'string') return raw
  try {
    const parsed = JSON.parse(raw)
    return parsed !== null &&
      typeof parsed === 'object' &&
      !Array.isArray(parsed)
      ? parsed
      : raw
  } catch {
    return raw
  }
}

function normalizedPreToolUse(event, { recallDropped = true } = {}) {
  return {
    ...event,
    hook_event_name: 'PreToolUse',
    session_id: event.sessionId ?? event.session_id,
    tool_name: event.toolName ?? event.tool_name,
    tool_input: normalizedToolInput(event),
    ...(recallDropped
      ? // mapPreToolUseReply keeps no recall text, so none is looked up.
        { recall_dropped: true }
      : {})
  }
}

// The host input as serialized before the handler runs. A raw string input has
// no object form to compare against, so it is never replaced.
function inputSnapshot(input) {
  return input !== null && typeof input === 'object'
    ? JSON.stringify(input)
    : undefined
}

// `modifiedArgs` replaces the host's arguments, so it goes out only when core
// actually changed them: `inputBefore` is the serialized input taken before
// the handler ran (the handler mutates that object in place to stamp the
// session id or a worktree). An unchanged call keeps the host's own input.
function mapPreToolUseReply(reply, inputBefore) {
  const hook = reply?.hookSpecificOutput ?? {}
  const updated = hook.updatedInput
  const changed =
    updated !== undefined &&
    inputBefore !== undefined &&
    JSON.stringify(updated) !== inputBefore
  return {
    permissionDecision: hook.permissionDecision,
    ...(hook.permissionDecisionReason
      ? { permissionDecisionReason: hook.permissionDecisionReason }
      : {}),
    ...(changed ? { modifiedArgs: updated } : {})
  }
}

// The capital PreToolUse host reads a Claude-shaped reply (`updatedInput`
// inside hookSpecificOutput). Keep that shape but drop an updatedInput that
// changes nothing, so the host's own arguments stay in place.
function nativePreToolUseReply(reply, inputBefore) {
  const hook = reply?.hookSpecificOutput
  if (!hook || hook.updatedInput === undefined) return reply
  const changed =
    inputBefore !== undefined &&
    JSON.stringify(hook.updatedInput) !== inputBefore
  if (changed) return reply
  const { updatedInput, ...rest } = hook
  return { ...reply, hookSpecificOutput: rest }
}

async function preToolUseReply(handler, event, nativeShape) {
  const normalized = normalizedPreToolUse(event, {
    recallDropped: !nativeShape
  })
  const inputBefore = inputSnapshot(normalized.tool_input)
  const reply = await handler(normalized)
  return nativeShape
    ? nativePreToolUseReply(reply, inputBefore)
    : mapPreToolUseReply(reply, inputBefore)
}

async function sessionStartReply(projectDir, event) {
  const output = {}
  const scope = workingSetScope(projectDir, event)
  if (!scope) return output
  const cycle = await mod.runWorkingSetContextCycle(
    scope,
    contextEventId(event)
  )
  const text = await mod.workingSetInjection(scope, cycle, {
    sessionStart: true,
    subagent: isSubagent(event)
  })
  if (text) output.additionalContext = text
  return output
}

async function postToolUseReply(projectDir, event) {
  const output = {}
  const scope = workingSetScope(projectDir, event)
  if (!scope) return output
  const before = await mod.loadWorkingSet(scope)
  const toolResult = event.toolResult ?? {}
  const successful = toolResult.resultType === 'success'
  const rawText = successful
    ? truncateHookOutput(asString(toolResult.textResultForLlm))
    : undefined
  const cycle = await mod.runWorkingSetToolCycle({
    scope,
    turnId: asString(event.turnId ?? event.turn_id),
    eventId: resultEventId(event),
    toolName: asString(event.toolName ?? event.tool_name) ?? '',
    toolInput: normalizedToolInput(event),
    rawText: rawText ?? null,
    outputIsText: rawText !== undefined,
    isError: !successful,
    advanceTurn: false,
    subagent: isSubagent(event)
  })
  const text = await mod.workingSetInjection(scope, cycle, {
    subagent: isSubagent(event)
  })
  if (text) {
    output.additionalContext = text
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
  await mod.waitForStartingDaemon?.(HARNESS, name, event)
  const startedAt = performance.now()
  const lifecycleText =
    typeof mod.lifecycleHookStep === 'function'
      ? await mod.lifecycleHookStep(name, event, process.env).catch(() => '')
      : ''
  if (name === 'preToolUse' || name === 'PreToolUse') {
    out = await preToolUseReply(handler, event, name === 'PreToolUse')
  } else if (name === 'sessionStart') {
    out = await sessionStartReply(projectDir, event)
  } else if (name === 'postToolUse') {
    out = await postToolUseReply(projectDir, event)
  } else if (name === 'agentStop') {
    await handler({ ...event, hook_event_name: 'Stop' })
    const scope = workingSetScope(projectDir, event)
    if (scope) {
      // Discarded Stop frame: preserve fingerprints so the next tool call
      // still carries a changed frame (F0515).
      await mod.runWorkingSetTurnBoundary(
        scope,
        stopEventId(event),
        asString(event.turnId ?? event.turn_id),
        true
      )
    }
    out = {}
  } else if (name === 'Stop') {
    out = stopReply(await handler(event))
  } else if (name === 'subagentStart' || name === 'SubagentStart') {
    // The launch's Golden Rules, in Copilot's shape: a top-level
    // additionalContext. The event's session is the parent's, and the
    // general-purpose agent may not fire it.
    const reply = await handler({
      ...event,
      hook_event_name: 'SubagentStart',
      session_id: event.sessionId ?? event.session_id
    })
    const context =
      reply?.hookSpecificOutput?.additionalContext ?? reply?.additionalContext
    out = context ? { additionalContext: context } : {}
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
