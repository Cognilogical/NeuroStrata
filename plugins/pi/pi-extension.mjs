/**
 * Native Pi coding agent extension (`export default function (pi: ExtensionAPI)`).
 * Loaded via `.pi/extensions/neurostrata.js` and backed by `@neurostrata/plugin-core`.
 */

import { createHash } from 'node:crypto'
import { realpathSync } from 'node:fs'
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

const HARNESS = 'pi'
const RUNNER_DIR = dirname(fileURLToPath(import.meta.url))
const hasWorkingSet = typeof mod.WORKING_SET_FRAME_OPEN === 'string'

function asString(value) {
  return typeof value === 'string' && value.length > 0 ? value : undefined
}

function asRecord(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? value
    : {}
}

function sessionIdOf(event, ctx) {
  return (
    asString(event?.sessionId) ??
    asString(event?.session_id) ??
    asString(ctx?.sessionId) ??
    asString(ctx?.session_id) ??
    asString(ctx?.sessionManager?.getSessionId?.()) ??
    asString(ctx?.sessionManager?.sessionId)
  )
}

function projectDirOf(event, ctx) {
  const cwd =
    asString(event?.cwd) ??
    asString(ctx?.cwd) ??
    asString(ctx?.workspaceRoot) ??
    process.cwd()
  return resolveHookProjectDir(HARNESS, { cwd })
}

function canonicalEventId(name, nativeId) {
  const id = asString(nativeId)
  return id ? `pi:${name}:${id}` : undefined
}

function workingSetScope(projectDir, sessionId) {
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

export default function neurostrataPiExtension(pi, options = {}) {
  let initializedDir = null
  const extraConfig = asRecord(options)
  // Text of a session start, which Pi takes from no reply of that event.
  const startTexts = new Map()

  async function ensureInit(projectDir) {
    if (initializedDir === projectDir) return
    const namespace = usableNamespace(process.env.NEUROSTRATA_NAMESPACE)
    const envConfig = namespace ? { namespace } : {}
    await initialize({
      config: {
        ...envConfig,
        ...readHarnessConfig(HARNESS, projectDir, RUNNER_DIR),
        ...extraConfig
      },
      projectDir
    })
    initializedDir = projectDir
  }

  const handler =
    plugin.handleHookEvent ?? plugin.handleClaudeHookEvent ?? plugin

  pi.on('session_start', async (event, ctx) => {
    const projectDir = projectDirOf(event, ctx)
    await ensureInit(projectDir)
    const sessionId = sessionIdOf(event, ctx)
    await mod.waitForStartingDaemon?.(HARNESS, 'SessionStart', {
      source: event?.reason
    })
    const lifecycleText =
      typeof mod.lifecycleHookStep === 'function'
        ? await mod
            .lifecycleHookStep(
              'SessionStart',
              {
                ...asRecord(event),
                hook_event_name: 'SessionStart',
                session_id: sessionId,
                cwd: projectDir
              },
              process.env
            )
            .catch(() => '')
        : ''
    let frameText = ''
    if (hasWorkingSet) {
      const scope = workingSetScope(projectDir, sessionId)
      if (scope) {
        const cycle = await mod.runWorkingSetContextCycle(scope)
        frameText =
          (await mod.workingSetInjection(scope, cycle, {
            sessionStart: true,
            subagent: isSubagentEvent(asRecord(event))
          })) ?? ''
      }
    }
    startTexts.set(
      sessionId,
      [frameText, lifecycleText].filter(Boolean).join('\n\n')
    )
  })

  // Pi reads `message`, which stays in the conversation, and `systemPrompt`,
  // which it builds anew for each prompt: that one gets every rule each time.
  pi.on('before_agent_start', async (event, ctx) => {
    const projectDir = projectDirOf(event, ctx)
    await ensureInit(projectDir)
    const scope = hasWorkingSet
      ? workingSetScope(projectDir, sessionIdOf(event, ctx))
      : null
    const frame = (async () => {
      if (!scope) return ''
      const cycle = await mod.runWorkingSetPromptCycle({
        scope,
        promptText: asString(event?.prompt) ?? ''
      })
      const text = await mod.workingSetInjection(scope, cycle, {
        subagent: isSubagentEvent(asRecord(event))
      })
      // A frame with nothing but its header says nothing to the model.
      return mod.workingSetFrameHasContent?.(text) === false ? '' : text
    })()
    const rules = await mod.currentRulesBlock?.(
      mod.adapterStatus().namespace,
      projectDir,
      undefined,
      frame.catch(() => {})
    )
    // Of a start that the daemon answered only now.
    const sessionId = sessionIdOf(event, ctx)
    const late = await mod.lateStartHandoffs?.(sessionId)
    const content = [startTexts.get(sessionId), late, await frame]
      .filter(Boolean)
      .join('\n\n')
    startTexts.delete(sessionId)
    const reply = {}
    if (content)
      reply.message = { customType: 'neurostrata', content, display: false }
    if (rules)
      reply.systemPrompt = `${asString(event?.systemPrompt) ?? ''}\n\n${rules}`
    return content || rules ? reply : undefined
  })

  pi.on('tool_call', async (event, ctx) => {
    const projectDir = projectDirOf(event, ctx)
    await ensureInit(projectDir)
    const sessionId = sessionIdOf(event, ctx)
    const toolName =
      asString(event?.toolName) ??
      asString(event?.tool_name) ??
      asString(event?.name) ??
      ''
    const toolInput =
      event && typeof event.input === 'object' && event.input !== null
        ? event.input
        : asRecord(event?.tool_input ?? event?.args)

    const reply = await handler({
      hook_event_name: 'PreToolUse',
      tool_name: toolName,
      tool_input: { ...toolInput },
      session_id: sessionId,
      cwd: projectDir
    })
    const hook = reply?.hookSpecificOutput ?? {}
    if (hook.permissionDecision === 'deny') {
      return {
        block: true,
        reason:
          asString(hook.permissionDecisionReason) ??
          'Blocked by NeuroStrata guard'
      }
    }
    // Mutate event.input in place when core stamped session_id/worktree or
    // injected subagent_prompt_injection (Pi's documented mutation contract).
    if (
      hook.updatedInput &&
      typeof hook.updatedInput === 'object' &&
      event &&
      typeof event.input === 'object' &&
      event.input !== null
    ) {
      for (const key of Object.keys(event.input))
        if (!(key in hook.updatedInput)) delete event.input[key]
      Object.assign(event.input, hook.updatedInput)
    }
    return undefined
  })

  pi.on('tool_result', async (event, ctx) => {
    const projectDir = projectDirOf(event, ctx)
    await ensureInit(projectDir)
    if (!hasWorkingSet) return undefined
    const sessionId = sessionIdOf(event, ctx)
    const scope = workingSetScope(projectDir, sessionId)
    if (!scope) return undefined
    const toolName =
      asString(event?.toolName) ??
      asString(event?.tool_name) ??
      asString(event?.name) ??
      ''
    const rawText =
      typeof event?.result === 'string'
        ? event.result.slice(0, 16384)
        : typeof event?.output === 'string'
          ? event.output.slice(0, 16384)
          : null
    await mod.runWorkingSetToolCycle({
      scope,
      toolName,
      toolInput: asRecord(event?.input ?? event?.args),
      rawText,
      outputIsText: rawText !== null,
      isError: event?.isError === true || Boolean(event?.error),
      advanceTurn: false,
      subagent: isSubagentEvent(asRecord(event))
    })
    // What changed comes with the next prompt's message.
    return undefined
  })

  pi.on('agent_end', async (event, ctx) => {
    const projectDir = projectDirOf(event, ctx)
    await ensureInit(projectDir)
    const sessionId = sessionIdOf(event, ctx)
    await handler({
      ...asRecord(event),
      hook_event_name: 'Stop',
      session_id: sessionId,
      cwd: projectDir
    })
    if (hasWorkingSet) {
      const scope = workingSetScope(projectDir, sessionId)
      if (scope) {
        await mod.runWorkingSetTurnBoundary(
          scope,
          canonicalEventId(
            'stop',
            event?.turn_id ??
              event?.turnId ??
              event?.event_id ??
              event?.id ??
              event?.execution_id
          ),
          asString(event?.turn_id ?? event?.turnId),
          true
        )
      }
    }
  })

  pi.on('session_shutdown', async (event, ctx) => {
    const projectDir = projectDirOf(event, ctx)
    await ensureInit(projectDir)
    const sessionId = sessionIdOf(event, ctx)
    startTexts.delete(sessionId)
    if (typeof mod.lifecycleHookStep === 'function') {
      await mod
        .lifecycleHookStep(
          'SessionEnd',
          {
            ...asRecord(event),
            hook_event_name: 'SessionEnd',
            session_id: sessionId,
            cwd: projectDir
          },
          process.env
        )
        .catch(() => '')
    }
  })
}
