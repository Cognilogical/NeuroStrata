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

const HARNESS = 'muse'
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

function eventName(event) {
  return (
    asString(event?.hook_event_name) ??
    asString(event?.hookEventName) ??
    asString(event?.eventName) ??
    asString(process.env.NEUROSTRATA_HOOK_EVENT) ??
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
  return id ? `muse:${name}:${id}` : undefined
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
  // On a resume the new start text replaces the old one, so all of it is due.
  if (failedEventName === 'SessionStart' && event.source === 'resume')
    event.source = 'startup'
  if (failedEventName === 'SubagentStart') {
    // Muse's own helper, which only decides on reminders after each prompt.
    if (event.subagent_id === 'goal-reminder') {
      await writeStdout('{}')
      return
    }
  }
  // `subagent_id` can name a kind of agent, `child_session_id` one agent.
  if (event.subagent_id) event.agent_id ??= event.child_session_id
  currentEvent = event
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

  const handler =
    plugin.handleHookEvent ?? plugin.handleClaudeHookEvent ?? plugin
  const name = failedEventName
  let out = {}

  await mod.waitForStartingDaemon?.(HARNESS, name, event)
  const startedAt = performance.now()
  const lifecycleText =
    typeof mod.lifecycleHookStep === 'function'
      ? await mod.lifecycleHookStep(name, event, process.env).catch(() => '')
      : ''

  // Muse Code's limit counts all that is written.
  const withText = (text) => ({
    hookSpecificOutput: {
      hookEventName: name,
      ...(text ? { additionalContext: text } : {})
    }
  })
  const written = (text) =>
    JSON.stringify({
      hookSpecificOutput: { hookEventName: name, additionalContext: text }
    })
  // Muse Code is not known to show the model a PreToolUse text.
  if (name === 'PreToolUse') {
    out = await handler(event)
  } else if (name === 'SessionStart') {
    const scope = hasWorkingSet ? workingSetScope(projectDir, event) : null
    const cycle =
      scope &&
      (await mod.runWorkingSetContextCycle(
        scope,
        canonicalEventId(name, event.event_id ?? event.id),
        false
      ))
    const frame = async (fits) =>
      cycle
        ? mod.workingSetInjection(scope, cycle, {
            sessionStart: true,
            subagent: isSubagentEvent(currentEvent),
            fits
          })
        : ''
    const more = { note: lifecycleText, frame, written }
    const text =
      (await mod.withHookRules?.(HARNESS, name, event, '', startedAt, more)) ??
      [await frame(), lifecycleText].filter(Boolean).join('\n')
    out = withText(text)
  } else if (name === 'PostToolUse') {
    let cycle
    const scope = hasWorkingSet ? workingSetScope(projectDir, event) : null
    if (scope) {
      const rawText =
        typeof event.tool_response === 'string'
          ? event.tool_response.slice(0, 16384)
          : null
      cycle = await mod.runWorkingSetToolCycle({
        scope,
        turnId: asString(event.turn_id ?? event.turnId),
        eventId: canonicalEventId(
          name,
          event.tool_use_id ?? event.toolUseId ?? event.id
        ),
        toolName: asString(event.tool_name ?? event.toolName) ?? '',
        toolInput: event.tool_input ?? event.toolInput ?? {},
        rawText,
        outputIsText: rawText !== null,
        isError: event.is_error === true || Boolean(event.error),
        advanceTurn: false,
        // `frame` records it, if there is room.
        subagent: true
      })
    }
    const frame = async (fits) =>
      cycle
        ? mod.workingSetInjection(scope, cycle, {
            subagent: isSubagentEvent(event),
            fits
          })
        : ''
    const more = { frame, written }
    out = withText(
      (await mod.withHookRules?.(HARNESS, name, event, '', startedAt, more)) ??
        (await frame())
    )
  } else if (name === 'Stop') {
    await handler({
      ...event,
      hook_event_name: 'Stop',
      session_id: asString(event?.session_id ?? event?.sessionId),
      cwd: projectDir
    })
    const scope = hasWorkingSet ? workingSetScope(projectDir, event) : null
    if (scope) {
      await mod.runWorkingSetTurnBoundary(
        scope,
        canonicalEventId(name, event.turn_id ?? event.event_id ?? event.id),
        asString(event.turn_id ?? event.turnId),
        true
      )
    }
    out = {}
  } else if (name === 'SubagentStart') {
    const brief =
      (await handler(event))?.hookSpecificOutput?.additionalContext ?? ''
    out = withText(
      (await mod.withHookRules?.(HARNESS, name, event, brief, startedAt, {
        written
      })) ?? brief
    )
  } else {
    out = {}
  }

  await writeStdout(JSON.stringify(out))
  await mod.hookReplyWritten?.()
}

main().catch(async (err) => {
  const reason = String(err)
  process.stderr.write(reason + '\n')
  const failed = (failedEventName ?? 'PreToolUse').toLowerCase()
  if (failed === 'stop') {
    await writeStdout('{}')
    process.exitCode = 2
    return
  }
  if (failed !== 'pretooluse') {
    await writeStdout('{}')
    return
  }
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
