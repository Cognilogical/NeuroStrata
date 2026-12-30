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

const HARNESS = 'kiro'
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

function cliArg(name) {
  const argv = process.argv.slice(2)
  const flag = `--${name}`
  const prefix = `${flag}=`
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i]
    if (arg === flag) {
      const next = argv[i + 1]
      if (
        typeof next === 'string' &&
        next.length > 0 &&
        !next.startsWith('--')
      ) {
        return next
      }
      return undefined
    }
    if (typeof arg === 'string' && arg.startsWith(prefix)) {
      const value = arg.slice(prefix.length)
      return value.length > 0 ? value : undefined
    }
  }
  return undefined
}

function eventName(event) {
  return (
    cliArg('event') ??
    asString(process.env.NEUROSTRATA_HOOK_EVENT) ??
    asString(event?.hook_event_name) ??
    asString(event?.trigger) ??
    asString(event?.eventName) ??
    'preToolUse'
  )
}

function sessionIdOf(event) {
  return asString(event?.session_id) ?? asString(event?.sessionId)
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
  return id ? `kiro:${name}:${id}` : undefined
}

function normalizeKiroTool(event) {
  const rawName =
    asString(event?.tool_name) ??
    asString(event?.toolName) ??
    asString(event?.name) ??
    ''
  const rawInput = asRecord(
    event?.tool_input ?? event?.toolInput ?? event?.input ?? event?.args
  )
  const lower = rawName.toLowerCase()
  if (lower === 'execute_bash' || lower === 'shell') {
    const cmd = asString(rawInput.command) ?? asString(rawInput.cmd)
    return {
      toolName: 'bash',
      toolInput: { ...rawInput, ...(cmd ? { command: cmd } : {}) }
    }
  }
  if (lower === 'fs_write') {
    const fp = asString(rawInput.path) ?? asString(rawInput.file_path)
    return {
      toolName: 'write_file',
      toolInput: { ...rawInput, ...(fp ? { path: fp } : {}) }
    }
  }
  if (lower === 'fs_read') {
    const fp = asString(rawInput.path) ?? asString(rawInput.file_path)
    return {
      toolName: 'read_file',
      toolInput: { ...rawInput, ...(fp ? { path: fp } : {}) }
    }
  }
  return { toolName: rawName, toolInput: { ...rawInput } }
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

  const handler =
    plugin.handleHookEvent ?? plugin.handleClaudeHookEvent ?? plugin
  const sessionId = sessionIdOf(event)

  if (lower === 'pretooluse') {
    const { toolName, toolInput } = normalizeKiroTool(event)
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
      const reason =
        asString(hook.permissionDecisionReason) ??
        'Blocked by NeuroStrata guard'
      // Kiro CLI preToolUse protocol: exit code 2 explicitly blocks the tool
      // and forwards stderr back to the agent.
      process.stderr.write(`${reason}\n`)
      process.exitCode = 2
      return
    }
    const ctx = asString(hook.additionalContext)
    if (ctx) {
      await writeStdout(`${ctx}\n`)
    }
    await mod.hookReplyWritten?.()
    return
  }

  if (lower === 'agentspawn' || lower === 'sessionstart') {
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
        canonicalEventId('agentSpawn', event.event_id ?? event.id)
      )
      frameText =
        (await mod.workingSetInjection(scope, cycle, {
          sessionStart: true,
          subagent: isSubagentEvent(event)
        })) ?? ''
    }
    const combined = [frameText, lifecycleText].filter(Boolean).join('\n\n')
    if (combined) await writeStdout(`${combined}\n`)
    await mod.hookReplyWritten?.()
    return
  }

  if (lower === 'posttooluse') {
    const scope = hasWorkingSet ? workingSetScope(projectDir, event) : null
    if (scope) {
      const { toolName, toolInput } = normalizeKiroTool(event)
      const rawOutput =
        typeof event.tool_response === 'string'
          ? event.tool_response.slice(0, 16384)
          : null
      const cycle = await mod.runWorkingSetToolCycle({
        scope,
        turnId: asString(event.turn_id ?? event.turnId),
        eventId: canonicalEventId(
          'postToolUse',
          event.tool_use_id ?? event.toolUseId ?? event.id
        ),
        toolName,
        toolInput,
        rawText: rawOutput,
        outputIsText: rawOutput !== null,
        isError: event.is_error === true || Boolean(event.error),
        advanceTurn: false,
        subagent: isSubagentEvent(event)
      })
      const text = await mod.workingSetInjection(scope, cycle, {
        subagent: isSubagentEvent(event)
      })
      if (text) await writeStdout(`${text}\n`)
    }
    await mod.hookReplyWritten?.()
    return
  }

  if (lower === 'stop' || lower === 'agentstop') {
    const reply = await handler({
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
    if (reply && typeof reply === 'object' && reply.decision === 'block') {
      await writeStdout(
        JSON.stringify({
          decision: 'block',
          reason:
            asString(reply.reason) ??
            'NeuroStrata task gate requires attention before stopping.'
        })
      )
    } else {
      await writeStdout('{}')
    }
    await mod.hookReplyWritten?.()
    return
  }

  await writeStdout('{}')
}

main().catch(async (err) => {
  const reason = String(err)
  process.stderr.write(`NeuroStrata hook runner failed: ${reason}\n`)
  const failed = (failedEventName ?? 'preToolUse').toLowerCase()
  if (failed === 'pretooluse') {
    process.exitCode = 2
    return
  }
  await writeStdout('{}')
})
