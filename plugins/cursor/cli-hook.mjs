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
import * as mod from './dist/index.js'

const HARNESS = 'cursor'
const RUNNER_DIR = dirname(fileURLToPath(import.meta.url))
const hasWorkingSet = typeof mod.WORKING_SET_FRAME_OPEN === 'string'
let failedEventName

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

function eventName(event) {
  return (
    asString(event?.hook_event_name) ??
    asString(event?.hookEventName) ??
    asString(process.env.NEUROSTRATA_HOOK_EVENT) ??
    'preToolUse'
  )
}

function sessionIdOf(event) {
  return (
    asString(event?.session_id) ??
    asString(event?.sessionId) ??
    asString(event?.conversation_id)
  )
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
  return id ? `cursor:${name}:${id}` : undefined
}

function normalizeCursorToolCall(event, rawEventName) {
  const lower = rawEventName.toLowerCase()
  const rawInput = event?.tool_input ?? event?.toolInput ?? event?.input ?? {}
  if (lower === 'beforeshellexecution' || lower === 'aftershellexecution') {
    const cmd = asString(event?.command) ?? asString(asRecord(rawInput).command)
    return {
      toolName: 'bash',
      toolInput: { ...asRecord(rawInput), ...(cmd ? { command: cmd } : {}) }
    }
  }
  if (lower === 'beforereadfile') {
    const fp =
      asString(event?.file_path) ?? asString(asRecord(rawInput).file_path)
    return {
      toolName: 'read_file',
      toolInput: { ...asRecord(rawInput), ...(fp ? { file_path: fp } : {}) }
    }
  }
  if (lower === 'afterfileedit') {
    const fp =
      asString(event?.file_path) ?? asString(asRecord(rawInput).file_path)
    return {
      toolName: 'edit_file',
      toolInput: { ...asRecord(rawInput), ...(fp ? { file_path: fp } : {}) }
    }
  }
  const toolName =
    asString(event?.tool_name) ??
    asString(event?.toolName) ??
    asString(event?.name) ??
    ''
  return {
    toolName,
    toolInput:
      rawInput !== null &&
      typeof rawInput === 'object' &&
      !Array.isArray(rawInput)
        ? { ...rawInput }
        : rawInput
  }
}

function textOutput(value) {
  if (typeof value === 'string') {
    return { rawText: value.slice(0, 16384), outputIsText: true }
  }
  if (value && typeof value === 'object' && typeof value.output === 'string') {
    return { rawText: value.output.slice(0, 16384), outputIsText: true }
  }
  return { rawText: null, outputIsText: false }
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

  failedEventName = eventName(event)
  const lower = failedEventName.toLowerCase()
  const projectDir = resolveHookProjectDir(HARNESS, event)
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
  // No waitForStartingDaemon: Cursor's own hook limit can be 5 s.
  const startedAt = performance.now()

  const handler =
    plugin.handleHookEvent ?? plugin.handleClaudeHookEvent ?? plugin
  const sessionId = sessionIdOf(event)
  let out = {}

  if (
    lower === 'pretooluse' ||
    lower === 'beforeshellexecution' ||
    lower === 'beforereadfile' ||
    lower === 'beforemcpexecution'
  ) {
    const { toolName, toolInput } = normalizeCursorToolCall(
      event,
      failedEventName
    )
    const inputBefore =
      toolInput !== null && typeof toolInput === 'object'
        ? JSON.stringify(toolInput)
        : undefined
    const reply = await handler({
      ...event,
      hook_event_name: 'PreToolUse',
      session_id: sessionId,
      tool_name: toolName,
      tool_input: toolInput,
      cwd: projectDir
    })
    const hook = reply?.hookSpecificOutput ?? {}
    if (hook.permissionDecision === 'deny') {
      out = {
        permission: 'deny',
        agent_message:
          asString(hook.permissionDecisionReason) ??
          'Blocked by NeuroStrata guard'
      }
    } else {
      const updated = hook.updatedInput
      const changed =
        updated !== undefined &&
        inputBefore !== undefined &&
        JSON.stringify(updated) !== inputBefore
      out = {
        permission: 'allow',
        ...(asString(hook.additionalContext)
          ? { agent_message: hook.additionalContext }
          : {}),
        ...(changed ? { updated_input: updated } : {})
      }
    }
  } else if (
    lower === 'posttooluse' ||
    lower === 'aftershellexecution' ||
    lower === 'afterfileedit' ||
    lower === 'aftermcpexecution'
  ) {
    let text = ''
    const scope = hasWorkingSet ? workingSetScope(projectDir, event) : null
    if (scope) {
      const { toolName, toolInput } = normalizeCursorToolCall(
        event,
        failedEventName
      )
      const tr = textOutput(event.tool_output ?? event.tool_response)
      const cycle = await mod.runWorkingSetToolCycle({
        scope,
        turnId: asString(event.turn_id ?? event.turnId),
        eventId: canonicalEventId(
          'postToolUse',
          event.tool_use_id ?? event.toolUseId ?? event.id
        ),
        toolName,
        toolInput: asRecord(toolInput),
        rawText: tr.rawText,
        outputIsText: tr.outputIsText,
        isError:
          event.is_error === true ||
          event.tool_output?.success === false ||
          Boolean(event.error),
        advanceTurn: false,
        // Cursor shows the text of postToolUse only; the others would use up
        // what the next postToolUse still has to show.
        subagent: lower !== 'posttooluse' || isSubagentEvent(event)
      })
      if (lower === 'posttooluse')
        text =
          (await mod.workingSetInjection(scope, cycle, {
            subagent: isSubagentEvent(event)
          })) ?? ''
    }
    if (lower === 'posttooluse')
      text =
        (await mod.withHookRules?.(
          HARNESS,
          'PostToolUse',
          { ...event, session_id: sessionId },
          text
        )) ?? text
    if (text) out = { additional_context: text }
  } else if (lower === 'sessionstart') {
    const lifecycleText =
      typeof mod.lifecycleHookStep === 'function'
        ? await mod
            .lifecycleHookStep(
              'SessionStart',
              {
                ...event,
                hook_event_name: 'SessionStart',
                session_id: sessionId,
                cwd: projectDir
              },
              process.env
            )
            .catch(() => '')
        : ''
    let frameText = ''
    const scope = hasWorkingSet ? workingSetScope(projectDir, event) : null
    if (scope) {
      const cycle = await mod.runWorkingSetContextCycle(
        scope,
        canonicalEventId('sessionStart', event.event_id ?? event.id),
        false
      )
      // `subagent`: not recorded as sent.
      frameText =
        (await mod.workingSetInjection(scope, cycle, {
          sessionStart: true,
          subagent: true
        })) ?? ''
    }
    const text = [frameText, lifecycleText].filter(Boolean).join('\n\n')
    // Cursor can drop this text (a known bug of its own), so nothing in it is
    // recorded as shown, the rules go out without a session, and the first
    // postToolUse sends it all again.
    const combined =
      (await mod.withHookRules?.(
        HARNESS,
        'SessionStart',
        { source: 'startup' },
        text,
        startedAt
      )) ?? text
    if (combined) out = { additional_context: combined }
  } else if (lower === 'beforesubmitprompt') {
    const scope = hasWorkingSet ? workingSetScope(projectDir, event) : null
    if (scope) {
      const promptText = asString(event.prompt) ?? ''
      // Cursor shows no text of this hook; the next postToolUse brings it.
      await mod.runWorkingSetPromptCycle({
        scope,
        promptText,
        turnId: asString(event.turn_id ?? event.turnId),
        eventId: canonicalEventId(
          'beforeSubmitPrompt',
          event.event_id ?? event.id
        )
      })
    }
  } else if (lower === 'sessionend' || lower === 'precompact') {
    const canonical = lower === 'precompact' ? 'PreCompact' : 'SessionEnd'
    if (typeof mod.lifecycleHookStep === 'function') {
      await mod
        .lifecycleHookStep(
          canonical,
          {
            ...event,
            hook_event_name: canonical,
            session_id: sessionId,
            cwd: projectDir
          },
          process.env
        )
        .catch(() => '')
    }
    out = {}
  } else if (lower === 'stop') {
    await handler({
      ...event,
      hook_event_name: 'Stop',
      session_id: sessionId,
      cwd: projectDir
    })
    const scope = hasWorkingSet ? workingSetScope(projectDir, event) : null
    if (scope) {
      await mod.runWorkingSetTurnBoundary(
        scope,
        canonicalEventId('stop', event.turn_id ?? event.event_id ?? event.id),
        asString(event.turn_id ?? event.turnId),
        true
      )
    }
    out = {}
  }

  await writeStdout(JSON.stringify(out))
  await mod.hookReplyWritten?.()
}

main().catch(async (err) => {
  const reason = String(err)
  process.stderr.write(reason + '\n')
  const failed = (failedEventName ?? 'preToolUse').toLowerCase()
  if (
    failed === 'pretooluse' ||
    failed === 'beforeshellexecution' ||
    failed === 'beforemcpexecution' ||
    failed === 'beforereadfile'
  ) {
    await writeStdout(
      JSON.stringify({
        permission: 'deny',
        agent_message: `NeuroStrata hook runner failed: ${reason}`
      })
    )
    return
  }
  await writeStdout('{}')
})
