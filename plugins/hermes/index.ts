import { createHash as hermesCreateHash } from 'node:crypto'
import * as hermesFs from 'node:fs'
import * as hermesPath from 'node:path'
import {
  NeuroStrataMCPClient,
  addSessionWorktree,
  canonicalToolName,
  currentRulesBlock,
  currentSessionEpoch,
  detectTaskIntentsLocal,
  discoverProjectNamespace,
  fetchContextPlan,
  guardSubagentPromptInjection,
  initialize,
  isSubagentTool,
  loadDaemonToken,
  markWorkingSetTouches,
  parseGuardValidate,
  prefetchMemoriesForFiles,
  resetState,
  resolveConfig,
  resolveHookProjectDir,
  resolveProjectRoot,
  runWorkingSetTurnBoundary,
  sessionHasTaskFrame,
  stampHarnessSessionId,
  upsertRulesBlock,
  upsertWorkingSetFrame,
  usableNamespace,
  type GuardValidateResult,
  type WorkingSetScope,
  type WorkingSetTouch
} from '@neurostrata/plugin-core'

export * from '@neurostrata/plugin-core'

export interface HermesPluginContext {
  projectDir?: string
  config?: Record<string, unknown>
  pluginConfig?: Record<string, unknown>
  tool?: {
    hook?: (name: string, handler: (input: any) => Promise<any>) => unknown
  }
  hooks?: {
    beforeToolCall?: (handler: (input: any) => Promise<any>) => unknown
    onTurnEnd?: (handler: HermesTurnEndHandler) => unknown
  }
  logger?: {
    info?: (message: string, detail?: unknown) => void
    warn?: (message: string, detail?: unknown) => void
    error?: (message: string, detail?: unknown) => void
  }
}

export interface HermesTurn {
  role: 'user' | 'assistant'
  content: string
  turnId?: string
  sessionId?: string
}

export type HermesTurnEndHandler = (turn: HermesTurn) => Promise<void>

function createHermesShim() {
  const createHash = hermesCreateHash
  const { lstatSync, readFileSync, realpathSync } = hermesFs
  const { join, relative, resolve } = hermesPath

  type HermesConfig = ReturnType<typeof resolveConfig>
  type HermesGuard =
    | { verdict: 'pass' }
    | { verdict: 'reject'; reason: string; log: Record<string, unknown> }
    | { verdict: 'unavailable'; message: string }

  let config: HermesConfig = resolveConfig({})
  let mcpClient: NeuroStrataMCPClient | null = null
  let pluginCtx: HermesPluginContext | null = null
  let sessionProjectDir: string | undefined
  let activeSessionId: string | null = null
  let activeTaskId: string | null = null
  let mutationsSinceNote = 0
  const mutationsByScope: Map<string, number> = new Map()
  let executeRegistered = false

  function mutationScopeKey(
    sessionId?: string | null,
    taskId?: string | null,
    worktree?: string | null
  ): string {
    const wt =
      (worktree ?? sessionProjectDir ?? process.cwd()).trim() || process.cwd()
    return JSON.stringify([
      (sessionId ?? activeSessionId ?? '__default_session__').trim() ||
        '__default_session__',
      (taskId ?? activeTaskId ?? '__default_task__').trim() ||
        '__default_task__',
      canonicalRoot(wt) ?? wt
    ])
  }

  function getMutationsSinceNote(
    sessionId?: string | null,
    taskId?: string | null,
    worktree?: string | null
  ): number {
    return (
      mutationsByScope.get(mutationScopeKey(sessionId, taskId, worktree)) ?? 0
    )
  }

  function bumpMutationsSinceNote(
    sessionId?: string | null,
    taskId?: string | null,
    worktree?: string | null
  ): number {
    const key = mutationScopeKey(sessionId, taskId, worktree)
    const next = (mutationsByScope.get(key) ?? 0) + 1
    mutationsByScope.set(key, next)
    mutationsSinceNote = next
    return next
  }

  function resetMutationsSinceNote(
    sessionId?: string | null,
    taskId?: string | null,
    worktree?: string | null
  ): void {
    const sid =
      (sessionId ?? activeSessionId ?? '__default_session__').trim() ||
      '__default_session__'
    const tid =
      (taskId ?? activeTaskId ?? '__default_task__').trim() ||
      '__default_task__'
    if (worktree && worktree.trim() !== '') {
      mutationsByScope.set(mutationScopeKey(sid, tid, worktree), 0)
    }
    for (const existingKey of Array.from(mutationsByScope.keys())) {
      try {
        const [kSid, kTid] = JSON.parse(existingKey) as [string, string, string]
        if (kSid === sid && kTid === tid) {
          mutationsByScope.set(existingKey, 0)
        }
      } catch {
        // ignore malformed key
      }
    }
    mutationsSinceNote = 0
  }

  const HERMES_FILE_TOOLS = [
    'read_file',
    'read',
    'write_file',
    'write',
    'patch_file',
    'edit'
  ]
  const HERMES_MUTATING_TOOLS = [
    'write_file',
    'write',
    'patch_file',
    'edit',
    'terminal',
    'bash'
  ]

  function asString(value: unknown): string | undefined {
    return typeof value === 'string' && value.length > 0 ? value : undefined
  }

  function asRecord(value: unknown): Record<string, unknown> {
    return value !== null && typeof value === 'object' && !Array.isArray(value)
      ? (value as Record<string, unknown>)
      : {}
  }

  function firstRecord(...candidates: unknown[]): Record<string, unknown> {
    for (const candidate of candidates) {
      const record = asRecord(candidate)
      if (Object.keys(record).length > 0) return record
    }
    return {}
  }

  function canonicalRoot(root: string): string | null {
    try {
      const real = realpathSync.native(root).replace(/\\/g, '/')
      return real.length > 1 ? real.replace(/\/+$/u, '') : real
    } catch {
      return null
    }
  }

  function parentSessionId(root: string): string | null {
    try {
      const stateDir = join(root, '.NeuroStrata')
      const stateStat = lstatSync(stateDir)
      if (!stateStat.isDirectory() || stateStat.isSymbolicLink()) return null
      const path = join(stateDir, 'active_session.json')
      const stat = lstatSync(path)
      if (!stat.isFile() || stat.isSymbolicLink() || stat.size > 1048576)
        return null
      return (
        asString(asRecord(JSON.parse(readFileSync(path, 'utf8'))).session_id) ??
        null
      )
    } catch {
      return null
    }
  }

  function workingSetScope(
    root: string,
    namespace: string,
    sessionId?: string | null
  ): WorkingSetScope | null {
    const canonical = canonicalRoot(root)
    if (!canonical) return null
    // Never borrow the top-level file session_id: it may belong to another
    // session that last claimed in this folder. Without a host session id we
    // fail closed (no session-scoped match) rather than spoofing identity.
    const stableSession = asString(sessionId) ?? activeSessionId ?? undefined
    const ns = usableNamespace(namespace) ?? discoverProjectNamespace(canonical)
    if (!stableSession || !ns) return null
    return {
      projectRoot: canonical,
      projectId: createHash('sha256').update(canonical, 'utf8').digest('hex'),
      namespace: ns,
      sessionId: stableSession,
      epoch: currentSessionEpoch(stableSession)
    }
  }

  function relativePath(root: string, path: string): string | null {
    const trimmed = path.trim()
    if (!trimmed) return null
    const rel = relative(resolve(root), resolve(root, trimmed)).replace(
      /\\/g,
      '/'
    )
    if (!rel || rel === '..' || rel.startsWith('../')) return null
    return rel
  }

  function eventId(eventName: string, nativeId: unknown): string | undefined {
    const id = asString(nativeId)
    return id ? `hermes:${eventName}:${id}` : undefined
  }

  function toolName(input: any): string {
    return canonicalToolName(
      asString(input?.tool) ??
        asString(input?.name) ??
        asString(input?.action) ??
        asString(input?.command) ??
        ''
    )
  }

  async function markTool(input: any): Promise<void> {
    const name = toolName(input)
    if (!HERMES_FILE_TOOLS.includes(name)) return
    const args = firstRecord(input?.input, input?.args)
    const path =
      asString(args.filePath) ??
      asString(args.path) ??
      asString(input?.filePath) ??
      asString(input?.path)
    if (!path) return
    const normalized = relativePath(sessionProjectDir ?? process.cwd(), path)
    const scope = workingSetScope(
      sessionProjectDir ?? process.cwd(),
      config.namespace,
      asString(input?.session_id) ??
        asString(input?.sessionId) ??
        asString(input?.sessionID) ??
        activeSessionId
    )
    if (!normalized || !scope) return
    const touch: WorkingSetTouch = {
      id: `file:${normalized}`,
      kind: 'file',
      path: normalized
    }
    try {
      await markWorkingSetTouches(
        scope,
        [touch],
        eventId(
          'beforeToolCall',
          input?.tool_use_id ?? input?.toolUseId ?? input?.id
        )
      )
    } catch {
      // GC observation never blocks a Hermes tool call.
    }
  }

  function resetHermesState(): void {
    resetState()
    activeSessionId = null
    activeTaskId = null
    mutationsSinceNote = 0
    mutationsByScope.clear()
  }

  async function injectSubagent(
    input: any
  ): Promise<{ ok: boolean; reason?: string }> {
    const name = toolName(input)
    if (!isSubagentTool(name)) return { ok: true }
    const targets: Record<string, unknown>[] = []
    for (const key of ['input', 'args']) {
      const target = asRecord(input?.[key])
      if (Object.keys(target).length > 0) targets.push(target)
    }
    if (targets.length === 0) targets.push(asRecord(input))
    return guardSubagentPromptInjection(
      targets,
      config.namespace,
      activeTaskId,
      asString(input?.session_id) ??
        asString(input?.sessionId) ??
        activeSessionId
    )
  }

  async function hermesInitialize(ctx: HermesPluginContext): Promise<void> {
    resetHermesState()
    pluginCtx = ctx
    sessionProjectDir = resolveProjectRoot(ctx)
    config = resolveConfig(
      ctx?.config ?? ctx?.pluginConfig ?? ctx,
      sessionProjectDir
    )
    const token = config.bearerToken ?? loadDaemonToken(config.tokenFile)
    mcpClient = new NeuroStrataMCPClient({
      endpoint: config.endpoint,
      token,
      timeoutMs: config.requestTimeoutMs
    })

    await initialize({
      ...ctx,
      projectDir: sessionProjectDir,
      config,
      hooks: undefined,
      tool: undefined,
      session: undefined
    })

    executeRegistered = typeof ctx?.tool?.hook === 'function'
    if (executeRegistered) await ctx.tool!.hook!('execute.before', beforeTool)
    await ctx?.hooks?.beforeToolCall?.(async (input: any) => {
      if (executeRegistered) {
        await markTool(input)
        const injection = await injectSubagent(input)
        if (!injection.ok) {
          throw new Error(`Subagent launch blocked: ${injection.reason}`)
        }
        return
      }
      await beforeTool(input)
    })
    await ctx?.hooks?.onTurnEnd?.(onTurnEnd)

    console.info('[NeuroStrata] Hermes plugin initialized', {
      namespace: config.namespace,
      endpoint: config.endpoint
    })
  }

  async function ensureInitialized(
    event?: Record<string, unknown>
  ): Promise<void> {
    if (mcpClient) return
    await hermesInitialize({
      projectDir: resolveHookProjectDir('hermes', event),
      config: {}
    })
  }

  function callState(call: {
    args: Record<string, unknown>
    session_id?: string
  }): {
    session_id: string
    active_task_id: string | null
    worktree: string
  } {
    const args = call.args
    return {
      session_id:
        asString(call.session_id) ??
        asString(args.session_id) ??
        activeSessionId ??
        'unknown',
      active_task_id: asString(args.active_task_id) ?? activeTaskId,
      worktree: asString(args.worktree) ?? process.cwd()
    }
  }

  async function runMutatingToolGuard(call: {
    name: string
    args: Record<string, unknown>
    session_id?: string
  }): Promise<HermesGuard> {
    const { session_id, active_task_id, worktree } = callState(call)
    const scopedMutations = getMutationsSinceNote(
      session_id,
      active_task_id,
      worktree
    )
    if (!config.strictMode) {
      bumpMutationsSinceNote(session_id, active_task_id, worktree)
      return { verdict: 'pass' }
    }
    const actionType = call.name
    const payload = JSON.stringify(call.args)
    const cwd = process.cwd()
    try {
      if (!mcpClient) throw new Error('NeuroStrata MCP client not initialized')
      const text = await mcpClient.callTool('neurostrata_guard_validate', {
        namespace: config.namespace,
        session_id,
        active_task_id,
        worktree,
        action_type: actionType,
        payload,
        cwd,
        is_mutating: true,
        use_sandbox: false,
        mutations_since_note: scopedMutations
      })
      const result = parseGuardValidate(text)
      if (result.verdict === 'reject') {
        const reason =
          result.reasons.join('; ') ||
          result.constraints.join('; ') ||
          result.bucket
        return {
          verdict: 'reject',
          reason,
          log: {
            actionType,
            session_id,
            active_task_id,
            worktree,
            reason,
            rule_ids: result.rule_ids
          }
        }
      }
    } catch (error) {
      const message = String(error)
      if (
        message.includes('Zero-Action Start violation:') ||
        message.includes('Guard rejected')
      ) {
        return {
          verdict: 'reject',
          reason: message,
          log: { actionType, error: message }
        }
      }
      return { verdict: 'unavailable', message }
    }
    bumpMutationsSinceNote(session_id, active_task_id, worktree)
    return { verdict: 'pass' }
  }

  async function beforeTool(input: any): Promise<void> {
    const name = toolName(input)
    const args = firstRecord(input?.input, input?.args)
    if (
      input &&
      typeof input === 'object' &&
      args !== input.input &&
      args !== input.args
    ) {
      if ('input' in input || !('args' in input)) input.input = args
      if ('args' in input) input.args = args
    }
    addSessionWorktree(name, args, sessionProjectDir)
    // Only a host-provided event id names this session: a tool's
    // caller-supplied session_id argument must never repoint the
    // working-set scope (#517).
    const hostSession =
      asString(input?.session_id) ??
      asString(input?.sessionId) ??
      asString(input?.sessionID)
    const hostAgentId = asString(input?.agent_id) ?? asString(input?.agentId)
    stampHarnessSessionId(name, args, hostSession, hostAgentId)
    await markTool(input)
    const injection = await injectSubagent(input)
    if (!injection.ok) {
      throw new Error(`Subagent launch blocked: ${injection.reason}`)
    }

    if (HERMES_FILE_TOOLS.includes(name)) {
      const filePath =
        asString(args.filePath) ??
        asString(args.path) ??
        asString(input?.filePath) ??
        asString(input?.path)
      if (filePath) {
        try {
          const recalls = await prefetchMemoriesForFiles(
            config.namespace,
            [filePath],
            // Hermes reports no compaction or clear, so the daemon could
            // not tell when a rule left the context: every touch is sent
            // stateless and shows all its rules.
            {
              projectRoot: sessionProjectDir,
              stateless: true,
              // Names the host session on the ledger row and receipt; the receipt can renew its claim.
              sessionId: hostSession ?? activeSessionId
            }
          )
          const snippets = recalls.flatMap((r) => r.snippets)
          if (snippets.length > 0) {
            console.info(
              `[NeuroStrata] File-touch recall for ${filePath}\n${snippets.join('\n')}`
            )
          }
        } catch (error) {
          console.warn('[NeuroStrata] File-touch prefetch failed', {
            file: filePath,
            error: String(error)
          })
        }
      }
    }

    if (
      [
        'neurostrata_task_claim',
        'neurostrata_task_update',
        'neurostrata_task_complete'
      ].includes(name)
    ) {
      if (hostSession) activeSessionId = hostSession
      const taskId = asString(args.id)
      if (
        name === 'neurostrata_task_claim' ||
        name === 'neurostrata_task_complete' ||
        args.note !== undefined
      ) {
        resetMutationsSinceNote(
          hostSession ?? activeSessionId,
          taskId ?? activeTaskId,
          asString(args.worktree) ?? sessionProjectDir ?? process.cwd()
        )
      }
      if (name === 'neurostrata_task_complete') activeTaskId = null
      else if (taskId) activeTaskId = taskId
    }

    if (HERMES_MUTATING_TOOLS.includes(name)) {
      const guard = await runMutatingToolGuard({
        name,
        args,
        session_id: hostSession ?? activeSessionId ?? undefined
      })
      if (guard.verdict === 'reject') {
        console.warn('[NeuroStrata] Guard rejected mutating tool', guard.log)
        throw new Error(`Zero-Action Start violation: ${guard.reason}`)
      }
      if (guard.verdict === 'unavailable') {
        console.error('[NeuroStrata] Guard validation failed', {
          error: guard.message
        })
        throw new Error(
          `Guard validation unavailable (NeuroStrata core degraded): ${guard.message}`
        )
      }
    }
  }

  async function onTurnEnd(turn: HermesTurn): Promise<void> {
    try {
      await observeTurnEnd(turn)
    } finally {
      // Every turn, whatever the session file or the task frame did: a rule
      // can change while the frame does not.
      upsertRulesBlock(
        turn,
        await currentRulesBlock(
          config.namespace,
          sessionProjectDir ?? process.cwd()
        )
      )
    }
  }

  /** A turn end without the rules: a Stop event's turn goes back to nobody,
   *  so it does not ask the daemon for them. */
  async function observeTurnEnd(turn: HermesTurn): Promise<void> {
    const text = turn.content
    const scope = workingSetScope(
      sessionProjectDir ?? process.cwd(),
      config.namespace,
      turn.sessionId ?? activeSessionId
    )
    if (scope) {
      try {
        // The frame goes without the rules: they are a block of their own.
        const result = await runWorkingSetTurnBoundary(
          scope,
          eventId('onTurnEnd', turn.turnId),
          turn.turnId,
          false,
          true
        )
        // Deliver only when the boundary says the frame went out: a turn
        // that changed nothing must not rewrite the sink (F0595).
        // Without a task there is no frame, and an earlier one would go on
        // showing a finished task.
        if (!sessionHasTaskFrame(scope)) upsertWorkingSetFrame(turn, '')
        else if (result.changed && result.frame)
          upsertWorkingSetFrame(turn, result.frame)
      } catch {
        // Turn-boundary GC is fail-soft.
      }
    }

    if (!config.intentDetection.enabled) return
    if (text.includes('neurostrata_task_create')) return
    const signals = detectTaskIntentsLocal(text)
    if (signals.length === 0 || !config.intentDetection.injectReminder) return
    const markers = signals.map((signal) => signal.marker).join(', ')
    console.info(
      '[NeuroStrata] ' +
        `Task intent detected (${markers}) but no neurostrata_task_create in this turn. Consider creating a task to track this work.`
    )
  }

  async function handleHookEvent(
    event: Record<string, unknown>
  ): Promise<Record<string, unknown>> {
    await ensureInitialized(event)
    const hookEventName =
      asString(event.hook_event_name) ??
      asString(event.eventName) ??
      'PreToolUse'
    const name = asString(event.tool_name) ?? asString(event.toolName) ?? ''
    const toolInput = firstRecord(
      event.tool_input ?? event.input ?? event.args ?? {}
    )
    const hostSession =
      asString(event.session_id) ??
      asString(event.sessionID) ??
      asString(event.sessionId)
    const hostAgentId = asString(event.agent_id) ?? asString(event.agentId)

    if (hookEventName !== 'PreToolUse') {
      if (hookEventName === 'Stop' && typeof event.transcript === 'string') {
        try {
          await observeTurnEnd({
            role: 'assistant',
            content: event.transcript
          })
        } catch {
          // Turn-end handling is fail-soft for the runner.
        }
      }
      return { continue: true }
    }

    await markTool({
      tool: name,
      input: toolInput,
      session_id: hostSession,
      tool_use_id: event.tool_use_id
    })
    let injected = false
    if (isSubagentTool(name)) {
      const injection = await injectSubagent({
        tool: name,
        input: toolInput,
        session_id: hostSession
      })
      if (!injection.ok) {
        return {
          hookSpecificOutput: {
            hookEventName: 'PreToolUse',
            permissionDecision: 'deny',
            permissionDecisionReason: `Subagent launch blocked: ${injection.reason}`
          }
        }
      }
      injected = true
    }
    const scoped = addSessionWorktree(
      name,
      toolInput,
      sessionProjectDir ?? asString(event.cwd) ?? process.cwd()
    )
    const stamped = stampHarnessSessionId(
      name,
      toolInput,
      hostSession,
      hostAgentId
    )
    if (HERMES_MUTATING_TOOLS.includes(name)) {
      const guard = await runMutatingToolGuard({
        name,
        args: toolInput,
        session_id: hostSession ?? activeSessionId ?? undefined
      })
      if (guard.verdict === 'reject') {
        return {
          hookSpecificOutput: {
            hookEventName: 'PreToolUse',
            permissionDecision: 'deny',
            permissionDecisionReason: `Zero-Action Start violation: ${guard.reason}`
          }
        }
      }
      if (guard.verdict === 'unavailable') {
        return {
          hookSpecificOutput: {
            hookEventName: 'PreToolUse',
            permissionDecision: 'deny',
            permissionDecisionReason: `Guard validation unavailable (NeuroStrata core degraded): ${guard.message}`
          }
        }
      }
    }
    return {
      hookSpecificOutput: {
        hookEventName: 'PreToolUse',
        permissionDecision: 'allow',
        ...(scoped || stamped || injected ? { updatedInput: toolInput } : {})
      }
    }
  }

  return {
    id: 'neurostrata-hermes',
    setup: hermesInitialize,
    initialize: hermesInitialize,
    handleHookEvent,
    handleClaudeHookEvent: handleHookEvent,
    onTurnEnd,
    fetchContextPlan,
    resetState: resetHermesState
  }
}

export default createHermesShim()
