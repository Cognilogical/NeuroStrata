import { createHash as hermesCreateHash } from 'node:crypto'
import * as hermesFs from 'node:fs'
import { fileURLToPath as hermesFileURLToPath } from 'node:url'
import {
  adapterStatus,
  canonicalToolName,
  createHarnessPlugin,
  currentSessionEpoch,
  deferHookReplyConfirmation,
  handleHookEvent,
  hookReplyWritten,
  initialize,
  isMutatingTool,
  isSubagentEvent,
  lifecycleHookStep,
  readHarnessConfig,
  runWorkingSetContextCycle,
  runWorkingSetToolCycle,
  usableNamespace,
  waitForStartingDaemon,
  withHookRules,
  workingSetInjection
} from '@neurostrata/plugin-core'

export * from '@neurostrata/plugin-core'

// Bridge contract types for the official Nous Hermes plugin bridge.
// Input (stdin JSON): { v:1, op, hook, payload, config, projectRoot, sessionId? }
// Output (stdout JSON): { ok: true, result } | { ok: false, error: { code, message, details? } }

export interface BridgeInput {
  v: number
  op: string
  hook: string
  payload: Record<string, unknown>
  config: Record<string, unknown>
  projectRoot: string
  sessionId?: string
}

export interface BridgeError {
  code: string
  message: string
  details?: Record<string, unknown>
}

export type BridgeOutput =
  | { ok: true; result: Record<string, unknown> }
  | { ok: false; error: BridgeError }

export const BRIDGE_PROTOCOL_VERSION = 1

export function bridgeError(
  code: string,
  message: string,
  details?: Record<string, unknown>
): BridgeOutput {
  return {
    ok: false,
    error: { code, message, ...(details ? { details } : {}) }
  }
}

function hermesAsString(value: unknown): string | undefined {
  return typeof value === 'string' && value.length > 0 ? value : undefined
}

function hermesAsRecord(value: unknown): Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {}
}

function hermesToolNameOf(payload: Record<string, unknown>): string {
  // Never fall back to payload.command (a shell command string is not a tool name).
  return (
    hermesAsString(payload.tool_name) ??
    hermesAsString(payload.toolName) ??
    hermesAsString(payload.tool) ??
    hermesAsString(payload.name) ??
    ''
  )
}

function hermesWorkingSetScope(
  projectRoot: string,
  sessionId: string | undefined
) {
  if (!sessionId) return null
  try {
    const real = hermesFs.realpathSync.native(projectRoot).replace(/\\/g, '/')
    const normalizedRoot = real.length > 1 ? real.replace(/\/+$/u, '') : real
    return {
      projectRoot: normalizedRoot,
      projectId: hermesCreateHash('sha256')
        .update(normalizedRoot, 'utf8')
        .digest('hex'),
      namespace: adapterStatus().namespace,
      sessionId,
      epoch: currentSessionEpoch(sessionId)
    }
  } catch {
    return null
  }
}

/** The text of `pre_llm_call`, the only one Hermes gives the model: it stays in
 *  the user message. The first turn also brings the handoff note of the session
 *  start, held by the shim, and then the rules count as a start's. */
async function hermesPromptText(
  payload: Record<string, unknown>,
  ids: { session_id?: string; agent_id?: string },
  scope: ReturnType<typeof hermesWorkingSetScope>
): Promise<string> {
  const held = payload.start_context
  const first =
    held !== undefined || hermesAsRecord(payload.event).is_first_turn === true
  // The daemon marked a resumed session as ended, and records what it is shown
  // only after a start. `resume` keeps what the conversation holds.
  const note =
    payload.resumed === true
      ? await lifecycleHookStep('SessionStart', {
          hook_event_name: 'SessionStart',
          session_id: ids.session_id,
          source: 'resume'
        })
      : hermesAsString(held)
  const cycle =
    scope && (await runWorkingSetContextCycle(scope, undefined, false))
  return withHookRules(
    'hermes',
    first ? 'SessionStart' : 'UserPromptSubmit',
    { ...ids, source: 'startup' },
    '',
    // The shim ends this hook after 3 s: half of a start's own time.
    performance.now() - 1500,
    {
      note,
      frame: async (fits) =>
        scope && cycle
          ? workingSetInjection(scope, cycle, {
              sessionStart: first,
              subagent: isSubagentEvent(payload),
              fits
            })
          : ''
    }
  )
}

function hermesTextResult(value: unknown): {
  rawText: string | null
  outputIsText: boolean
} {
  if (typeof value === 'string') {
    return { rawText: value.slice(0, 16384), outputIsText: true }
  }
  return { rawText: null, outputIsText: false }
}

export async function runBridge(input: BridgeInput): Promise<BridgeOutput> {
  if (!input || typeof input !== 'object') {
    return bridgeError('INVALID_INPUT', 'bridge input must be a JSON object')
  }
  if (input.v !== BRIDGE_PROTOCOL_VERSION) {
    return bridgeError(
      'INVALID_VERSION',
      `unsupported protocol version ${String(input.v)}`
    )
  }
  if (typeof input.op !== 'string' || typeof input.hook !== 'string') {
    return bridgeError('INVALID_INPUT', 'op and hook must be strings')
  }
  if (
    input.payload === undefined ||
    input.config === undefined ||
    input.projectRoot === undefined
  ) {
    return bridgeError(
      'INVALID_INPUT',
      'payload, config, and projectRoot are required'
    )
  }
  if (
    typeof input.projectRoot !== 'string' ||
    input.projectRoot.trim() === ''
  ) {
    return bridgeError(
      'INVALID_PROJECT_ROOT',
      'projectRoot must be a non-empty string'
    )
  }

  const payload = hermesAsRecord(input.payload)
  const cfg = hermesAsRecord(input.config)
  const projectRoot = input.projectRoot
  const strictMode = cfg.strictMode !== false
  const sessionId =
    hermesAsString(input.sessionId) ??
    hermesAsString(payload.session_id) ??
    hermesAsString(payload.sessionId)
  const agentId =
    hermesAsString(payload.agent_id) ?? hermesAsString(payload.agentId)
  const explicitNs =
    usableNamespace(hermesAsString(payload.namespace)) ??
    usableNamespace(hermesAsString(cfg.namespace)) ??
    usableNamespace(process.env.NEUROSTRATA_NAMESPACE)
  const endpoint = hermesAsString(cfg.endpoint)
  const timeoutMs =
    typeof cfg.requestTimeoutMs === 'number' && cfg.requestTimeoutMs > 0
      ? cfg.requestTimeoutMs
      : undefined

  await initialize({
    config: {
      ...readHarnessConfig('hermes', projectRoot),
      ...(explicitNs ? { namespace: explicitNs } : {}),
      ...(endpoint ? { endpoint } : {}),
      ...(timeoutMs ? { requestTimeoutMs: timeoutMs } : {}),
      // Always evaluate the daemon guard in core so non-strict mode can return
      // advisory warnings while strictMode === true enforces fail-closed blocks.
      strictMode: true
    },
    perEventProcess: true,
    projectDir: projectRoot
  })
  deferHookReplyConfirmation()

  // before_tool: delegate to canonical @neurostrata/plugin-core handleHookEvent.
  if (input.op === 'before_tool') {
    if (input.hook === 'subagent_start') {
      const reply = await handleHookEvent({
        hook_event_name: 'SubagentStart',
        session_id: sessionId,
        agent_id: agentId,
        cwd: projectRoot
      })
      const hookOut = hermesAsRecord(reply.hookSpecificOutput)
      const context = hermesAsString(hookOut.additionalContext)
      return {
        ok: true,
        result: {
          decision: 'allow',
          ...(context ? { context } : {}),
          details: { hook: 'subagent_start' }
        }
      }
    }

    if (input.hook === 'pre_tool_call' || input.hook === 'on_tool_start') {
      const rawToolName = hermesToolNameOf(payload)
      const canonical = canonicalToolName(rawToolName)
      const rawToolInput =
        payload.tool_input ?? payload.toolInput ?? payload.input ?? {}
      const toolInput =
        rawToolInput !== null &&
        typeof rawToolInput === 'object' &&
        !Array.isArray(rawToolInput)
          ? { ...(rawToolInput as Record<string, unknown>) }
          : rawToolInput
      const inputBefore =
        toolInput !== null && typeof toolInput === 'object'
          ? JSON.stringify(toolInput)
          : undefined

      const reply = await handleHookEvent({
        hook_event_name: 'PreToolUse',
        tool_name: rawToolName,
        tool_input: toolInput,
        session_id: sessionId,
        agent_id: agentId,
        cwd: projectRoot
      })
      const hookOut = hermesAsRecord(reply.hookSpecificOutput)
      const context = hermesAsString(hookOut.additionalContext)
      const updatedInput = hookOut.updatedInput
      const argsChanged =
        updatedInput !== undefined &&
        inputBefore !== undefined &&
        JSON.stringify(updatedInput) !== inputBefore

      if (hookOut.permissionDecision === 'deny') {
        const reason =
          hermesAsString(hookOut.permissionDecisionReason) ??
          'Blocked by NeuroStrata guard'
        if (strictMode) {
          return {
            ok: true,
            result: {
              decision: 'block',
              message: reason,
              ...(context ? { context } : {}),
              details: {
                tool: canonical,
                mutating: isMutatingTool(canonical)
              }
            }
          }
        }
        return {
          ok: true,
          result: {
            decision: 'allow',
            warning: reason,
            message: reason,
            ...(context ? { context } : {}),
            details: {
              tool: canonical,
              mutating: isMutatingTool(canonical),
              strictMode: false
            }
          }
        }
      }

      return {
        ok: true,
        result: {
          decision: 'allow',
          ...(context ? { context } : {}),
          ...(argsChanged ? { modifiedArgs: updatedInput } : {}),
          details: {
            tool: canonical,
            mutating: isMutatingTool(canonical)
          }
        }
      }
    }

    // pre_llm_call or other before_tool hooks: deliver working-set context if available.
    const scope = hermesWorkingSetScope(projectRoot, sessionId)
    let context: string | undefined
    if (input.hook === 'pre_llm_call')
      context = await hermesPromptText(
        payload,
        { session_id: sessionId, agent_id: agentId },
        scope
      )
    else if (scope) {
      const cycle = await runWorkingSetContextCycle(scope)
      context =
        (await workingSetInjection(scope, cycle, {
          subagent: isSubagentEvent(payload)
        })) ?? undefined
    }
    return {
      ok: true,
      result: {
        decision: 'allow',
        ...(context ? { context } : {}),
        details: { hook: input.hook }
      }
    }
  }

  // after_tool: update working set and deliver newly surfaced rules/nudges.
  if (input.op === 'after_tool') {
    const scope = hermesWorkingSetScope(projectRoot, sessionId)
    if (
      scope &&
      (input.hook === 'post_tool_call' ||
        input.hook === 'transform_tool_result')
    ) {
      const rawToolName = hermesToolNameOf(payload)
      const toolInput = hermesAsRecord(
        payload.tool_input ?? payload.toolInput ?? payload.input
      )
      const tr = hermesTextResult(payload.tool_response)
      await runWorkingSetToolCycle({
        scope,
        eventId: hermesAsString(payload.event_id ?? payload.eventId),
        toolName: canonicalToolName(rawToolName),
        toolInput,
        rawText: tr.rawText,
        outputIsText: tr.outputIsText,
        isError: payload.is_error === true || payload.isError === true,
        advanceTurn: false,
        // Not recorded as shown: the next prompt does that.
        subagent: true
      })
      // Hermes ignores this reply: a changed frame comes with the next prompt.
    }
    return {
      ok: true,
      result: {
        decision: 'allow',
        details: { hook: input.hook }
      }
    }
  }

  // Session lifecycle: delegate to canonical lifecycleHookStep.
  if (input.op === 'session_start') {
    const rawEvent = hermesAsRecord(payload.event)
    // The shim holds this note for the first `pre_llm_call`, which adds the
    // rules and the frame.
    await waitForStartingDaemon('hermes', 'SessionStart', rawEvent)
    const lifecycleText = await lifecycleHookStep(
      'SessionStart',
      {
        ...rawEvent,
        hook_event_name: 'SessionStart',
        session_id: sessionId,
        cwd: projectRoot
      },
      process.env
    ).catch(() => '')
    return {
      ok: true,
      result: {
        decision: 'allow',
        ...(lifecycleText ? { context: lifecycleText } : {}),
        details: { sessionId: sessionId ?? null }
      }
    }
  }

  if (input.op === 'session_end') {
    const rawEvent = hermesAsRecord(payload.event)
    const name = input.hook === 'post_compaction' ? 'PreCompact' : 'SessionEnd'
    await lifecycleHookStep(
      name,
      {
        ...rawEvent,
        hook_event_name: name,
        session_id: sessionId,
        cwd: projectRoot
      },
      process.env
    ).catch(() => '')
    return {
      ok: true,
      result: {
        decision: 'allow',
        details: { sessionId: sessionId ?? null }
      }
    }
  }

  return {
    ok: true,
    result: { decision: 'allow', message: 'Unmapped op, default allow' }
  }
}

export const plugin = createHarnessPlugin(
  'neurostrata-hermes-nous',
  'Nous Hermes'
)
export default plugin

// CLI entry point: run when executed directly (`node dist/bridge.mjs < input.json`).
function isBridgeMain(): boolean {
  if (!process.argv[1]) return false
  try {
    return (
      hermesFs.realpathSync(hermesFileURLToPath(import.meta.url)) ===
      hermesFs.realpathSync(process.argv[1])
    )
  } catch {
    return hermesFileURLToPath(import.meta.url) === process.argv[1]
  }
}

if (isBridgeMain()) {
  // Keep stdout strictly JSON for the Python shim.
  console.log = console.error
  console.info = console.error
  console.warn = console.error

  let parsed: BridgeInput
  try {
    parsed = JSON.parse(hermesFs.readFileSync(0, 'utf8')) as BridgeInput
  } catch (err) {
    process.stdout.write(
      JSON.stringify(
        bridgeError(
          'INVALID_JSON',
          `Failed to parse stdin JSON: ${String(err)}`
        )
      )
    )
    process.exit(1)
  }
  runBridge(parsed)
    .then(async (output) => {
      await new Promise<void>((done, fail) =>
        process.stdout.write(JSON.stringify(output), (err) =>
          err ? fail(err) : done()
        )
      )
      // Only now does the daemon count the rules as shown.
      await hookReplyWritten()
      process.exit(0)
    })
    .catch((error) => {
      process.stdout.write(
        JSON.stringify(bridgeError('UNHANDLED_ERROR', String(error)))
      )
      process.exit(1)
    })
}
