import { createHash as openClawCreateHash } from 'node:crypto'
import * as openClawFs from 'node:fs'
import * as openClawPath from 'node:path'
import {
  NeuroStrataMCPClient,
  addSessionWorktree,
  currentRulesBlock,
  currentSessionEpoch,
  detectTaskIntentsLocal,
  discoverProjectNamespace,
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

export interface OpenClawPluginContext {
  projectDir?: string
  config?: Record<string, unknown>
  hooks?: {
    beforeFileOp?: (handler: FileOpHandler) => void | Promise<void>
    onTurnEnd?: (handler: TurnEndHandler) => void | Promise<void>
  }
  conversation?: {
    injectSystemMessage?: (message: string) => void | Promise<void>
  }
  logger?: {
    info?: (message: string, detail?: unknown) => void
    warn?: (message: string, detail?: unknown) => void
    error?: (message: string, detail?: unknown) => void
  }
}

export interface FileOperation {
  type: 'write' | 'edit' | 'delete' | 'mkdir'
  path: string
  content?: string
  oldContent?: string
  newContent?: string
}

export interface FileOpResult {
  allowed: boolean
  reason?: string
  guardVerdict?: GuardValidateResult
  degraded?: boolean
}

export interface ConversationTurn {
  role: 'user' | 'assistant' | 'system'
  content: string
  turnId?: string
  sessionId?: string
}

export type FileOpHandler = (op: FileOperation) => Promise<FileOpResult>
export type TurnEndHandler = (turn: ConversationTurn) => Promise<void>

function createOpenClawShim() {
  const createHash = openClawCreateHash
  const { lstatSync, readFileSync, realpathSync } = openClawFs
  const { join, relative, resolve } = openClawPath

  type OpenClawConfig = ReturnType<typeof resolveConfig>
  type OpenClawGuard =
    | { verdict: 'pass' }
    | {
        verdict: 'reject'
        reason: string
        ruleIds: string[]
        guardVerdict: GuardValidateResult
      }
    | { verdict: 'unavailable'; message: string }

  let config: OpenClawConfig = resolveConfig({})
  let mcpClient: NeuroStrataMCPClient | null = null
  let pluginCtx: OpenClawPluginContext | null = null
  let sessionProjectDir: string | undefined
  let activeSessionId: string | null = null
  let activeTaskId: string | null = null
  let mutationsSinceNote = 0
  const mutationsByScope: Map<string, number> = new Map()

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

  function asString(value: unknown): string | undefined {
    return typeof value === 'string' && value.length > 0 ? value : undefined
  }

  function asRecord(value: unknown): Record<string, unknown> {
    return value !== null && typeof value === 'object' && !Array.isArray(value)
      ? (value as Record<string, unknown>)
      : {}
  }

  function requireCtx(): OpenClawPluginContext {
    if (!pluginCtx)
      throw new Error('NeuroStrata plugin used before initialize()')
    return pluginCtx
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
    const canonical = canonicalRoot(root)
    if (!canonical) return null
    try {
      const stateDir = join(canonical, '.NeuroStrata')
      const stateStat = lstatSync(stateDir)
      if (!stateStat.isDirectory() || stateStat.isSymbolicLink()) return null
      const realStateDir = canonicalRoot(stateDir)
      if (!realStateDir || realStateDir !== `${canonical}/.NeuroStrata`)
        return null
      const path = join(realStateDir, 'active_session.json')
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
    return id ? `openclaw:${eventName}:${id}` : undefined
  }

  async function markFile(path: string, nativeId?: unknown): Promise<void> {
    const normalized = relativePath(sessionProjectDir ?? process.cwd(), path)
    const scope = workingSetScope(
      sessionProjectDir ?? process.cwd(),
      config.namespace,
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
        eventId('beforeFileOp', nativeId)
      )
    } catch {
      // GC observation never blocks a host file operation.
    }
  }

  function resetOpenClawState(): void {
    resetState()
    activeSessionId = null
    activeTaskId = null
    mutationsSinceNote = 0
    mutationsByScope.clear()
  }

  async function openClawInitialize(
    ctx: (Partial<OpenClawPluginContext> & Record<string, unknown>) | undefined
  ): Promise<void> {
    resetOpenClawState()
    pluginCtx = (ctx as OpenClawPluginContext | undefined) ?? null
    sessionProjectDir = resolveProjectRoot(ctx)
    config = resolveConfig(ctx?.config ?? ctx ?? {}, sessionProjectDir)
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

    await ctx?.hooks?.beforeFileOp?.(wrapFileOp)
    await ctx?.hooks?.onTurnEnd?.(onTurnEnd)

    ctx?.logger?.info?.('NeuroStrata OpenClaw plugin initialized', {
      namespace: config.namespace,
      endpoint: config.endpoint
    })
  }

  async function ensureInitialized(
    event?: Record<string, unknown>
  ): Promise<void> {
    if (mcpClient) return
    await openClawInitialize({
      projectDir: resolveHookProjectDir('openclaw', event),
      config: {}
    })
  }

  async function runActionGuard(
    actionType: string,
    payload: string,
    opts?: {
      sessionId?: string | null
      taskId?: string | null
      worktree?: string | null
    }
  ): Promise<OpenClawGuard> {
    const cwd = process.cwd()
    const session_id = opts?.sessionId ?? activeSessionId ?? 'unknown'
    const active_task_id = opts?.taskId ?? activeTaskId
    const worktree = opts?.worktree ?? sessionProjectDir ?? cwd
    const scopedMutations = getMutationsSinceNote(
      session_id,
      active_task_id,
      worktree
    )
    if (!config.strictMode) {
      bumpMutationsSinceNote(session_id, active_task_id, worktree)
      return { verdict: 'pass' }
    }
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
          ruleIds: result.rule_ids,
          guardVerdict: result
        }
      }
    } catch (error) {
      return { verdict: 'unavailable', message: String(error) }
    }
    bumpMutationsSinceNote(session_id, active_task_id, worktree)
    return { verdict: 'pass' }
  }

  const OPENCLAW_FILE_OP_TOOLS: Record<string, FileOperation['type']> = {
    write_file: 'write',
    write: 'write',
    edit: 'edit',
    patch_file: 'edit',
    delete: 'delete',
    mkdir: 'mkdir'
  }
  const OPENCLAW_SHELL_TOOLS = ['terminal', 'bash', 'shell', 'command']

  // Harness-prefixed spellings of a subagent tool: `functions.Task` (OpenAI
  // function namespace), `mcp__<server>__Task` (MCP) and `openclaw_Task`
  // (runner prefix). Only these namespaces normalize: a plain tool such as
  // `my_task` must not be mistaken for a subagent launch.
  const OPENCLAW_TOOL_NAMESPACES = new Set(['functions', 'mcp', 'openclaw'])

  function normalizeOpenClawToolName(name: string): string {
    if (isSubagentTool(name)) return name
    const parts = name.split(/[.:_]+/).filter(Boolean)
    if (parts.length < 2) return name
    const bare = parts[parts.length - 1]
    return OPENCLAW_TOOL_NAMESPACES.has(parts[0]) && isSubagentTool(bare)
      ? bare
      : name
  }

  function guardToHookResponse(guard: OpenClawGuard): Record<string, unknown> {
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
    return {
      hookSpecificOutput: {
        hookEventName: 'PreToolUse',
        permissionDecision: 'allow'
      }
    }
  }

  async function handleHookEvent(
    event: Record<string, unknown>
  ): Promise<Record<string, unknown>> {
    await ensureInitialized(event)
    const hookEventName =
      asString(event.hook_event_name) ??
      asString(event.eventName) ??
      'PreToolUse'
    const toolName = normalizeOpenClawToolName(
      asString(event.tool_name) ?? asString(event.toolName) ?? ''
    )
    const rawInput = event.tool_input ?? event.input ?? event.args ?? {}
    const toolInput = asRecord(rawInput)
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

    if (isSubagentTool(toolName)) {
      const targets: Record<string, unknown>[] = [toolInput]
      for (const key of ['input', 'args']) {
        const nested = asRecord(toolInput[key])
        if (Object.keys(nested).length > 0) targets.push(nested)
      }
      const injection = await guardSubagentPromptInjection(
        targets,
        config.namespace,
        activeTaskId,
        hostSession ?? activeSessionId
      )
      if (!injection.ok) {
        return {
          hookSpecificOutput: {
            hookEventName: 'PreToolUse',
            permissionDecision: 'deny',
            permissionDecisionReason: `Subagent launch blocked: ${injection.reason}`
          }
        }
      }
      return {
        hookSpecificOutput: {
          hookEventName: 'PreToolUse',
          permissionDecision: 'allow',
          updatedInput: toolInput
        }
      }
    }

    const fileOpType = OPENCLAW_FILE_OP_TOOLS[toolName]
    const hookOpts = {
      sessionId: hostSession ?? activeSessionId,
      taskId: asString(toolInput.active_task_id) ?? activeTaskId,
      worktree:
        asString(toolInput.worktree) ??
        asString(toolInput.cwd) ??
        asString(event.cwd) ??
        sessionProjectDir ??
        process.cwd()
    }
    const scoped = addSessionWorktree(
      toolName,
      toolInput,
      sessionProjectDir ?? asString(event.cwd) ?? process.cwd()
    )
    const stamped = stampHarnessSessionId(
      toolName,
      toolInput,
      hostSession,
      hostAgentId
    )
    if (fileOpType) {
      const path =
        asString(toolInput.path) ?? asString(toolInput.filePath) ?? ''
      await markFile(path, event.tool_use_id ?? event.toolUseId)
      const payload = JSON.stringify({
        path,
        content: asString(toolInput.content),
        oldContent: asString(toolInput.oldContent),
        newContent: asString(toolInput.newContent)
      })
      return guardToHookResponse(
        await runActionGuard(fileOpType, payload, hookOpts)
      )
    }
    if (OPENCLAW_SHELL_TOOLS.includes(toolName)) {
      return guardToHookResponse(
        await runActionGuard(toolName, JSON.stringify(toolInput), hookOpts)
      )
    }
    if (
      toolName.includes('neurostrata_task_claim') ||
      toolName.includes('neurostrata_task_update') ||
      toolName.includes('neurostrata_task_complete')
    ) {
      // Only the host event's session id names this session: the tool's
      // caller-supplied session_id argument must never repoint the
      // working-set scope (#517).
      if (hostSession) activeSessionId = hostSession
      const taskId = asString(toolInput.id) ?? activeTaskId
      if (
        toolName.includes('neurostrata_task_claim') ||
        toolName.includes('neurostrata_task_complete') ||
        toolInput.note !== undefined
      ) {
        resetMutationsSinceNote(
          activeSessionId,
          taskId,
          asString(toolInput.worktree) ??
            sessionProjectDir ??
            asString(event.cwd) ??
            process.cwd()
        )
      }
      if (toolName.includes('neurostrata_task_complete')) activeTaskId = null
      else if (taskId) activeTaskId = taskId
    }
    return {
      hookSpecificOutput: {
        hookEventName: 'PreToolUse',
        permissionDecision: 'allow',
        ...(scoped || stamped ? { updatedInput: toolInput } : {})
      }
    }
  }

  async function wrapFileOp(op: FileOperation): Promise<FileOpResult> {
    await markFile(op.path, asRecord(op).id)
    if (op.path && op.path.trim() !== '') {
      try {
        const recalls = await prefetchMemoriesForFiles(
          config.namespace,
          [op.path],
          // OpenClaw reports no compaction or clear, so the daemon could
          // not tell when a rule left the context: every touch is sent
          // stateless and shows all its rules.
          {
            projectRoot: sessionProjectDir,
            stateless: true,
            // Names the host session on the ledger row and receipt; the receipt can renew its claim.
            sessionId: activeSessionId
          }
        )
        const snippets = recalls.flatMap((r) => r.snippets)
        const recalled = recalls.filter((r) => r.snippets.length > 0)
        if (snippets.length > 0) {
          const conversation = requireCtx().conversation
          if (typeof conversation?.injectSystemMessage !== 'function') {
            // The recall happened but cannot reach the agent: say so as the
            // injection failure it is, with how many recalls were lost, not
            // as a prefetch error (F0383).
            requireCtx().logger?.warn?.(
              `File-touch recall not injected: conversation.injectSystemMessage is unavailable (${recalled.length} recall(s) lost)`,
              { path: op.path, lost: recalled.length }
            )
          } else {
            await conversation.injectSystemMessage(
              `[NeuroStrata] Governing memories for ${op.path}:\n${snippets.join('\n')}`
            )
          }
        }
      } catch (error) {
        requireCtx().logger?.warn?.('File-touch prefetch failed', {
          path: op.path,
          error: String(error)
        })
      }
    }

    if (!config.strictMode) {
      bumpMutationsSinceNote(
        activeSessionId,
        activeTaskId,
        sessionProjectDir ?? process.cwd()
      )
      return { allowed: true }
    }

    const actionType = op.type
    const payload = JSON.stringify({
      path: op.path,
      content: op.content,
      oldContent: op.oldContent,
      newContent: op.newContent
    })
    const guard = await runActionGuard(actionType, payload)
    if (guard.verdict === 'reject') {
      requireCtx().logger?.warn?.('Guard rejected file operation', {
        actionType,
        session_id: activeSessionId ?? 'unknown',
        active_task_id: activeTaskId,
        worktree: process.cwd(),
        reason: guard.reason,
        rule_ids: guard.ruleIds
      })
      return {
        allowed: false,
        reason: `Zero-Action Start violation: ${guard.reason}`,
        guardVerdict: guard.guardVerdict,
        degraded: false
      }
    }
    if (guard.verdict === 'unavailable') {
      requireCtx().logger?.error?.('Guard validation failed', {
        error: guard.message
      })
      return {
        allowed: false,
        reason: `Guard validation unavailable (NeuroStrata core degraded): ${guard.message}`,
        degraded: true
      }
    }
    return { allowed: true }
  }

  function trackFromTurn(turn: ConversationTurn): void {
    const lower = turn.content.toLowerCase()
    if (
      !lower.includes('neurostrata_task_claim') &&
      !lower.includes('neurostrata_task_update') &&
      !lower.includes('neurostrata_task_complete')
    )
      return
    const taskId = /(?<![\w-])id["'\s]*[:=]\s*["']([^"']+)[""']/.exec(
      turn.content
    )?.[1]
    // Turn content is caller-controlled text: it never names this session
    // (#517). Only the host-provided turn.sessionId may scope the working set.
    if (
      lower.includes('neurostrata_task_claim') ||
      lower.includes('neurostrata_task_complete') ||
      (lower.includes('neurostrata_task_update') && lower.includes('note'))
    ) {
      resetMutationsSinceNote(
        turn.sessionId ?? activeSessionId,
        taskId ?? activeTaskId,
        sessionProjectDir ?? process.cwd()
      )
    }
    if (lower.includes('neurostrata_task_complete')) activeTaskId = null
    else if (taskId) activeTaskId = taskId
  }

  async function onTurnEnd(turn: ConversationTurn): Promise<void> {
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
  async function observeTurnEnd(turn: ConversationTurn): Promise<void> {
    trackFromTurn(turn)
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

    if (!config.intentDetection.enabled || turn.role === 'system') return
    if (text.includes('neurostrata_task_create')) return
    const signals = detectTaskIntentsLocal(text)
    if (signals.length === 0 || !config.intentDetection.injectReminder) return
    const markers = signals.map((signal) => signal.marker).join(', ')
    await requireCtx().conversation?.injectSystemMessage?.(
      `[NeuroStrata] Task intent detected (${markers}) but no neurostrata_task_create in this turn. Consider creating a task to track this work.`
    )
  }

  return {
    id: 'neurostrata-openclaw',
    setup: openClawInitialize,
    initialize: openClawInitialize,
    handleHookEvent,
    onTurnEnd,
    resetState: resetOpenClawState
  }
}

export default createOpenClawShim()
