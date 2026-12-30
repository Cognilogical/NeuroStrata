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
  let promptSourceKey = null
  let cmdSourceKey = null
  let pathSourceKey = null

  if (
    lower === 'execute_bash' ||
    lower === 'shell' ||
    lower === 'execute_pwsh'
  ) {
    if (typeof rawInput.command === 'string') cmdSourceKey = 'command'
    else if (typeof rawInput.cmd === 'string') cmdSourceKey = 'cmd'
    else if (typeof rawInput.script === 'string') cmdSourceKey = 'script'
    const cmd =
      asString(rawInput.command) ??
      asString(rawInput.cmd) ??
      asString(rawInput.script)
    return {
      toolName: 'bash',
      toolInput: { ...rawInput, ...(cmd ? { command: cmd } : {}) },
      rawInput,
      promptSourceKey,
      cmdSourceKey,
      pathSourceKey
    }
  }

  if (
    lower === 'fs_write' ||
    lower === 'delete_file' ||
    lower === 'fs_append' ||
    lower === 'str_replace' ||
    lower === 'fs_read' ||
    lower === 'read_file'
  ) {
    const pathKeys = [
      'path',
      'file_path',
      'filePath',
      'target_file',
      'filename'
    ]
    for (const key of pathKeys) {
      if (typeof rawInput[key] === 'string' && rawInput[key].length > 0) {
        pathSourceKey = key
        break
      }
    }
    const fp = pathSourceKey ? rawInput[pathSourceKey] : undefined
    const toolName =
      lower === 'fs_write' || lower === 'delete_file'
        ? 'write_file'
        : lower === 'fs_append' || lower === 'str_replace'
          ? 'edit_file'
          : 'read_file'
    return {
      toolName,
      toolInput: { ...rawInput, ...(fp ? { path: fp } : {}) },
      rawInput,
      promptSourceKey,
      cmdSourceKey,
      pathSourceKey
    }
  }
  if (
    lower === 'use_subagent' ||
    lower === 'invoke_sub_agent' ||
    lower === 'invoke_subagent'
  ) {
    if (typeof rawInput.prompt === 'string') promptSourceKey = 'prompt'
    else if (typeof rawInput.task === 'string') promptSourceKey = 'task'
    else if (typeof rawInput.query === 'string') promptSourceKey = 'query'
    else if (typeof rawInput.instructions === 'string')
      promptSourceKey = 'instructions'
    const prompt =
      promptSourceKey !== null ? rawInput[promptSourceKey] : undefined
    return {
      toolName: 'subagent',
      toolInput: {
        ...rawInput,
        ...(typeof prompt === 'string' ? { prompt } : {})
      },
      rawInput,
      promptSourceKey,
      cmdSourceKey,
      pathSourceKey
    }
  }
  return {
    toolName: rawName,
    toolInput: { ...rawInput },
    rawInput,
    promptSourceKey,
    cmdSourceKey,
    pathSourceKey
  }
}

// The working-set frame, as far as Kiro's limit leaves room below the rules.
function frameOf(scope, cycle, event, sessionStart) {
  if (!cycle) return undefined
  const subagent = isSubagentEvent(event)
  return (fits) =>
    mod.workingSetInjection(scope, cycle, { sessionStart, subagent, fits })
}

async function textWithRules(name, event, startedAt, more) {
  return (
    (await mod.withHookRules?.(HARNESS, name, event, '', startedAt, more)) ??
    [await more.frame?.(), more.note].filter(Boolean).join('\n\n')
  )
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
  if (lower === 'postcompact') event.source = 'compact'
  const start = ['agentspawn', 'sessionstart', 'postcompact'].includes(lower)
  if (start) await mod.waitForStartingDaemon?.(HARNESS, 'SessionStart', event)
  const startedAt = performance.now()

  if (lower === 'pretooluse') {
    const {
      toolName,
      toolInput,
      rawInput,
      promptSourceKey,
      cmdSourceKey,
      pathSourceKey
    } = normalizeKiroTool(event)
    const reply = await handler({
      ...event,
      hook_event_name: 'PreToolUse',
      session_id: sessionId,
      tool_name: toolName,
      tool_input: toolInput,
      cwd: projectDir,
      // Kiro PreToolUse allow replies cannot carry additionalContext; mark
      // recall as dropped so core delivers file-touch recall on PostToolUse.
      recall_dropped: true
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
    const updatedInput =
      hook.updatedInput && typeof hook.updatedInput === 'object'
        ? hook.updatedInput
        : null
    let mappedUpdatedInput = null
    if (updatedInput) {
      const mapped = { ...rawInput }
      for (const [key, value] of Object.entries(updatedInput)) {
        if (key === 'prompt') {
          if (promptSourceKey) {
            mapped[promptSourceKey] = value
          } else if (rawInput.prompt !== undefined) {
            mapped.prompt = value
          } else {
            // no prompt field existed natively; skip synthetic prompt
          }
          continue
        }
        if (key === 'command') {
          if (cmdSourceKey) {
            mapped[cmdSourceKey] = value
          } else if (rawInput.command !== undefined) {
            mapped.command = value
          } else {
            // synthetic command normalization (e.g. from script/cmd absent) - skip if not native
          }
          continue
        }
        if (key === 'path') {
          if (rawInput.path !== undefined) {
            mapped.path = value
          } else if (pathSourceKey) {
            if (value !== rawInput[pathSourceKey]) {
              mapped[pathSourceKey] = value
            }
            // Never emit a synthetic path key when the native key was different.
          } else {
            // no native path field; skip synthetic path
          }
          continue
        }
        mapped[key] = value
      }
      // Exclude synthetic normalization keys that did not change / were not native.
      // If we added command/prompt only for core normalization and the native key
      // was different, the mapping above wrote to the native key; remove synthetic
      // keys that weren't present natively.
      if (
        promptSourceKey &&
        promptSourceKey !== 'prompt' &&
        rawInput.prompt === undefined
      ) {
        delete mapped.prompt
      }
      if (
        cmdSourceKey &&
        cmdSourceKey !== 'command' &&
        rawInput.command === undefined
      ) {
        delete mapped.command
      }

      const changed =
        Object.keys(mapped).some(
          (k) => JSON.stringify(mapped[k]) !== JSON.stringify(rawInput[k])
        ) || Object.keys(rawInput).some((k) => !(k in mapped))
      if (changed) {
        mappedUpdatedInput = mapped
      }
    }

    if (mappedUpdatedInput) {
      await writeStdout(
        `${JSON.stringify({
          hookSpecificOutput: {
            permissionDecision: 'allow',
            updatedInput: mappedUpdatedInput
          }
        })}\n`
      )
    }
    await mod.hookReplyWritten?.()
    return
  }

  if (start) {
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
    const scope = hasWorkingSet ? workingSetScope(projectDir, event) : null
    const cycle =
      scope &&
      (await mod.runWorkingSetContextCycle(
        scope,
        canonicalEventId('agentSpawn', event.event_id ?? event.id),
        false
      ))
    const written = (text) => `${text}\n`
    const text = await textWithRules('SessionStart', event, startedAt, {
      note: lifecycleText,
      frame: frameOf(scope, cycle, event, true),
      written
    })
    if (text) await writeStdout(written(text))
    await mod.hookReplyWritten?.()
    return
  }

  if (lower === 'posttooluse') {
    let cycle = null
    const scope = hasWorkingSet ? workingSetScope(projectDir, event) : null
    if (scope) {
      const { toolName, toolInput } = normalizeKiroTool(event)
      const rawOutput =
        typeof event.tool_response === 'string'
          ? event.tool_response.slice(0, 16384)
          : null
      cycle = await mod.runWorkingSetToolCycle({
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
        // `frameOf` records the frame, if there is room for it.
        subagent: true
      })
    }
    const written = (text) =>
      `${JSON.stringify({
        hookSpecificOutput: {
          hookEventName: 'PostToolUse',
          additionalContext: text
        }
      })}\n`
    const text = await textWithRules('PostToolUse', event, undefined, {
      frame: frameOf(scope, cycle, event, false),
      written
    })
    if (text) await writeStdout(written(text))
    await mod.hookReplyWritten?.()
    return
  }

  if (lower === 'stop' || lower === 'agentstop') {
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
    await writeStdout('{}')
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
