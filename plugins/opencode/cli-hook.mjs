#!/usr/bin/env node
import { createHash } from 'node:crypto'
import { readFileSync, realpathSync } from 'node:fs'
import { dirname } from 'node:path'
import { fileURLToPath } from 'node:url'
import plugin, {
  initialize,
  isSubagentEvent,
  onTurnEnd,
  readHarnessConfig,
  resolveHookProjectDir,
  usableNamespace
} from './dist/index.js'

const HARNESS = 'opencode'
const RUNNER_DIR = dirname(fileURLToPath(import.meta.url))
// The bundle's optional handlers, checked before an event goes to the plugin.
import * as mod from './dist/index.js'

// Events whose reply carries no permission decision (the session events and
// PostToolUse), by the lowercase name every harness spelling folds to.
const NO_DECISION_EVENTS = {
  sessionstart: 'SessionStart',
  sessionend: 'SessionEnd',
  precompact: 'PreCompact',
  posttooluse: 'PostToolUse'
}
// The working-set bundle marks itself with this constant; a stand-in bundle
// without it still gets the #425 route through the plugin's own handlers.
const hasWorkingSet = typeof mod.WORKING_SET_FRAME_OPEN === 'string'
// The event name for a failure reply, in the harness's own spelling.
let failedEventName
// The event being handled, so the catch can reply in the right hook shape.
let currentEvent = null

// Await the write callback so large responses flush before the runner ends.
// Rejects when the write fails, so a reply that was not written is never
// confirmed (hookReplyWritten runs only after a successful write).
const writeStdout = (text) =>
  new Promise((resolve, reject) => {
    process.stdout.write(text, (err) => (err ? reject(err) : resolve()))
  })

function eventName(event) {
  return event?.hook_event_name ?? event?.eventName ?? 'PreToolUse'
}

function noOpReply(name) {
  if (name === 'Stop' || name === 'SubagentStop') return { continue: true }
  return { hookSpecificOutput: { hookEventName: name } }
}

function asString(value) {
  return typeof value === 'string' && value.length > 0 ? value : undefined
}

// Subagent hooks share the parent's session id; core keeps them from
// using up a changed frame that the parent is owed.
function isSubagent(event) {
  return isSubagentEvent(event)
}

function workingSetScope(projectDir, event) {
  const sessionId = asString(
    event?.session_id ?? event?.sessionId ?? event?.sessionID
  )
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

// J-17: the cap is a BYTE budget (16 KiB), not a character count. A string
// of astral code points is 4 bytes each, so a 16,384-character cap could emit
// ~64 KiB. Count UTF-8 bytes per code point so the cut is both in budget and
// never inside a surrogate pair. Reserve marker bytes so the final result stays
// within the byte budget (F0222).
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
  // Defensive: if marker alone exceeded budget, hard-cap by bytes on a code-point boundary.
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
  return id ? `opencode:${name}:${id}` : undefined
}

// J-20: deterministic fallback when no aliased id field is present.
function fallbackEventId(name, event, toolName) {
  const session =
    asString(event?.session_id ?? event?.sessionId ?? event?.sessionID) ??
    'nosession'
  const turn = asString(event?.turn_id ?? event?.turnId) ?? 'noturn'
  const ts = asString(event?.timestamp ?? event?.time ?? event?.ts) ?? 'nots'
  const basis = JSON.stringify({
    name,
    session,
    turn,
    tool: toolName ?? '',
    ts,
    input: event?.tool_input ?? event?.toolInput ?? null
  })
  const hash = createHash('sha256')
    .update(basis, 'utf8')
    .digest('hex')
    .slice(0, 16)
  return `opencode:${name}:fallback:${hash}`
}

function resultEventId(event, toolName) {
  return (
    canonicalEventId(
      'PostToolUse',
      event?.tool_use_id ??
        event?.toolUseId ??
        event?.tool_call_id ??
        event?.toolCallId ??
        event?.event_id ??
        event?.eventId ??
        event?.id
    ) ?? fallbackEventId('PostToolUse', event, toolName)
  )
}

function textResult(value) {
  if (typeof value === 'string') {
    return { rawText: truncateHookOutput(value), outputIsText: true }
  }
  if (
    value &&
    typeof value === 'object' &&
    Array.isArray(value.content) &&
    value.content.length > 0 &&
    value.content.every(
      (part) => part && part.type === 'text' && typeof part.text === 'string'
    ) &&
    value.content.some((part) => part.text !== '')
  ) {
    return {
      rawText: truncateHookOutput(
        value.content.map((part) => part.text).join('\n')
      ),
      outputIsText: true
    }
  }
  // J-22: empty content[] and all-empty text parts are not successful text
  // output: the model would see a blank tool result as if it had one.
  return { rawText: null, outputIsText: false }
}

async function contextReply(scope, name, nativeId) {
  const output = { hookSpecificOutput: { hookEventName: name } }
  if (!scope) return output
  const cycle = await mod.runWorkingSetContextCycle(
    scope,
    canonicalEventId(name, nativeId)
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
  const result = textResult(event.tool_response)
  const toolName = asString(event.tool_name ?? event.toolName) ?? ''
  const cycle = await mod.runWorkingSetToolCycle({
    scope,
    turnId: asString(event.turn_id ?? event.turnId),
    eventId: resultEventId(event, toolName),
    toolName,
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
  // Redirect all diagnostic logging to stderr so stdout carries only the
  // JSON hook response (critical when this runner is invoked by a CLI hook
  // whose stdout is parsed as structured output).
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
      typeof mod.handlePostToolUseEvent === 'function' || hasWorkingSet
  }[noDecisionEvent]
  if (noDecisionEvent && !handled) {
    await writeStdout('{}')
    return
  }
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
  // Handler chain: execute.before-style handleHookEvent takes precedence, then
  // the Claude handleClaudeHookEvent alias, falling back to the default export.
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
  if (['PreToolUse', 'Stop', 'SubagentStop'].includes(name)) {
    if (typeof handler === 'function') {
      const out = await handler(event)
      await mod.addHookRules?.(HARNESS, name, event, out)
      await writeStdout(JSON.stringify(out))
      await mod.hookReplyWritten?.()
      return
    }
    if (name === 'Stop' && typeof event.transcript === 'string') {
      await onTurnEnd({ role: 'assistant', content: event.transcript })
    }
    const missingHandlerMsg =
      'NeuroStrata plugin bundle has no hook handler; reinstall with neurostrata-mcp hooks install'
    if (name === 'PreToolUse') {
      await writeStdout(
        JSON.stringify({
          hookSpecificOutput: {
            hookEventName: 'PreToolUse',
            permissionDecision: 'deny',
            permissionDecisionReason: missingHandlerMsg
          }
        })
      )
      return
    }
    await writeStdout(
      JSON.stringify({ continue: true, systemMessage: missingHandlerMsg })
    )
    return
  }
  let out
  const startedAt = performance.now()
  // A start's report resets the rules record even when this hook's own call
  // is lost. The plugin reports ends and compactions, so this runner must not;
  // the empty environment keeps the start from taking over another session.
  const lifecycleText =
    name === 'SessionStart'
      ? ((await mod.lifecycleHookStep?.(name, event, {}).catch(() => '')) ?? '')
      : ''
  if (name === 'SessionStart') {
    out = await contextReply(
      workingSetScope(projectDir, event),
      name,
      event.event_id ?? event.eventId ?? event.id
    )
  } else if (name === 'UserPromptSubmit') {
    const scope = workingSetScope(projectDir, event)
    const output = { hookSpecificOutput: { hookEventName: name } }
    if (scope) {
      const cycle = await mod.runWorkingSetPromptCycle({
        scope,
        promptText: asString(event.prompt) ?? '',
        turnId: asString(event.turn_id ?? event.turnId),
        eventId: canonicalEventId(
          name,
          event.event_id ?? event.eventId ?? event.id
        )
      })
      const text = await mod.workingSetInjection(scope, cycle, {
        subagent: isSubagent(event)
      })
      if (text) {
        output.hookSpecificOutput.additionalContext = text
      }
    }
    out = output
  } else if (name === 'PostToolUse') {
    out = await postToolUseReply(projectDir, event)
  } else {
    out = noOpReply(name)
  }
  if (lifecycleText) {
    const target = out.hookSpecificOutput
    target.additionalContext = target.additionalContext
      ? `${target.additionalContext}\n${lifecycleText}`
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
