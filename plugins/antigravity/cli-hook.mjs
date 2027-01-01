#!/usr/bin/env node
import { createHash } from 'node:crypto'
import { readFileSync, realpathSync } from 'node:fs'
import { dirname } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import plugin, {
  initialize,
  isSubagentEvent,
  readHarnessConfig,
  resolveHookProjectDir,
  usableNamespace
} from './dist/index.js'
import * as mod from './dist/index.js'

const HARNESS = 'antigravity'
const RUNNER_DIR = dirname(fileURLToPath(import.meta.url))

const hasWorkingSet = typeof mod.WORKING_SET_FRAME_OPEN === 'string'
let failedEventName
let currentEvent = null

const writeStdout = (text) =>
  new Promise((resolve, reject) => {
    process.stdout.write(text, (err) => (err ? reject(err) : resolve()))
  })

function asString(value) {
  return typeof value === 'string' && value.length > 0 ? value : undefined
}

function asRecord(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? value
    : {}
}

function isSubagent(event) {
  return isSubagentEvent(event)
}

function eventName(event) {
  return (
    asString(event?.hookEventName) ??
    asString(event?.hook_event_name) ??
    asString(event?.eventName) ??
    asString(process.env.NEUROSTRATA_HOOK_EVENT) ??
    'PreToolUse'
  )
}

function sessionIdOf(event) {
  return (
    asString(event?.conversationId) ??
    asString(event?.sessionId) ??
    asString(event?.session_id)
  )
}

function projectDirOf(event) {
  const cwd =
    asString(event?.cwd) ??
    (Array.isArray(event?.workspacePaths)
      ? asString(event.workspacePaths[0])
      : undefined)
  if (cwd) {
    return resolveHookProjectDir(HARNESS, { ...event, cwd })
  }
  return resolveHookProjectDir(HARNESS, event)
}

function workingSetScope(projectDir, event) {
  const sessionId = sessionIdOf(event)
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
  return id ? `antigravity:${name}:${id}` : undefined
}

function stepEventId(name, event) {
  const toolCallId = asString(event?.toolCall?.id)
  if (toolCallId) return canonicalEventId(name, toolCallId)
  if (typeof event?.stepIdx === 'number') {
    return canonicalEventId(name, `step-${event.stepIdx}`)
  }
  if (typeof event?.invocationNum === 'number') {
    return canonicalEventId(
      name,
      `inv-${event.initialNumSteps ?? 0}-${event.invocationNum}`
    )
  }
  if (typeof event?.executionNum === 'number') {
    return canonicalEventId(name, `exec-${event.executionNum}`)
  }
  return canonicalEventId(name, event?.eventId ?? event?.event_id ?? event?.id)
}

// The id fields core reads, from Antigravity's own names.
function coreEvent(event) {
  return { ...event, session_id: sessionIdOf(event) }
}

function injectStepsReply(text) {
  if (!text) return {}
  return {
    injectSteps: [
      {
        systemMessage: {
          systemMessage: text
        }
      }
    ]
  }
}

// Antigravity calls the tools of a large MCP server through this one tool.
const MCP_CALL = 'call_mcp_tool'

// With `Arguments` of another type there is nothing to put a session id into:
// such a call stays as it is. The guard allows our own tools in any case.
function isOwnMcpCall(name, args) {
  return (
    name === MCP_CALL &&
    args.ServerName === 'neurostrata' &&
    /^neurostrata_\w+$/.test(args.ToolName) &&
    (args.Arguments === undefined ||
      asRecord(args.Arguments) === args.Arguments)
  )
}

function isForeignMcpCall(event) {
  const { name, args } = asRecord(event?.toolCall)
  return name === MCP_CALL && !isOwnMcpCall(name, asRecord(args))
}

// Normalize Antigravity's tool names and PascalCase args to the canonical
// shapes core and the daemon's Lean4 shell-exemption kernel expect, while
// recording how any injected/stamped keys map back into Antigravity's
// `overwrite` object.
function normalizeAntigravityToolCall(event) {
  const toolCall = asRecord(event?.toolCall)
  const nativeName =
    asString(toolCall.name) ??
    asString(event?.tool_name) ??
    asString(event?.toolName) ??
    ''
  const nativeArgs = asRecord(
    toolCall.args ?? event?.tool_input ?? event?.toolInput ?? event?.args
  )
  const args = { ...nativeArgs }
  let coreToolName = nativeName
  let promptSourceKey = null

  if (isOwnMcpCall(nativeName, nativeArgs)) {
    coreToolName = nativeArgs.ToolName
    return {
      nativeName,
      nativeArgs,
      coreToolName,
      coreArgs: { ...asRecord(nativeArgs.Arguments) },
      promptSourceKey
    }
  }
  if (nativeName === 'run_command') {
    coreToolName = 'bash'
    const cmd =
      asString(nativeArgs.CommandLine) ??
      asString(nativeArgs.command) ??
      asString(nativeArgs.cmd)
    if (cmd !== undefined) {
      args.command = cmd
    }
  } else if (
    nativeName === 'read_file' ||
    nativeName === 'view_file' ||
    nativeName === 'write_file' ||
    nativeName === 'write_to_file' ||
    nativeName === 'edit_file' ||
    nativeName === 'replace_file_content' ||
    nativeName === 'multi_replace_file_content'
  ) {
    const filePath =
      asString(nativeArgs.Path) ??
      asString(nativeArgs.TargetFile) ??
      asString(nativeArgs.AbsolutePath) ??
      asString(nativeArgs.file_path) ??
      asString(nativeArgs.path)
    if (filePath !== undefined && args.path === undefined) {
      args.path = filePath
    }
  } else if (nativeName === 'invoke_subagent') {
    coreToolName = 'subagent'
    if (typeof nativeArgs.Prompt === 'string') {
      args.prompt = nativeArgs.Prompt
      promptSourceKey = 'Prompt'
    } else if (typeof nativeArgs.prompt === 'string') {
      promptSourceKey = 'prompt'
    }
  } else if (
    nativeName === 'mcp_t3-code_delegate_task' ||
    nativeName === 'delegate_task'
  ) {
    coreToolName = 'delegate_task'
    if (typeof nativeArgs.task === 'string') {
      args.prompt = nativeArgs.task
      promptSourceKey = 'task'
    } else if (typeof nativeArgs.prompt === 'string') {
      promptSourceKey = 'prompt'
    }
  }

  return {
    nativeName,
    nativeArgs,
    coreToolName,
    coreArgs: args,
    promptSourceKey
  }
}

export function buildOverwrite(nativeArgs, updatedInput, promptSourceKey) {
  if (!updatedInput || typeof updatedInput !== 'object') return undefined
  const overwrite = {}
  if (
    promptSourceKey &&
    typeof updatedInput.prompt === 'string' &&
    updatedInput.prompt !== nativeArgs[promptSourceKey]
  ) {
    overwrite[promptSourceKey] = updatedInput.prompt
  }
  if (
    nativeArgs.CommandLine !== undefined &&
    typeof updatedInput.command === 'string' &&
    updatedInput.command !== nativeArgs.CommandLine
  ) {
    overwrite.CommandLine = updatedInput.command
  }
  // Forward only keys that actually changed relative to the native args
  // (excluding synthetic normalization keys added by this runner).
  const syntheticKeys = new Set(
    promptSourceKey && promptSourceKey !== 'prompt' ? ['prompt'] : []
  )
  if (
    nativeArgs.CommandLine !== undefined &&
    nativeArgs.command === undefined
  ) {
    syntheticKeys.add('command')
  }
  if (
    (nativeArgs.Path !== undefined ||
      nativeArgs.TargetFile !== undefined ||
      nativeArgs.AbsolutePath !== undefined) &&
    nativeArgs.path === undefined
  ) {
    syntheticKeys.add('path')
  }
  for (const [key, value] of Object.entries(updatedInput)) {
    if (syntheticKeys.has(key)) continue
    if (JSON.stringify(value) !== JSON.stringify(nativeArgs[key])) {
      overwrite[key] = value
    }
  }
  return Object.keys(overwrite).length > 0 ? overwrite : undefined
}

async function handlePreToolUse(handler, event, projectDir) {
  const { nativeName, nativeArgs, coreToolName, coreArgs, promptSourceKey } =
    normalizeAntigravityToolCall(event)
  const sessionId = sessionIdOf(event)
  const normalized = {
    hook_event_name: 'PreToolUse',
    tool_name: coreToolName,
    tool_input: coreArgs,
    session_id: sessionId,
    cwd: projectDir,
    // Antigravity's PreToolUse stdout schema (strict protojson) accepts only
    // decision/reason/permissionOverrides/overwrite — no additionalContext.
    // Mark recall_dropped so core does not burn file-touch delivery marks
    // before PostToolUse/PreInvocation deliver them.
    recall_dropped: true
  }
  const reply = await handler(normalized)
  const hook = reply?.hookSpecificOutput ?? {}
  if (hook.permissionDecision === 'deny') {
    return {
      decision: 'deny',
      reason:
        asString(hook.permissionDecisionReason) ??
        'Blocked by NeuroStrata guard'
    }
  }
  // Antigravity merges `overwrite` at the top level only, so `Arguments` goes
  // whole, also when core only removed a key.
  const own = isOwnMcpCall(nativeName, nativeArgs)
  const overwrite = buildOverwrite(
    nativeArgs,
    own && hook.updatedInput
      ? { Arguments: hook.updatedInput }
      : hook.updatedInput,
    promptSourceKey
  )
  return overwrite ? { decision: 'allow', overwrite } : { decision: 'allow' }
}

async function handleSessionStart(projectDir, event) {
  await mod.waitForStartingDaemon?.(HARNESS, 'SessionStart', event)
  const startedAt = performance.now()
  const sessionId = sessionIdOf(event)
  const normalizedEvent = {
    ...event,
    hook_event_name: 'SessionStart',
    session_id: sessionId,
    cwd: projectDir,
    transcript_path: asString(event?.transcriptPath)
  }
  const lifecycleText =
    typeof mod.lifecycleHookStep === 'function'
      ? await mod
          .lifecycleHookStep('SessionStart', normalizedEvent, process.env)
          .catch(() => '')
      : ''
  let frameText = ''
  if (hasWorkingSet) {
    const scope = workingSetScope(projectDir, event)
    if (scope) {
      const cycle = await mod.runWorkingSetContextCycle(
        scope,
        stepEventId('SessionStart', event)
      )
      frameText =
        (await mod.workingSetInjection(scope, cycle, {
          sessionStart: true,
          subagent: isSubagent(event)
        })) ?? ''
    }
  }
  const combined = [frameText, lifecycleText].filter(Boolean).join('\n\n')
  return injectStepsReply(
    (await mod.withHookRules?.(
      HARNESS,
      'SessionStart',
      coreEvent(event),
      combined,
      startedAt
    )) ?? combined
  )
}

async function handlePostToolUse(projectDir, event) {
  if (!hasWorkingSet) return {}
  const scope = workingSetScope(projectDir, event)
  if (!scope) return {}
  const { coreToolName, coreArgs } = normalizeAntigravityToolCall(event)
  await mod.runWorkingSetToolCycle({
    scope,
    turnId: asString(event?.turnId ?? event?.turn_id),
    eventId: stepEventId('PostToolUse', event),
    toolName: coreToolName,
    toolInput: coreArgs,
    rawText: null,
    outputIsText: false,
    isError: Boolean(event?.error),
    advanceTurn: false,
    // Not recorded as shown: the next PreInvocation does that.
    subagent: true
  })
  // Never set overwriteResult (would replace the tool output); the updated
  // working-set frame is delivered cleanly on the next PreInvocation.
  return {}
}

async function handlePreInvocation(projectDir, event) {
  if (!hasWorkingSet) return {}
  const scope = workingSetScope(projectDir, event)
  if (!scope) return {}
  const compacted = await mod.reportNewCheckpoint?.(coreEvent(event))
  // The first call of a turn is its prompt. A later one follows tool calls,
  // whose own hook shows the model nothing.
  const invocationNum =
    typeof event?.invocationNum === 'number' ? event.invocationNum : 0
  let cycle
  if (invocationNum === 0) {
    const promptText = asString(event?.lastUserInput) ?? ''
    cycle = await mod.runWorkingSetPromptCycle({
      scope,
      promptText,
      turnId: asString(event?.turnId ?? event?.turn_id),
      eventId: stepEventId('PreInvocation', event)
    })
  } else {
    cycle = await mod.runWorkingSetContextCycle(
      scope,
      stepEventId('PreInvocation', event)
    )
  }
  const text =
    (await mod.workingSetInjection(scope, cycle, {
      sessionStart: compacted,
      subagent: isSubagent(event)
    })) ?? ''
  return injectStepsReply(
    (await mod.withHookRules?.(
      HARNESS,
      invocationNum === 0 ? 'UserPromptSubmit' : 'PostToolUse',
      coreEvent(event),
      text
    )) ?? text
  )
}

async function handleStop(handler, projectDir, event) {
  const sessionId = sessionIdOf(event)
  const normalizedEvent = {
    ...event,
    hook_event_name: 'Stop',
    session_id: sessionId,
    cwd: projectDir,
    transcript_path: asString(event?.transcriptPath)
  }
  if (typeof handler === 'function') {
    await handler(normalizedEvent)
  }
  if (hasWorkingSet) {
    const scope = workingSetScope(projectDir, event)
    if (scope) {
      await mod.runWorkingSetTurnBoundary(
        scope,
        stepEventId('Stop', event),
        asString(event?.turnId ?? event?.turn_id),
        true
      )
    }
  }
  return {}
}

async function main() {
  // Redirect all diagnostic logs to stderr so stdout carries strictly valid
  // Antigravity protojson.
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

  failedEventName = eventName(event)
  currentEvent = event
  // Another server's: `{}` leaves it to Antigravity's own permissions. Before
  // anything that can fail, for a failure denies the call.
  if (isForeignMcpCall(event)) {
    await writeStdout('{}')
    return
  }
  const projectDir = projectDirOf(event)
  const namespace = usableNamespace(process.env.NEUROSTRATA_NAMESPACE)
  const envConfig = namespace ? { namespace } : {}

  await initialize({
    config: {
      ...envConfig,
      ...readHarnessConfig(HARNESS, projectDir, RUNNER_DIR)
    },
    perEventProcess: true,
    projectDir
  })
  mod.deferHookReplyConfirmation?.()

  const handler =
    plugin.handleHookEvent ?? plugin.handleClaudeHookEvent ?? plugin
  const name = failedEventName
  let out = {}

  if (name === 'PreToolUse') {
    out = await handlePreToolUse(handler, event, projectDir)
  } else if (name === 'SessionStart') {
    out = await handleSessionStart(projectDir, event)
  } else if (name === 'PostToolUse') {
    out = await handlePostToolUse(projectDir, event)
  } else if (name === 'PreInvocation') {
    out = await handlePreInvocation(projectDir, event)
  } else if (name === 'Stop') {
    out = await handleStop(handler, projectDir, event)
  } else {
    out = {}
  }

  await writeStdout(JSON.stringify(out))
  await mod.hookReplyWritten?.()
}

function isMainModule() {
  if (!process.argv[1]) return false
  try {
    return (
      realpathSync(fileURLToPath(import.meta.url)) ===
      realpathSync(process.argv[1])
    )
  } catch {
    return import.meta.url === pathToFileURL(process.argv[1]).href
  }
}

if (isMainModule())
  main().catch(async (err) => {
    const reason = String(err)
    process.stderr.write(reason + '\n')
    const failed = (failedEventName ?? 'PreToolUse').toLowerCase()
    if (failed === 'pretooluse') {
      await writeStdout(
        JSON.stringify({
          decision: 'deny',
          reason: `NeuroStrata hook runner failed: ${reason}`
        })
      )
      return
    }
    await writeStdout('{}')
  })
