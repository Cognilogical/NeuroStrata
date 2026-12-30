// Bridge contract types for the Nous Hermes plugin bridge (plugins/nous-hermes/bridge.ts).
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

// Tools that mutate host state (explicit list from the task spec).
const MUTATING_TOOL_NAMES = new Set([
  'write',
  'edit',
  'bash',
  'apply_patch',
  'multiedit',
  'write_file',
  'edit_file',
  'patch_file',
  'delete_file',
  'mkdir',
  'shell',
  'terminal',
  'command'
])

// neurostrata_* read/search/list/get (and friends) are never mutating.
const NEUROSTRATA_NON_MUTATING =
  /^(neurostrata_)?(read|search|list|get|view|query|cat|inspect|grep|glob)/

function toolNameOf(payload: Record<string, unknown>): unknown {
  return (
    payload.tool ??
    payload.toolName ??
    payload.tool_name ??
    payload.name ??
    payload.command
  )
}

function isMutatingTool(toolName: unknown): boolean {
  if (typeof toolName !== 'string') return true // unknown -> conservative
  const n = toolName.toLowerCase()
  if (NEUROSTRATA_NON_MUTATING.test(n)) return false
  if (MUTATING_TOOL_NAMES.has(n)) return true
  return true // unknown tool -> conservative
}

export async function runBridge(input: BridgeInput): Promise<BridgeOutput> {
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

  const strictMode = input.config.strictMode === true

  // before_tool: guard for pre_tool_call; recall/subagent are no-op safe defaults.
  if (input.op === 'before_tool') {
    if (input.hook === 'pre_tool_call') {
      const toolName = toolNameOf(input.payload)
      const mutating = isMutatingTool(toolName)
      if (strictMode && mutating) {
        return {
          ok: true,
          result: {
            decision: 'block',
            message: 'Tool call blocked by guard: no active task claimed',
            details: { tool: String(toolName), mutating: true }
          }
        }
      }
      return {
        ok: true,
        result: {
          decision: 'allow',
          message: 'Pre-tool call acknowledged',
          details: { tool: String(toolName), mutating: mutating }
        }
      }
    }
    // Recall / subagent no-op defaults
    return {
      ok: true,
      result: {
        decision: 'allow',
        message: `before_tool ${input.hook} no-op`,
        details: {}
      }
    }
  }

  // after_tool: settle/intent/observe no-op
  if (input.op === 'after_tool') {
    return {
      ok: true,
      result: {
        decision: 'allow',
        message: `after_tool ${input.hook} no-op`,
        details: {}
      }
    }
  }

  // Session lifecycle
  if (input.op === 'session_start') {
    return {
      ok: true,
      result: {
        decision: 'allow',
        message: 'Session started',
        details: { sessionId: input.sessionId ?? null }
      }
    }
  }
  if (input.op === 'session_end') {
    return {
      ok: true,
      result: {
        decision: 'allow',
        message: 'Session ended',
        details: { sessionId: input.sessionId ?? null }
      }
    }
  }

  // Default: allow
  return {
    ok: true,
    result: { decision: 'allow', message: 'Unmapped op, default allow' }
  }
}

// CLI entry point: run when executed directly (node dist/bridge.mjs < input.json)
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const isMain =
  process.argv[1] !== undefined &&
  fileURLToPath(import.meta.url) === process.argv[1]

if (isMain) {
  const input = JSON.parse(readFileSync(0, 'utf8'))
  runBridge(input)
    .then((output) => {
      process.stdout.write(JSON.stringify(output))
      process.exit(0)
    })
    .catch((error) => {
      const errorOutput = {
        ok: false,
        error: {
          code: 'UNHANDLED_ERROR',
          message: String(error),
          details: {}
        }
      }
      process.stdout.write(JSON.stringify(errorOutput))
      process.exit(1)
    })
}
