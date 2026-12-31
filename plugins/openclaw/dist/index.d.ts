/**
 * Fail-closed recognition of a single read-only / verification shell segment.
 * Only an explicit allowlist passes; anything else is treated as mutating.
 */
function asShellRecord(value) {
    return typeof value === 'object' && value !== null
        ? value
        : {};
}
function stripMatchingQuotes(token) {
    const t = trimShellBlanks(token);
    if (t.length >= 2) {
        const first = t[0];
        const last = t[t.length - 1];
        if ((first === '"' && last === '"') || (first === "'" && last === "'")) {
            return t.slice(1, -1);
        }
    }
    return t;
}
/** Delete and force tokens that keep a read-only command under the guard.
 *  Mirrors `src/formal_kernel.rs::has_denied_shell_token`. */
const DENIED_SHELL_TOKENS = [
    'force',
    '--delete',
    '--dele',
    '--no-verify',
    '-X',
    '-f',
    '-F',
    ':refs',
    '-d'
];
function hasDeniedShellToken(segment) {
    return DENIED_SHELL_TOKENS.some((token) => segment.includes(token));
}
/** The blanks bash splits words on. Unicode whitespace (U+00A0, U+0085,
 *  U+FEFF) stays inside a word, so it never separates or ends one here.
 *  Mirrors `src/formal_kernel.rs::is_shell_blank`. */
function isShellBlank(ch) {
    return ch === ' ' || ch === '\t' || ch === '\n';
}
/** Index scan from both ends: an end-anchored blank regex retries from every
 *  position of a long internal blank run, which is quadratic. Mirrors
 *  `str::trim_matches(is_shell_blank)` in `src/formal_kernel.rs`. */
function trimShellBlanks(text) {
    let start = 0;
    let end = text.length;
    while (start < end && isShellBlank(text[start]))
        start++;
    while (end > start && isShellBlank(text[end - 1]))
        end--;
    return text.slice(start, end);
}
const ODD_WHITESPACE = /[\v\f\r\u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000\ufeff]/;
/** Whitespace that is not a shell blank: the union of Rust
 *  `char::is_whitespace` and JavaScript `\s`, minus space, tab and LF. A
 *  shell may split words on some of these (PowerShell does on U+00A0), so a
 *  command holding one is never exempt. Mirrors
 *  `src/formal_kernel.rs::is_odd_whitespace`. */
function isOddWhitespace(ch) {
    return ch.length === 1 && ODD_WHITESPACE.test(ch);
}
/** RFC 8259 insignificant whitespace: space, tab, LF, CR. Used only to find
 *  a JSON envelope. Mirrors `src/formal_kernel.rs::is_json_whitespace`. */
function isJsonWhitespace(ch) {
    return ch === ' ' || ch === '\t' || ch === '\n' || ch === '\r';
}
function trimJsonWhitespace(text) {
    let start = 0;
    let end = text.length;
    while (start < end && isJsonWhitespace(text[start]))
        start++;
    while (end > start && isJsonWhitespace(text[end - 1]))
        end--;
    return text.slice(start, end);
}
/** The only characters a read-only segment may hold besides the blanks that
 *  separate its words; anything the shell could expand or reinterpret into a
 *  hidden flag falls outside it. Mirrors
 *  `src/formal_kernel.rs::is_plain_shell_char`. */
function isPlainShellChar(ch) {
    return /^[A-Za-z0-9._\-/=:,@+]$/.test(ch);
}
/** Every word of the segment (split on space and tab) is plain text.
 *  Mirrors `src/formal_kernel.rs::is_plain_shell_segment`. */
function isPlainShellSegment(segment) {
    return Array.from(segment).every((ch) => ch === ' ' || ch === '\t' || isPlainShellChar(ch));
}
/** find's actions that run commands, delete, or write files. The `-f`
 *  token denylist masks `-fls` and `-fprint*` today; they stay listed so a
 *  change to that denylist cannot open them. Mirrors
 *  `src/formal_kernel.rs::is_find_denied_arg`. */
export function isFindDeniedArg(arg) {
    return (['-exec', '-execdir', '-ok', '-okdir', '-delete', '-fls'].includes(arg) ||
        arg.startsWith('-fprint'));
}
/**
 * Verdict for one segment of a shell command (no chain operators or
 * redirects; `isZeroActionExemptShellPayload` refuses those first).
 */
function isZeroActionExemptShellSegment(segment) {
    const s = trimShellBlanks(segment);
    if (s.replace(/&&/g, '').includes('&'))
        return false;
    let tokens = s
        .split(/[ \t\n]+/)
        .filter(Boolean)
        .map(stripMatchingQuotes);
    // Counted, then sliced once, so a long prefix stays linear.
    let envCount = 0;
    while (envCount < tokens.length &&
        /^[A-Za-z_][A-Za-z0-9_]*=/.test(tokens[envCount]))
        envCount++;
    const envPrefixed = envCount > 0;
    tokens = tokens.slice(envCount);
    if (tokens.length === 0)
        return false;
    const bin = tokens[0].replace(/\\/g, '/').split('/').pop() ?? '';
    const args = tokens.slice(1);
    const hasFlag = (flags) => args.some((arg) => flags.some((flag) => arg === flag ||
        (flag.startsWith('--')
            ? arg.startsWith(`${flag}=`)
            : arg.startsWith(flag))));
    if (bin === 'git') {
        // An index, not repeated slicing, so a long option run stays linear.
        let start = 0;
        while (start < args.length) {
            const head = args[start];
            if (head === '-C' || head === '--git-dir' || head === '--work-tree') {
                start += 2;
            }
            else if (head === '--no-pager' ||
                head === '-P' ||
                head === '--no-optional-locks' ||
                head.startsWith('--git-dir=') ||
                head.startsWith('--work-tree=')) {
                start += 1;
            }
            else {
                break;
            }
        }
        const rest = args.slice(start);
        const sub = rest[0];
        const subArgs = rest.slice(1);
        // Fail closed on every way to force a push: bundled short flags (-vf,
        // -uf), forced refspecs (+main), destructive remote operations, --dele*,
        // --no-verify, and empty-source :refspec. Short bundle d|f is only
        // checked before '=' and only for a real short cluster (not -oformat).
        if (sub === 'push') {
            const isMutatingPush = subArgs.some((a) => {
                if (a.startsWith('+'))
                    return true;
                if (a.startsWith('--force'))
                    return true;
                if (a === '--mirror' || a === '--delete' || a === '--prune')
                    return true;
                if (a.startsWith('--dele'))
                    return true;
                if (a === '--no-verify')
                    return true;
                if (a.startsWith(':') && a.length > 1)
                    return true;
                if (a.startsWith('-') && !a.startsWith('--')) {
                    const bundle = a.split('=')[0];
                    const letters = bundle.slice(1);
                    // Parse the short-option cluster left-to-right: `-o` (--push-option)
                    // consumes the rest as its attached value, so only flags appearing
                    // before it decide mutability (`-fometa` = `-f -o meta`).
                    for (const ch of letters) {
                        if (!/[A-Za-z]/.test(ch))
                            break;
                        if (ch === 'f' || ch === 'd')
                            return true;
                        if (ch === 'o')
                            break;
                    }
                }
                return false;
            });
            if (isMutatingPush)
                return false;
        }
        if ([
            'push',
            'pull',
            'fetch',
            'status',
            'log',
            'diff',
            'show',
            'rev-parse'
        ].includes(sub)) {
            return !hasFlag([
                '--output',
                '-O',
                '--ext-diff',
                '--textconv',
                '--exec',
                '-x',
                '--upload-pack',
                '--receive-pack'
            ]);
        }
        if (sub === 'stash')
            return ((subArgs[0] === 'list' || subArgs[0] === 'show') &&
                !hasFlag([
                    '--output',
                    '-O',
                    '--ext-diff',
                    '--textconv',
                    '--exec',
                    '-x',
                    '--upload-pack',
                    '--receive-pack'
                ]));
        if (sub === 'branch') {
            return (subArgs.length > 0 &&
                subArgs.every((arg) => ['--show-current', '-a', '-r', '--list', '-v', '-vv'].includes(arg)));
        }
        return false;
    }
    if (bin === 'neurostrata-mcp') {
        if (args[0] === 'task' || args[0] === 'doc-gate')
            return true;
        return args[0] === 'synaptic-mesh' && args[1] === 'status';
    }
    if (bin === 'cargo') {
        const rest = args[0]?.startsWith('+') ? args.slice(1) : args;
        return [
            'test',
            'check',
            'clippy',
            'bench',
            'metadata',
            'tree',
            'version',
            '--version'
        ].includes(rest[0]);
    }
    if (bin === 'gh') {
        if (args[0] === 'pr')
            return ['view', 'list', 'checks', 'status', 'diff'].includes(args[1]);
        if (args[0] === 'issue')
            return ['view', 'list', 'status'].includes(args[1]);
        if (args[0] === 'run')
            return ['view', 'list', 'watch'].includes(args[1]);
        if (args[0] === 'api') {
            return !hasFlag([
                '-X',
                '--method',
                '-f',
                '-F',
                '--field',
                '--raw-field',
                '--input'
            ]);
        }
        return false;
    }
    if (bin === 'node') {
        return args.some((arg) => arg === '--test' || arg.endsWith('test.mjs'));
    }
    if (bin === 'gate-receipt.sh' || bin === 'check-include-str-targets.sh')
        return true;
    if (bin === 'bash') {
        const next = args[0] ?? '';
        return (next.endsWith('gate-receipt.sh') ||
            next.endsWith('check-include-str-targets.sh'));
    }
    if (bin === 'rustc')
        return args[0] === '--version' || args[0] === '-V';
    // Plainly read-only commands: they print and never write a file. Only
    // their plainest form is exempt: a bare head, no env-assignment prefix,
    // only plain characters and no delete or force token. Anything else takes
    // the guard.
    const readOnly = ['cd', 'ls', 'cat', 'head', 'tail', 'wc', 'grep', 'find'];
    if (readOnly.includes(bin) &&
        (envPrefixed ||
            tokens[0] !== bin ||
            !isPlainShellSegment(s) ||
            hasDeniedShellToken(s)))
        return false;
    if (['cd', 'ls', 'cat', 'head', 'tail', 'wc', 'grep'].includes(bin))
        return true;
    if (bin === 'find')
        return !args.some(isFindDeniedArg);
    return false;
}
/**
 * True only for shell tools whose payload is provably read-only/verification.
 * JSON payloads are unwrapped via `command`/`cmd`; substitutions, any
 * redirect, and chains containing any mutating segment fail closed.
 */
export function isZeroActionExemptShellPayload(actionType, payloadOrCommand) {
    if (!['bash', 'shell', 'command', 'exec'].includes(String(actionType).toLowerCase()))
        return false;
    let command = payloadOrCommand;
    // Envelope detection skips JSON whitespace (CR included, so a CRLF before
    // `{` still unwraps); the command text itself keeps the shell-blank rules.
    const trimmed = trimJsonWhitespace(payloadOrCommand);
    if (trimmed.startsWith('{')) {
        let parsed;
        try {
            parsed = asShellRecord(JSON.parse(trimmed));
        }
        catch {
            return false;
        }
        // Kept untrimmed: Unicode whitespace stays part of the command, as in
        // the kernel.
        const pick = (value) => typeof value === 'string' && trimShellBlanks(value) !== ''
            ? value
            : undefined;
        command = pick(parsed.command) ?? pick(parsed.cmd) ?? '';
    }
    // Every arm splits words on shell blanks only, but PowerShell also splits
    // on Unicode whitespace: `git -C x\u00a0-c\u00a0core.fsmonitor=calc status`
    // is one word here and a `-c` flag there. Such a command is never exempt.
    if (Array.from(command).some(isOddWhitespace))
        return false;
    if (command.includes('`') || command.includes('$('))
        return false;
    const cmd = trimShellBlanks(command);
    if (!cmd || cmd.includes('>') || cmd.includes('<'))
        return false;
    // A lone '&' backgrounds the command; splitting on it would hide the operator.
    if (cmd.replace(/&&/g, '').includes('&'))
        return false;
    const segments = cmd
        .split(/[;\n|&]+/)
        .map(trimShellBlanks)
        .filter(Boolean);
    return segments.length > 0 && segments.every(isZeroActionExemptShellSegment);
}
/**
 * @neurostrata/plugin-core — Shared ESM implementation for all NeuroStrata harness adapters.
 *
 * Zero `require()` calls and zero external npm runtime dependencies. Only Node built-ins
 * (node:crypto, node:fs, node:os, node:path) are imported. Every harness adapter
 * (opencode, claude, codex, github-cli, openclaw, hermes) re-exports this module and
 * builds one plugin via `createHarnessPlugin`.
 *
 * Implements:
 *  - Bug 2: findProjectRoot / discoverProjectNamespace / resolveConfig (never hardcodes "NeuroStrata")
 *  - Bug 3: canonical TOOL_CLASSIFICATION + is*Tool predicates + OpenCode V2 Code Mode inspector
 *  - Bug 4: handleHookEvent / handleClaudeHookEvent (PreToolUse guard + subagent + recall)
 *  - Bug 5: prefetchMemoriesForFile + formatFileTouchRecallBlock + recordLocalSessionQuery + execute.after recall delivery
 *  - Enhancement 1: resolveActiveTaskFromDaemon (daemon-backed active task/session state)
 *  - Enhancement 2 & 3: buildSubagentContextHeader / injectSubagentPrompt / extractRepoFilePaths / guardSubagentPromptInjection
 *  - Enhancement 5: shared core architecture across all harness plugins
 */
export declare const DEFAULT_ENDPOINT = "http://127.0.0.1:34343/mcp";
export declare const DEFAULT_TOKEN_FILE = "daemon.token";
export declare const REQUIRED_TOOLS: string[];
export interface PluginConfig {
    namespace: string;
    endpoint: string;
    bearerToken: string | null;
    tokenFile: string | null;
    strictMode: boolean;
    requestTimeoutMs: number;
    intentDetection: {
        enabled: boolean;
        injectReminder: boolean;
    };
    /** Resolved project root directory (set in initialize from ctx.location / cwd). */
    projectRoot?: string;
}
/** Alias kept for readability in handler signatures (event, config: ResolvedConfig). */
export type ResolvedConfig = PluginConfig;
/** Allowlist namespace/task tokens before code-span interpolation (#316). */
export declare function sanitizeSubagentHeaderToken(value: string): string;
/**
 * Resolve `namespace` in strict priority order, the same order as
 * `neurostrata-mcp namespace resolve`:
 *  1. the project root marker (`.NeuroStrata/config.json`, findRootMarker(cwd))
 *  2. pluginConfig.namespace (the harness config; non-empty trimmed string)
 *  3. process.env.NEUROSTRATA_NAMESPACE (trimmed, one quote pair stripped and
 *     validated by `usableNamespace`, the CLI's `usable_env_namespace` rule)
 *  4. discoverProjectNamespace(cwd)
 * Never falls back to a hardcoded "NeuroStrata".
 */
export declare function resolveConfig(pluginConfig?: unknown, cwd?: string): PluginConfig;
/** Which walk found a project root marker. */
export type RootMarkerVia = 'own' | 'main' | 'nogit';
export interface FoundRootMarker {
    /** The project root, in the start path's own checkout. */
    root: string;
    namespace: string;
    via: RootMarkerVia;
}
/**
 * A namespace value as written, or undefined when it is not one: empty, an
 * unexpanded variable, or anything but `[A-Za-z0-9_.:-]` starting with a
 * letter or digit. The Rust installer's `usable_namespace` rule.
 */
export declare function usableNamespace(raw: unknown): string | undefined;
/**
 * The marker that decides `startDir`'s project root, or null. `startDir`
 * must be absolute on this host; for a file the walk starts at its folder.
 *  1. Own checkout: from the start folder up to its checkout top, inclusive;
 *     the deepest marker wins.
 *  2. Linked worktree: the start folder mapped into the main checkout,
 *     walked from its nearest existing folder up to the main checkout's top,
 *     never entering a folder with its own `.git`. Steps 1 and 2 both run;
 *     the deeper marker wins, at equal depth the own checkout's.
 *  3. Outside git: the first marker above the start folder.
 * When the winning marker cannot be read the answer is null, with one
 * warning line naming the file: the caller falls back to the other namespace
 * sources, never to a marker further up.
 */
export declare function findRootMarker(startDir: string): FoundRootMarker | null;
/**
 * Walk up from resolve(startDir) looking for `.git` (dir or file); return the
 * directory containing it. A symlinked or otherwise non-regular `.git` marker
 * is ignored (same rule as `checkoutTop`) so a planted link cannot anchor the
 * root to an arbitrary gitdir. With no `.git` above (pass 2), the nearest
 * folder holding a valid project marker (`.NeuroStrata/config.json`), else the
 * nearest folder holding `.NeuroStrata` other than the home folder, else
 * resolve(startDir).
 */
export declare function findProjectRoot(startDir?: string, home?: string): string;
/**
 * The namespace `harness`'s plugin config names for the project at
 * `projectDir`, read from its checkout's top, then (for a linked worktree,
 * whose untracked configs usually live only in the main checkout) the main
 * checkout's; outside git from `projectDir` itself. Empty when none names a
 * usable namespace.
 *
 * `runnerDir` is the folder of the hook runner the installer wrote,
 * `<root>/.NeuroStrata/plugins/<harness>/`. The session's checkout is read
 * FIRST, then the installer's root: a shared runner must not answer for
 * another project (#378 F5). A config that exists but cannot be read or
 * parsed is reported and fails closed, never falling through to env/folder
 * discovery (#378 F9).
 */
export declare function readHarnessConfig(harness: string, projectDir: string, runnerDir?: string): {
    namespace?: string;
};
/** J-19: one normalized wait for every timer. Invalid overrides fall back;
 *  valid ones are clamped to what setTimeout can represent (above 2^31-1 ms
 *  Node fires almost immediately, which is the opposite of a long wait). */
export declare function wsEffectiveTimeoutMs(requested: number | undefined, fallback: number): number;
interface SessionLockTestHooks {
    afterLockCreated?: (info: {
        lockPath: string;
        breakPath: string;
        token: string;
    }) => void;
    afterBreakAcquired?: (info: {
        lockPath: string;
        breakPath: string;
        token: string;
    }) => void;
    beforeBreakRecheck?: (info: {
        breakPath: string;
    }) => void;
    beforeBreakRename?: (info: {
        breakPath: string;
    }) => void;
    beforeLockOpen?: (info: {
        path: string;
    }) => void;
    /** Injects a stat failure at the session-file preflight. */
    beforePreflightStat?: (info: {
        path: string;
    }) => void;
    /** Injects a stat failure just before a release re-verifies its entry. */
    beforeReleaseStat?: (info: {
        path: string;
    }) => void;
    /** Runs between a release's verification and its identity recheck. */
    beforeReleaseRecheck?: (info: {
        path: string;
    }) => void;
    /** Injects a release-time unlink failure. */
    beforeReleaseUnlink?: (info: {
        path: string;
    }) => void;
    /** Injects a rename failure in the replace-with-retry path. */
    beforeRenameReplace?: (info: {
        from: string;
        to: string;
    }) => void;
    /** Treats `EPERM`/`EBUSY` as the Windows busy states on any host. */
    windowsBusy?: boolean;
}
export interface SessionFileLockTestHandle {
    lockPath: string;
    breakPath: string;
    token: string;
}
/**
 * Internal seams for the deterministic race tests in `test.mjs`. Production
 * callers never touch this.
 */
export declare const __sessionFileLockTest: {
    acquire(sessionPath: string, timeoutMs?: number): SessionFileLockTestHandle | null;
    release(handle: SessionFileLockTestHandle, deadline?: number): void;
    /** Rename over an existing file with the busy retry, for busy-class tests. */
    renameReplacing(from: string, to: string): void;
    /** The busy predicate with the Windows state forced on or off. */
    busyError(code: string, windowsBusy: boolean): boolean;
    /** Recover a stale marker using its current snapshot, for gate tests. */
    recoverStaleBreak(breakPath: string): boolean;
    setHooks(hooks: SessionLockTestHooks | null): void;
};
type SessionFileState = Record<string, unknown> | null;
/**
 * Read-modify-write `active_session.json` under the shared create_new/wx
 * lock. `mutator` receives the parsed object (`null` when the file is
 * missing) and returns the object to write, or `undefined` to leave the file
 * unchanged. An unparsable file is never overwritten. `maxBytes` bounds the
 * read: a file over the limit is refused untouched, which keeps a large or
 * corrupt payload from being buffered or replaced. Returns whether the
 * mutation ran (the write may still have failed, which is logged).
 */
export declare function mutateSessionFileLocked(projectRoot: string, sessionPath: string, mutator: (current: SessionFileState) => SessionFileState | undefined, maxBytes?: number): boolean;
/**
 * The project folder a CLI hook runner resolves its namespace from. Claude
 * Code starts a new hook process per event, and the event's `cwd` follows
 * every `cd`, so for Claude this is the session's project folder:
 * `CLAUDE_PROJECT_DIR`, which Claude Code exports to hook processes as the
 * project root where the session started. Without it, the folder recorded
 * for this session at SessionStart (`claude_session_dirs` in
 * `.NeuroStrata/active_session.json`; never the home folder's), else the
 * event's `cwd`. Other harnesses use the event's `cwd`, else the process's.
 *
 * SessionStart also fires on resume, clear and compact, when the event's
 * `cwd` may have moved: a folder already recorded for the session is kept.
 * The file is replaced whole (temp + rename), and never when it exists but
 * cannot be parsed, so the other fields it holds are not lost.
 */
export declare function resolveHookProjectDir(harness: string, event?: Record<string, unknown>, env?: Record<string, string | undefined>, home?: string): string;
/**
 * The bare `neurostrata_<tool>` name of a NeuroStrata MCP tool, however a
 * harness spells it (`mcp__<server>__neurostrata_task_claim` in Claude Code,
 * `<server>_neurostrata_task_claim` in OpenCode, `<server>.neurostrata_task_claim`).
 * Any other name comes back unchanged. Every check against a NeuroStrata
 * tool name goes through this, or the prefixed names real harnesses send
 * never match.
 */
export declare function canonicalToolName(toolName: string): string;
/**
 * Whether `toolName` is one of [SESSION_SCOPED_TOOLS], bare or as a harness
 * spells an MCP tool (see [canonicalToolName]).
 */
export declare function isSessionScopedTool(toolName: string): boolean;
/**
 * Claim scope from a linked worktree (design 6.5): `neurostrata_task_claim`
 * and `neurostrata_get_snapshot` without `worktree`, `project_root` or `cwd`
 * are scoped by the daemon to the namespace's registry root, the main
 * checkout when a marker applies. This passes the session's project folder
 * as `worktree` instead. Changes `args` in place; true when it did.
 */
export declare function addSessionWorktree(toolName: string, args: Record<string, unknown>, projectDir: string | undefined): boolean;
/**
 * Stamp the harness's own session id on every task-scoped call and graph-first
 * lookup (#433 point 2). A claim records the id, an update carries it even when
 * the agent passed none (a holderless update becomes the caller's claim), a
 * completion attributes its receipt; a lookup records its ledger row and its receipt can renew a claim.
 * A subagent's call also gets the harness's `agent_id` (the daemon's holder
 * check counts it as its session's); without one the call is the session's
 * own, so an agent_id the agent made up is dropped. An OpenCode subagent runs
 * as a child session with an id of its own, so [callerSession] sends it as its
 * top-level session with the child as `agent_id`. Changes `args` in place;
 * true when it did.
 */
export declare function stampHarnessSessionId(toolName: string, args: Record<string, unknown>, hostSessionId: string | undefined, hostAgentId?: string): boolean;
/** Records that `child` is a subagent session of `parent`. */
export declare function recordSessionParent(child: string, parent: string): void;
/** Reads the map an earlier load of the plugin kept for `folder`. */
export declare function loadSessionParents(folder: string): void;
/**
 * Learn `sessionId`'s ancestors from the host when the event stream has not
 * recorded them. Fail-soft: a failed lookup marks the session unresolved, and
 * the working-set writers treat that as not a root, so a stale child can
 * never replace its parent's record on a guess. Nested children resolve too,
 * bounded and cycle-safe. A harness without a session lookup keeps the old
 * behavior: an unknown session is a root.
 */
export declare function resolveSessionParent(sessionId: string | undefined, folder?: string): Promise<void>;
/** The top-level session of `id`: itself unless it is a known subagent's. */
export declare function rootSessionOf(id: string): string;
/**
 * The caller of a call in the shape the daemon reads: the top-level session
 * and, for a subagent, its id. `agentId` is the harness's subagent id when it
 * gives one (Claude Code, Codex); an OpenCode child session is its own agent
 * id.
 */
export declare function callerSession(sessionId: string, agentId?: string): {
    sessionId: string;
    agentId?: string;
};
/**
 * 1. Walk up to findProjectRoot(startDir) checking <dir>/.NeuroStrata/session_queries.json;
 *    if it parses as JSON with a non-empty string .namespace, return it trimmed.
 * 2. Otherwise return basename(findProjectRoot(startDir)) || "default".
 */
export declare function discoverProjectNamespace(startDir?: string): string;
/**
 * Resolve the project root from an OpenCode V2 host context, falling back
 * through ctx fields to process.cwd(). Priority:
 *   1. ctx.location.project.canonical
 *   2. ctx.location.project.root
 *   3. ctx.location.directory
 *   4. ctx.projectDir
 *   5. ctx.directory
 *   6. ctx.cwd
 *   7. process.cwd()
 */
export declare function resolveProjectRoot(ctx?: any): string;
export declare function daemonTokenPath(tokenFile?: string | null): string;
export declare function loadDaemonToken(tokenFile?: string | null): string | null;
export declare function buildHeaders(token: string | null): Record<string, string>;
export interface JsonRpcRequest {
    jsonrpc: '2.0';
    id: number;
    method: string;
    params?: unknown;
}
export interface JsonRpcResponse {
    jsonrpc?: string;
    id?: number | string | null;
    result?: unknown;
    error?: {
        code?: number;
        message?: string;
    };
}
export interface McpToolResult {
    content?: Array<{
        type?: string;
        text?: string;
    }>;
    isError?: boolean;
}
export declare function buildToolCallRequest(id: number, name: string, args: unknown): JsonRpcRequest;
export declare function buildToolsListRequest(id: number): JsonRpcRequest;
export declare function extractToolText(result: unknown): string;
export declare function extractToolNames(result: unknown): string[];
export type SessionEventKind = 'start' | 'end' | 'compact';
/** One lifecycle report, sent to the daemon as the `report` argument of the
 *  plugin-only MCP tool `neurostrata_session_report`. */
export interface SessionEventBody {
    namespace: string;
    session_id: string;
    folder: string;
    kind: SessionEventKind;
    reason?: string;
    replaces?: string;
    replaced_ended?: boolean;
    excerpt?: string;
    /** When the event happened (ISO), stamped when the report is queued:
     *  the daemon's handover grace runs from it, not from a late flush. */
    occurred_at?: string;
    /** Only the daemon's recall epoch starts over; nothing else is applied. */
    recall_only?: boolean;
    /** The report's identity, the same on every send of it: once its
     *  occurred_at is too old for the daemon to trust, an end resent after a
     *  revival is still known as the end already applied, not a new one. */
    event_id?: string;
}
/** A hook must finish within the harness budget even when the daemon hangs. */
export declare const SESSION_EVENT_TIMEOUT_MS = 1500;
/** Reports kept for a retry, oldest dropped first. */
export declare const SESSION_EVENT_PENDING_MAX = 10;
/** End/compact TTL: below daemon OCCURRED_AT_SKEW_SECS (300s) minus 10s margin. */
export declare const SESSION_EVENT_PENDING_TTL_MS: number;
/** Start TTL: start is trusted longer and opens a recall epoch, so keep 10m. */
export declare const SESSION_EVENT_START_PENDING_TTL_MS: number;
/** Future skew allowed before a queued stamp is treated as not live. */
export declare const SESSION_EVENT_FUTURE_SKEW_MS: number;
/** A handoff note the daemon shows a starting session. */
export interface SessionHandoff {
    task_id?: string;
    title?: string;
    at?: string;
    reason?: string;
    note?: string;
}
export interface SessionEventResult {
    ok: boolean;
    status: number;
    handoffs?: SessionHandoff[];
    /** The daemon answered with an error about this report alone. */
    answered?: boolean;
}
/**
 * The handoffs a starting session should read first, one line each; empty
 * when there are none.
 */
export declare function renderHandoffs(handoffs: SessionHandoff[] | undefined): string;
/** The binding of a daemon client: a hash of its endpoint and token. A
 *  planter who cannot read the token cannot forge an entry that matches. */
export declare function sessionEventAuthBinding(endpoint: string, token: string | null): string;
/**
 * Keeps a report for a retry in `active_session.json` (#467's lock). Its
 * excerpt is not written: `transcriptPath` is, and the excerpt is read from
 * it again when the report goes out.
 */
export declare function queuePendingSessionEvent(projectRoot: string, body: SessionEventBody, now?: number, transcriptPath?: string, auth?: string, tokenless?: boolean): boolean;
export declare class NeuroStrataMCPClient {
    private readonly endpoint;
    private token;
    private readonly formerBindings;
    private readonly timeoutMs;
    private requestId;
    /** The last call to end ran into its time limit. In memory only: the next
     *  hook is a new process and asks again. */
    hangs: boolean;
    /** The same for the last lifecycle report. */
    private reportHung;
    /** An untracked rules call was answered beside a call that was slow. */
    answeredBeside: boolean;
    /** Project folder whose queue of lifecycle reports this client sends. That
     *  file alone tells which reports the daemon may not have yet. */
    private queueRoot;
    /** The queue may hold a report that no flush is sending. */
    private flushDue;
    /** Sessions and agents this process works for: those whose reports it queued
     *  and those that its calls named, until it reports their end. */
    private readonly hosted;
    /** Reports sent but not answered yet, by id. */
    private readonly sending;
    /** Reports not to send again before `retryOtherReports`, by id: those that
     *  got no answer in time, and other sessions' reports that failed at all. */
    private readonly failedReports;
    /** Queued reports that wait here for their turn, by id, with the answer if a
     *  flush of this client sent one meanwhile. Another process can trim one
     *  from the file, so its reset counts from here too. */
    private readonly waiting;
    /** Sessions with a report that the queue file did not take. */
    private readonly unsaved;
    /** The last flush before a call; it can outlast that call's time limit. */
    private lastFlush;
    /** Daemon context epoch last seen per bounded session key.
     *  a clear or compaction in another process advances it, so a touch
     *  sends the stale known_epoch and the daemon re-sends what the caller
     *  may have lost (F0373). Empty after a restart: the first touch then
     *  sends no known_epoch and adopts the epoch from the daemon's reply. */
    private contextEpochs;
    /** Daemon memory advisory captured on the last errored tool call, drained by
     *  the plugin's execute.after handler so the agent sees it as a suffix line
     *  rather than an opaque throw. Cleared on every callTool. */
    private pendingDaemonAdvisory;
    constructor(options: {
        endpoint: string;
        token: string | null;
        timeoutMs: number;
    });
    /** Names this daemon address and token without giving the token away. */
    authBinding(): string;
    /** Uses `token` from the next request on. Reports this client queued under
     *  the old one stay its own: left behind, a compaction would never reach
     *  the daemon and rules would count as still held. */
    replaceToken(token: string): void;
    private ownsReport;
    /** Waits while nothing listens at the endpoint, for at most
     *  `DAEMON_START_WAIT_MS`. True when it had to wait and something listens
     *  now. A wait that nobody awaits (`background`) does not keep an ending
     *  process alive. */
    waitForStart(background?: boolean): Promise<boolean>;
    /** Drain the advisory captured by the last errored callTool, if any. */
    flushPendingAdvisory(): string | null;
    /** Notes whom this process works for. A start that waited for one of them can
     *  go out now. */
    private host;
    /** Flush queued reports for watched folder, those of the sessions or agents
     *  in `callers` first; false if any remain. Does not wait for a flush that
     *  runs already. */
    flushWatchedSessionEvents(...callers: (string | null | undefined)[]): Promise<boolean>;
    /** Sends what waits in the queue for this session, and nothing else. Does
     *  not wait for it when the last report got no answer in time: every model
     *  call would wait that long again. */
    flushOwnSessionEvents(sessionId: string): Promise<void>;
    /** Waits at most `timeoutMs` for a flush that still has a start of this
     *  session to send: its answer can name a handoff note. */
    startAnswered(sessionId: string, timeoutMs: number): Promise<void>;
    /** This client's reports in the queue file; null when it can't be read. */
    private queuedReports;
    /** `timeoutMs` bounds the whole call, queued reports included; without it
     *  the request alone has the client's own timeout. `skipReports` leaves
     *  queued reports to the next call, for one whose answer they can't change.
     *  Aborting `controller` with a reason ends a request nobody needs; `hangs`
     *  stays as it is then. */
    callTool(name: string, args: unknown, timeoutMs?: number, skipReports?: boolean, controller?: AbortController): Promise<string>;
    /** Send one lifecycle report as MCP tool call; never throws. */
    postSessionEvent(body: SessionEventBody): Promise<SessionEventResult>;
    /** Sends the report `id`, or waits with whoever is sending it already. */
    private sendOnce;
    /** True when the queue holds a report other than an end for this session or
     *  agent (for any, without a session), so the daemon may not have its reset
     *  yet, or when that is not known: the queue can't be read, or a report
     *  could not be put there. Sends the queue first, for at most `timeoutMs`. */
    recallEpochUnsure(sessionId?: string | null, agentId?: string | null, timeoutMs?: number): Promise<boolean>;
    /** The daemon's context epoch this process last saw for a session, if
     *  any. Unknown after a restart: the touch then sends no known_epoch and
     *  its reply gives the value (F0373). */
    knownContextEpoch(key: string): number | undefined;
    /** Adopts the daemon's epoch from a file-touch reply. */
    noteContextEpoch(key: string, epoch: unknown): void;
    /** One report, one request: a JSON-RPC `tools/call` with the body under
     *  `arguments.report`, posted to the endpoint every tool call uses. Not
     *  through callTool, which flushes pending reports first. One abort
     *  covers the headers and the body. */
    private postSessionEventOnce;
    /** Sends a report after those queued before it. */
    sendSessionEvent(rawBody: SessionEventBody, projectRoot: string, transcriptPath?: string): Promise<SessionEventResult>;
    /** Puts a report into the queue file at once and returns what sends it. It
     *  leaves the file when the daemon answered it or it is too old, so a runner
     *  killed in between loses nothing (issue #767 / neurostrata-a6q2). */
    queueSessionEvent(rawBody: SessionEventBody, projectRoot: string, transcriptPath?: string): () => Promise<SessionEventResult>;
    /**
     * Sends the reports pending for `projectRoot`, oldest first, removing each
     * from the file once the daemon answers it. Returns false when a report
     * is still retriable (see sessionEventRetriable); that report and the
     * later ones stay. The reports of `callers` go before all others, with those
     * of the sessions they replace or are replaced by. The call first
     * clears `failedReports`, so all are tried again. Each
     * request has its own SESSION_EVENT_TIMEOUT_MS, so a flush of several
     * reports can take longer. A report is not resent
     * once the daemon answered it 2xx, except for a reply `error` or an older
     * daemon, because the daemon may have applied it; but two runners can
     * still send the same report, and a replay is not always a no-op (a
     * repeated start, compact or clear starts the recall epoch over again).
     */
    flushSessionEvents(projectRoot: string, ...callers: (string | null | undefined)[]): Promise<boolean>;
    /** Lets the next flush try failed reports again. A process that serves one
     *  hook needs it only for a call that the agent makes to NeuroStrata. */
    retryOtherReports(): void;
    /**
     * As `flushSessionEvents`; tells what stopped it: a report of `callers`,
     * another one that the daemon answered with an error, or no usable answer.
     * A flush stops at a report in `failedReports` instead of sending it again:
     * each call of a hook would pay for the same failure. A report of `callers`
     * is sent again if its failure was quick. Once a report got no answer, no
     * other session's is tried: a trimmed queue may no longer hold the failed one.
     * `newId` is an entry that the caller is about to send: only earlier ones go
     * out, those of `callers` in any case. `gone`: it is no longer queued.
     */
    private sendQueuedReports;
    /** Bind the folder whose pending reports go out before the next call. */
    watchPendingSessionEvents(projectRoot: string): void;
    listToolNames(timeoutMs?: number): Promise<string[]>;
    private post;
}
export interface GuardValidateResult {
    verdict: 'pass' | 'reject';
    bucket: string;
    reasons: string[];
    constraints: string[];
    notes: string[];
    rule_ids: string[];
}
export declare function parseGuardValidate(text: string): GuardValidateResult;
export type AdapterState = 'uninitialized' | 'ready' | 'degraded' | 'unavailable';
export interface AdapterStatus {
    state: AdapterState;
    endpoint: string;
    namespace: string;
    authenticated: boolean;
    missingTools: string[];
    lastError?: string;
    updatedAt: string;
}
export declare function adapterStatus(): AdapterStatus;
export interface TaskIntentSignal {
    marker: string;
    excerpt: string;
}
export declare const MARKERS: readonly [string, string][];
export declare const NEGATION_PREFIXES: string[];
export declare function detectTaskIntentsLocal(text: string): TaskIntentSignal[];
export interface ProvenanceSpan {
    turn_id?: string;
    role?: string;
    source_tool?: string;
    channel?: string;
    evidence_quote?: string;
    quote?: string;
    char_range?: [number, number];
    parent_task_id?: string;
    confidence?: number;
}
export interface Turn {
    role: string;
    content: string;
    turn_id?: string;
    source_tool?: string;
    channel?: string;
    parent_task_id?: string;
}
export interface TurnCandidate {
    kind: 'task_obligation' | 'memory_candidate';
    category?: 'fact' | 'decision' | 'rule_candidate';
    title: string;
    description?: string;
    confidence: number;
    auto_commit: boolean;
    provenance: ProvenanceSpan;
}
export interface ConceptualBridge {
    source_id?: string;
    via_id?: string;
    target_id?: string;
    target_domain?: string;
    target_type?: string;
    target_summary?: string;
    path?: string;
}
/**
 * Extract task-obligation candidates from a turn's content. Detects local
 * task-intent markers (TODO:, FIXME:, follow-up:, ...) via
 * `detectTaskIntentsLocal` and attaches a provenance span
 * (turn_id, role, source_tool, channel, evidence_quote, quote, char_range,
 * confidence) to each. Pure: no daemon interaction. Rule candidates are
 * never produced here (rule candidates never auto-promote).
 */
export declare function extractTurnCandidates(turn: Turn): TurnCandidate[];
/**
 * Post turn candidates fail-soft to the intake ledger via
 * `neurostrata_task_candidates` (`action: "record"`). Never throws: a missing
 * MCP client or a daemon error is swallowed so a turn is never blocked by
 * intake-ledger submission.
 */
export declare function postTurnCandidates(candidates: TurnCandidate[], namespace: string): Promise<void>;
/**
 * Extract de-duplicated conceptual bridges from `memories_for_file` hits.
 * Each hit may carry a `conceptual_bridges` array (source -> via -> target
 * 2-hop cross-domain paths). Bridges are de-duplicated by `path`.
 */
export declare function extractConceptualBridges(hits: unknown[]): ConceptualBridge[];
/**
 * Persist conceptual bridges into `.NeuroStrata/active_session.json` under
 * the `conceptual_bridges` key, merging with any existing fields so the
 * `sessionContextHandler` can inject them as `[NeuroStrata Conceptual Bridges]`.
 */
export declare function persistConceptualBridges(projectRoot: string, bridges: ConceptualBridge[], home?: string): void;
export declare const WORKING_SET_MAX_FRAME_BYTES = 4096;
/** Startup capability negotiation is a probe, not a request: session start
 *  must not wait out the full daemon request timeout on a cold daemon. */
export declare const STARTUP_CAPABILITY_TIMEOUT_MS = 750;
export declare const WORKING_SET_MAX_IDLE_TURNS = 3;
export declare const WORKING_SET_STUB_MAX_BYTES = 192;
export declare const WORKING_SET_MAX_ROOTS = 32;
export declare const WORKING_SET_MAX_YOUNG_GEN = 64;
export declare const WORKING_SET_MAX_STUBS = 128;
export declare const WORKING_SET_MAX_TOOL_STUBS = 128;
export declare const WORKING_SET_MAX_TOOL_DIGESTS = 128;
export declare const WORKING_SET_MAX_EVENT_IDS = 128;
export declare const WORKING_SET_MAX_INJECTION_KEYS = 128;
export declare const WORKING_SET_MAX_ACTIVE_SESSION_BYTES = 1048576;
/** Child sessions (OpenCode subagents) kept in their own slot of the shared
 *  file; the oldest entry is dropped first. */
export declare const WORKING_SET_MAX_CHILD_SESSIONS = 64;
/** @deprecated Whole read results are never shortened; retained for compatibility. */
export declare const TOOL_GC_INLINE_THRESHOLD_BYTES = 3072;
/** @deprecated Whole read results are never shortened; retained for compatibility. */
export declare const TOOL_GC_HEAD_BYTES = 512;
/** @deprecated Whole read results are never shortened; retained for compatibility. */
export declare const TOOL_GC_TAIL_BYTES = 512;
export declare const TOOL_GC_STUB_MAX_BYTES = 512;
export declare const WORKING_SET_SUMMARY_MAX_BYTES = 512;
/** The `ids:` manifest of a Golden Rules Not Shown line is one joined list, not
 *  one summary. It starts at the same 512-byte size as
 *  WORKING_SET_SUMMARY_MAX_BYTES but is a separate budget: changing the cap on
 *  a working-set line must not silently resize the id manifest (or the
 *  reverse). */
export declare const GOLDEN_RULES_NOT_SHOWN_IDS_MAX_BYTES = 512;
export declare const WORKING_SET_FRAME_OPEN = "[NeuroStrata Active Context]";
export declare const WORKING_SET_FRAME_CLOSE = "[NeuroStrata End Active Context]";
export declare const WORKING_SET_MAX_EDGES = 128;
export declare const WORKING_SET_STRIDE_MESSAGES = 8;
export declare const WORKING_SET_HOT_TAIL_MESSAGES = 12;
export declare const WORKING_SET_TIER0_OPEN = "[NeuroStrata Golden Rules \u2014 IMMORTAL PREFIX]";
export declare const WORKING_SET_TIER0_CLOSE = "[NeuroStrata End Immortal Prefix]";
export declare const WORKING_SET_STRIDE_MARKER = "[NeuroStrata Quantized History Stride ";
export type WorkingSetNodeKind = 'task_header'
/** @deprecated Never used. */
 | 'golden_rule' | 'file' | 'symbol' | 'memory' | 'ast_summary' | 'conceptual_bridge' | 'recall_text';
export type WorkingSetTier = 'Immortal' | 'PinnedRoot' | 'YoungGen' | 'EvictedStub';
export type WorkingSetGcAction = 'retain_full' | 'promote_to_young_gen' | 'demote_to_stub' | 'retain_stub';
export type WorkingSetCacheTier = 'Tier0SystemPrefix' | 'Tier1QuantizedHistory' | 'Tier2TailDelta' | 'EvictedHeapStub';
export type WorkingSetCacheTierTag = 'tier0_system_prefix' | 'tier1_quantized_history' | 'tier2_tail_delta' | 'evicted_heap_stub';
export type WorkingSetStrideAction = 'retain_raw_message' | 'fold_into_quantized_stub' | 'invalid_message_index';
export type WorkingSetEdgeKind = 'GOVERNS' | 'DEPENDS_ON' | 'CALLS' | 'IMPORTS' | 'CONCEPTUAL_BRIDGE' | 'EXTRACTED_FROM';
export interface WorkingSetEdge {
    from: string;
    to: string;
    kind: WorkingSetEdgeKind;
    weight_bps: number;
    last_touched_turn: number;
}
export interface WorkingSetStrideInput {
    total_messages: number;
    message_index: number;
    hot_tail_count: number;
    stride: number;
    is_protected_system_or_pinned: boolean;
}
export interface WorkingSetScope {
    projectRoot: string;
    projectId: string;
    namespace: string;
    sessionId: string;
    epoch: number;
}
export interface WorkingSetTouch {
    id: string;
    kind: Exclude<WorkingSetNodeKind, 'recall_text'>;
    path?: string;
    symbol?: string;
    memoryId?: string;
}
export interface WorkingSetExpansionRequest {
    id: string;
    expandTool: string;
    input: Record<string, unknown>;
}
export interface WorkingSetNode {
    id: string;
    kind: WorkingSetNodeKind;
    label: string;
    summary: string;
    governing_ids: string[];
    byte_cost: number;
    last_touched_turn: number;
    expand_tool: string;
    path?: string;
    symbol?: string;
    memory_type?: string;
}
export interface WorkingSetStub {
    id: string;
    kind: WorkingSetNodeKind;
    pointer: string;
    byte_cost: number;
    last_touched_turn: number;
    governing_ids: string[];
    path?: string;
    memory_type?: string;
    sha256?: string;
}
export interface ToolOutputStub {
    id: string;
    tool_name: string;
    rel_path: string;
    sha256: string;
    bytes: number;
    epoch: number;
    last_touched_turn: number;
    governing_ids: string[];
    pointer: string;
    byte_cost: number;
}
export interface ToolOutputDigest {
    id: string;
    project_id: string;
    path_key: string;
    tool_name: string;
    sha256: string;
    bytes: number;
    epoch: number;
    last_touched_turn: number;
    read_count: number;
}
export interface WorkingSetState {
    version: 1;
    /** @deprecated Never set. */
    golden_injected_fingerprint?: string;
    /** @deprecated Never set. */
    golden_injected_mac?: string;
    project_id: string;
    namespace: string;
    session_id: string;
    epoch: number;
    turn_seq: number;
    /** Retired counter, kept so older session files still load; nothing reads
     *  or advances it. */
    rule_window_seq: number;
    active_turn_id: string | null;
    recent_event_ids: string[];
    max_frame_bytes: 4096;
    max_idle_turns: number;
    used_frame_bytes: number;
    frame_fingerprint: string;
    last_injected_fingerprint: string;
    /** sha of the exact text the injection gate last delivered. Audit mark
     *  only: send decisions read
     *  `last_injected_fingerprint` (F0524/F0591). Empty when never delivered. */
    last_delivered_fingerprint: string;
    roots: WorkingSetNode[];
    young_gen: WorkingSetNode[];
    evicted_stubs: WorkingSetStub[];
    edges: WorkingSetEdge[];
    tool_output_stubs: ToolOutputStub[];
    tool_output_digests: ToolOutputDigest[];
}
export interface ActiveSessionState {
    /** The daemon's copy, shown only while it gives no answer. */
    golden_rules?: string[];
    namespace?: string;
    session_id?: string;
    task_id?: string;
    status?: string;
    conceptual_bridges?: unknown[];
    subagent_prompt_injection?: string;
    claude_session_dirs?: Record<string, string>;
    working_set?: WorkingSetState;
    [key: string]: unknown;
}
export type WorkingSetExpansion = (request: WorkingSetExpansionRequest) => Promise<WorkingSetNode | WorkingSetStub | null>;
/** Internal seams for the working-set tests in `test.mjs`. */
export declare const __workingSetTest: {
    projectId(projectRoot: string): string | null;
    truncateEscapedToken(text: string, maxBytes: number): string;
};
/** Mirrors the first-match Rust/Lean working-set decision table exactly. */
export declare function evaluateWorkingSetEviction(input: {
    tier: WorkingSetTier;
    turn_age: number;
    max_idle_turns: number;
    node_bytes: number;
    projected_frame_bytes: number;
    max_frame_bytes: number;
    is_re_referenced: boolean;
}): WorkingSetGcAction;
/** Rust `WorkingSetCacheTier::as_tag` mirror. */
export declare function workingSetCacheTierAsTag(tier: WorkingSetCacheTier): WorkingSetCacheTierTag;
/** Mirrors `evaluate_working_set_cache_tier` exactly. Tier 1 is state-only. */
export declare function evaluateWorkingSetCacheTier(tier: WorkingSetTier, hasSystemChannel: boolean): WorkingSetCacheTier;
/** Mirrors `compute_working_set_quantized_frontier` exactly. */
export declare function computeWorkingSetQuantizedFrontier(totalMessages: number, hotTailCount: number, stride: number): number;
/** Mirrors `evaluate_working_set_stride_fold` exactly (first match wins). */
export declare function evaluateWorkingSetStrideFold(input: WorkingSetStrideInput): WorkingSetStrideAction;
/** Load and strictly validate the reconstructible local L1 cache. */
export declare function loadWorkingSet(scopeInput: WorkingSetScope): Promise<WorkingSetState>;
/** Merge only working_set into a valid parent session file, best effort. */
export declare function persistWorkingSet(scopeInput: WorkingSetScope, stateInput: WorkingSetState): Promise<void>;
export declare const READ_FILE_TOOLS: Set<string>;
export declare const MUTATING_FILE_TOOLS: Set<string>;
export declare const SHELL_TOOLS: Set<string>;
export declare const MUTATING_TOOLS: Set<string>;
export declare const SUBAGENT_TOOLS: Set<string>;
export declare const CODE_EXEC_TOOLS: Set<string>;
export declare const TOOL_CLASSIFICATION: {
    READ_FILE_TOOLS: Set<string>;
    MUTATING_FILE_TOOLS: Set<string>;
    SHELL_TOOLS: Set<string>;
    MUTATING_TOOLS: Set<string>;
    SUBAGENT_TOOLS: Set<string>;
    CODE_EXEC_TOOLS: Set<string>;
};
export declare function isFileTouchTool(name: string): boolean;
export declare function isMutatingTool(name: string): boolean;
/** Apply TTL and deterministic pressure demotion without changing immortal nodes. */
export declare function sweepWorkingSet(stateInput: WorkingSetState): WorkingSetState;
/** Record typed graph edges with deterministic dedup, ordering, and cap. */
export declare function recordWorkingSetEdges(stateInput: WorkingSetState, edges: Array<Partial<WorkingSetEdge> & Pick<WorkingSetEdge, 'from' | 'to' | 'kind'>>): WorkingSetState;
/** Advance one deterministic turn, mark touches, and retry fitting page faults. */
export declare function advanceWorkingSetTurn(stateInput: WorkingSetState, namespace: string, sessionId: string, projectRoot: string, touched: WorkingSetTouch[], expand: WorkingSetExpansion): Promise<WorkingSetState>;
/**
 * @deprecated Read results always reach the agent whole. Retained for one
 * compatibility release; callers should use runWorkingSetToolCycle.
 */
export declare function dehydrateToolOutput(rawText: string, _toolName: string, _filePath: string | null, _governingIds: string[]): {
    text: string;
    dehydrated: boolean;
    digest?: ToolOutputDigest;
};
/** @deprecated Use recordReadOutput; this compatibility wrapper never cuts text. */
export declare function dehydrateRepeatedReadOutput(scopeInput: WorkingSetScope, rawText: string, toolName: string, filePath: string | null, governingIds: string[]): Promise<{
    text: string;
    dehydrated: boolean;
    digest?: ToolOutputDigest;
}>;
/**
 * Record a read result's digest and stub for the working-set frame. The
 * result itself always reaches the agent whole.
 */
export declare function recordReadOutput(scopeInput: WorkingSetScope, rawText: string, toolName: string, filePath: string | null, governingIds: string[]): Promise<void>;
/** Render one bounded, marker-safe frame; state nodes are never demoted here.
 *  The Golden Rules are a block of their own, never part of it. */
export declare function renderWorkingSetFrame(state: WorkingSetState, activeSession: Record<string, unknown>, 
/** @deprecated Without effect: a frame holds no rules. */
_options?: {
    omitGoldenRules?: boolean;
    rulesSent?: string;
}): {
    text: string;
    usedBytes: number;
    fingerprint: string;
    /** @deprecated Always empty. */
    goldenFingerprint: string;
    /** @deprecated Always `none`. */
    goldenBranch: 'none' | 'full' | 'partial';
};
/** Tier 2: volatile task/roots/young/edges/stubs; never invalidates tier 0.
 *  The Golden Rules are a block of their own, outside this budget. */
export declare function renderWorkingSetDeltaFrame(state: WorkingSetState, activeSession?: ActiveSessionState | null, 
/** `omitImmortalRules` is deprecated and without effect. */
options?: {
    omitImmortalRules?: boolean;
    maxBytes?: number;
}): {
    text: string;
    usedBytes: number;
    fingerprint: string;
};
/** Deterministic compaction checkpoint; replaces a lossy host LLM summary. It
 *  carries no Golden Rules: a copy here would outlive a correction, and the
 *  next model call brings the current list. */
export declare function renderWorkingSetCompactionSummary(state: WorkingSetState, activeSession?: ActiveSessionState | null): string;
/** Tier 1: fold pre-frontier history into stride-stable deterministic stubs. */
export declare function projectWorkingSetMessages(messages: unknown[], state: WorkingSetState, options?: {
    hotTailCount?: number;
    stride?: number;
}): {
    messages: unknown[];
    quantizedFrontier: number;
    foldedCount: number;
};
/** Append a system part of the plugin's own, or replace the one added before.
 *  `marker` starts its text; without it the text is a Golden Rules block. */
export declare function upsertWorkingSetSystemPrefix(system: unknown[], text: string, marker?: string): boolean;
/** Put the one volatile delta last, without touching the host's messages. */
export declare function upsertWorkingSetMessageTailDelta(messages: unknown[], deltaText: string): boolean;
/** Upsert one mutable frame using context[], content, then additionalContext. */
export declare function upsertWorkingSetFrame(sink: unknown, frame: string): boolean;
/** Puts the Golden Rules block into a sink: a system list, or an object with
 *  one, or with context[], content or additionalContext. Replaces only a
 *  complete block between our own rules markers; an empty block removes it. */
export declare function upsertRulesBlock(sink: unknown, block: string): boolean;
/** Whether a rendered frame without rules says anything besides its header:
 *  an active task there, or any line of its own. */
export declare function workingSetFrameHasContent(frame: string): boolean;
/** Brings the frame in a sink up to date: a changed frame goes in, an earlier
 *  one of ours is replaced, or removed when there is nothing to show, so that
 *  no finished task stays. An unchanged frame is not added to a sink without
 *  one. */
export declare function deliverWorkingSetFrame(sink: unknown, frame: string, changed: boolean): boolean;
/**
 * active_session.json is one file per project folder, and its top-level task
 * fields name the latest claim there, whichever session made it. The daemon
 * also keeps each session's own claim under `sessions` (keyed by the claim's
 * session id). A session with its own entry sees that task; a session without
 * one fails closed when the file carries the per-session map, because the
 * top-level task may belong to another session (#517). A file without the map
 * (an older daemon) keeps the top-level task, as before the map existed.
 */
export declare function sessionOwnParent(parent: Record<string, unknown>, sessionId: string | undefined): Record<string, unknown>;
export declare function wsSyncBridges(state: WorkingSetState, parent: Record<string, unknown>): void;
/** Observe or advance one native turn, deduplicating native event/turn identity. */
export declare function runWorkingSetTurnBoundary(scopeInput: WorkingSetScope, eventId?: string, turnId?: string, preserveFingerprints?: boolean): Promise<{
    frame: string;
    fingerprint: string;
    /** @deprecated Never set: a frame holds no rules. */
    goldenFingerprint?: string;
    changed: boolean;
    duplicateEvent?: boolean;
}>;
/** Render current state without advancing turns or marking touches. */
export declare function runWorkingSetContextCycle(scopeInput: WorkingSetScope, eventId?: string, 
/** False when the frame may not be shown: `workingSetInjection` marks it. */
markShown?: boolean): Promise<{
    frame: string;
    fingerprint: string;
    /** @deprecated Never set: a frame holds no rules. */
    goldenFingerprint?: string;
    changed: boolean;
    hadOwnState: boolean;
}>;
/** Pre-turn activation: mark anchors, spread edges, and persist L1 state. */
export declare function runWorkingSetPromptCycle(input: {
    scope: WorkingSetScope;
    promptText: string;
    turnId?: string;
    eventId?: string;
}): Promise<{
    frame: string;
    fingerprint: string;
    /** @deprecated Never set: a frame holds no rules. */
    goldenFingerprint?: string;
    changed: boolean;
    activatedIds: string[];
}>;
/** Mark deterministic file/symbol/memory touches without advancing the turn. */
export declare function markWorkingSetTouches(scopeInput: WorkingSetScope, touched: WorkingSetTouch[], eventId?: string): Promise<void>;
/** Shared tool cycle: observe touches, record the read, and return one frame. */
export declare function runWorkingSetToolCycle(input: {
    scope: WorkingSetScope;
    turnId?: string;
    eventId?: string;
    toolName: string;
    toolInput: unknown;
    rawText: string | null;
    outputIsText: boolean;
    isError: boolean;
    advanceTurn: boolean;
    subagent?: boolean;
}): Promise<{
    frame: string;
    fingerprint: string;
    /** @deprecated Never set: a frame holds no rules. */
    goldenFingerprint?: string;
    changed: boolean;
    /** @deprecated Results are never replaced; always null. */
    replacementText: null;
    /** @deprecated Results are never shortened; always false. */
    dehydrated: false;
}>;
/** What a working-set cycle tells the injection gate about the frame it
 *  decided on. */
interface WorkingSetInjectionCycle {
    changed: boolean;
    frame?: string;
}
/**
 * What a hook appends for the working-set frame: the frame without the Golden
 * Rules (`addHookRules` adds those) at a session start and on a changed cycle.
 * A subagent shares its parent's session id, so with `subagent` nothing is
 * recorded as sent. It never throws: a Stop hook that fails blocks the turn
 * end, so any error falls back to the cycle's own frame.
 */
export declare function workingSetInjection(scope: WorkingSetScope, cycle: WorkingSetInjectionCycle, options?: {
    sessionStart?: boolean;
    subagent?: boolean;
    /** A frame without room is not recorded (`fittingFrame`). Its cycle must
     *  have recorded none either: `markShown` false, or `subagent` true. */
    fits?: HookFits;
}): Promise<string>;
/** Whether a hook has room for a text: now, or `alone` in it. */
type HookFits = (text: string, alone?: boolean) => boolean;
/**
 * Write only the injection fingerprints inside the session file lock, so a
 * parallel hook's roots and touches survive.
 */
export declare function persistFrameMarks(scope: WorkingSetScope, last: string | null, delivered?: string): Promise<void>;
export declare function isReadOnlyInspectionTool(name: string): boolean;
export declare function isSubagentTool(name: string): boolean;
/**
 * Whether a hook event comes from a subagent. A subagent shares its parent's
 * session id, so a missed signal lets it use up what the main agent is owed: a
 * changed frame, or a rule. Every field the hosts are known to send is
 * consulted.
 */
export declare function isSubagentEvent(event: any): boolean;
export declare function isCodeExecTool(name: string): boolean;
export interface CodeModeInspection {
    /** @deprecated Never set. */
    memoryMutated?: boolean;
    id?: string;
    completedId?: string;
    completedIds: string[];
    sessionId?: string;
    note?: string;
    taskClaimed?: boolean;
    taskUpdated?: boolean;
    taskCompleted?: boolean;
    queriedFiles: string[];
}
/**
 * Inspect JS code strings passed to OpenCode V2 `execute` (Code Mode).
 * Detects neurostrata_task_claim / _update / _complete / _memories_for_file
 * calls in order and extracts id / session_id / note / path arguments from
 * each matched call's own argument slice.
 */
export declare function inspectCodeModeExecution(code: string): CodeModeInspection;
/**
 * The max_chars sent with a file-touch lookup: the daemon returns memories
 * whole, and pointers for the rest, within this size; nothing is cut. Claude
 * Code replaces a hook string over 10,000 characters with a 2,000-character
 * preview. 6,500 leaves room for the heading and the AST line, which reached
 * 2,770 characters in the recall baseline.
 */
export declare const PREFETCH_MAX_CHARS = 6500;
/**
 * The daemon answers at most 6 files per file_touch (FILE_TOUCH_MAX_FILES).
 * An older daemon's per-file fallback keeps the same cap and names the rest,
 * so no file disappears silently.
 */
export declare const LEGACY_FILE_TOUCH_MAX_FILES = 6;
/** The session fields of a file-touch call; empty for a stateless one. */
type TouchSession = {
    session_id?: string;
    agent_id?: string;
};
declare function boundedSessionKey(session: TouchSession): string;
declare function giveBackKey(namespace: string, session: TouchSession): string;
/** Adds `requests` to `map`'s list for `key`, once each, newest kept, and
 *  bounds the list by bytes rather than by a small entry count: an outage
 *  that fails 65 give-backs must not lose the oldest one silently (F0382).
 *  `collapseOnOverflow` replaces an overflowing queue with a recovery marker
 *  instead of dropping ids that may have no other way to be forgotten, and
 *  `evictKeys: false` keeps every session key. */
declare function appendBounded(map: Map<string, string[]>, key: string, requests: string[], options?: {
    collapseOnOverflow?: string;
    evictKeys?: boolean;
    onKeyEvict?: (key: string) => void;
}): void;
/** Remembers that `key`'s failed give-back queue was evicted at the session
 *  key bound, bounded by key count, so its next touch sends one wildcard. */
declare function noteGiveBackEvicted(key: string, now?: number): void;
/** Whether `key` should send an eviction wildcard on this touch: its queue
 *  was evicted and the record is still fresh, expired lazily. A queued
 *  give-back does not suppress it: the wildcard covers those requests too,
 *  so a new failed request queued before the next touch is not lost. */
declare function giveBackOverflowRecovery(key: string, now?: number): boolean;
/** Test handle for the bounded give-back bookkeeping (F0377/F0382). */
export declare const __giveBackTest: {
    sessionKey: typeof boundedSessionKey;
    giveBackKey: typeof giveBackKey;
    appendBounded: typeof appendBounded;
    failed: () => Map<string, string[]>;
    maxBytes: number;
    maxEntries: number;
    maxKeys: number;
    forgetAllMarker: string;
    evicted: () => Map<string, number>;
    noteEvicted: typeof noteGiveBackEvicted;
    recovery: typeof giveBackOverflowRecovery;
    resetEvicted: () => void;
    recoveryWindowMs: number;
};
/** This bundle takes its Golden Rules from the daemon. The daemon looks for
 *  this export before it stops writing rules to the session file. */
export declare const RULES_FROM_DAEMON = true;
interface GoldenRule {
    id: string;
    text: string;
}
export type GoldenRulesReply = {
    status: 'ok';
    rules: GoldenRule[];
    /** Ids of owed rules that did not fit. */
    notShown: string[];
    /** Their number, when `notShown` does not name all. */
    leftOut?: number;
    /** Settles or gives back every rule of this reply; absent when the
     *  daemon recorded nothing. */
    request?: string;
    /** The whole list was asked for, and this may not be all of it. */
    partial?: true;
} | {
    status: 'failed';
    reason: 'no_answer' | 'refused' | 'read_failed' | 'malformed' | 'unsupported';
};
/**
 * Asks the daemon for Golden Rules. `tracked`: those this context does not
 * hold yet, pending until the caller settles or gives back `request`. `whole`:
 * every rule each time, for a host that rebuilds its prompt.
 * `contextEmptied` makes the daemon forget what this context held; when this
 * call cannot make it forget, the session's next call does.
 * `maxBytes` is kept within what the daemon takes. No room still sends the
 * smallest limit, because leaving it out would lift the limit.
 * `deadlineMs` bounds everything done here, the give-back after a failure
 * included; a give-back with no time left waits for the session's next call.
 */
export declare function fetchGoldenRules(opts: {
    namespace: string;
    sessionId?: string | null;
    agentId?: string | null;
    mode: 'tracked' | 'whole';
    /** `tracked`, with every rule in the reply, also those the context holds. */
    wholeList?: boolean;
    maxBytes?: number;
    /** Ids the reply leaves out: they stay owed and are in `notShown`. */
    skip?: string[];
    contextEmptied?: boolean;
    deadlineMs?: number;
    /** Ends the request when aborted with a reason. */
    controller?: AbortController;
}): Promise<GoldenRulesReply>;
/** The Golden Rules block of `reply`: each rule whole on one line, then the
 *  left-out line, or the line that says the read failed. Empty when no rule is
 *  owed. Null when the block's `size` is over `room`, for a failed reply too: on
 *  null, check `reply.status` to tell a failed read from rules that do not
 *  fit. `stale` puts the may-be-out-of-date line above the rules. */
export declare function renderGoldenRules(reply: GoldenRulesReply, room: number, stale?: boolean, size?: (text: string) => number): string | null;
/** How much text one reply to `event` normally carries to the model, as
 *  `hookTextSize` counts it; 0 when the host shows the model none. Infinity at
 *  Copilot CLI's session start. Without a `hookHardLimit` (OpenCode's hook
 *  runner, Cursor and Antigravity among others) one longer rule may go over
 *  it. */
export declare function hookRoom(harness: string, event: string): number;
/**
 * The Golden Rules block a hook adds to its reply; empty when this context
 * holds every rule. It asks inside `deadlineMs`: with the free room; with a
 * third of it when escaping made the block too long; without a limit when
 * no owed rule fits the free room; for the first of several rules alone; for
 * those behind one that fits no hook. The last three may take `hardRoom`, for
 * which the caller drops other text. A whole rule goes before the line that
 * names the rest. A rule over `hardRoom` goes whole with `noHardLimit`;
 * otherwise it stays owed, the hook asks again without it, and a hook that
 * shows no rule names it, given room for one id, and counts the owed ones.
 * Without any limit (`room` Infinity, Copilot CLI's session start) a
 * context that owes every rule takes the whole list at once: the hooks after it
 * have a limit that a long rule never fits.
 * `size` measures text in the unit of the rooms.
 * Without that room a session `start` says they come later, and any other hook
 * says nothing. What is shown is settled
 * once the reply is written; everything else, and all of it with
 * `undelivered`, is given back then. So is the wildcard of `contextEmptied`
 * when no ask took it: no room, no time left or an exception. Once a call of
 * this hook has run into its time limit, nothing here is asked or given back,
 * unless a call beside it was answered (`besideSlowCall`).
 */
export declare function rulesForHook(opts: {
    namespace: string;
    sessionId?: string;
    agentId?: string;
    room: number;
    hardRoom?: number;
    size?: (text: string) => number;
    noHardLimit?: boolean;
    contextEmptied?: boolean;
    deadlineMs?: number;
    undelivered?: boolean;
    start?: boolean;
    /** The launch brief in the same reply: a rule it holds whole is not added
     *  again, only recorded. */
    brief?: string;
    /** Shows the daemon's saved rules when it answers no ask. */
    saved?: boolean;
    /** Runs when the read worked and there is nothing to add. */
    onNone?: () => void;
    /** The text is the daemon's answer, not a failure or only names. */
    onAnswer?: () => void;
}): Promise<string>;
/**
 * Puts the owed Golden Rules above the text of a finished hook reply, and below
 * it a handoff note that only this hook's own calls brought: a start report
 * that failed is sent again with the next call, after the frame was built.
 */
export declare function addHookRules<T extends object>(harness: string, name: string, event: Record<string, unknown>, reply: T, startedAt?: number, written?: (text: string) => string): Promise<T>;
/** The handoff note that a start sent from the queue brought, for a hook that
 *  shows it; given once. */
export declare function lateStartHandoffs(sessionId: string | undefined): Promise<string>;
/** `addHookRules` for a host with a reply format of its own: takes the text the
 *  hook would show and returns it with the rules. Only for hooks whose text
 *  the host shows; `name` is Claude Code's name for the event. Within the
 *  host's limit the rules go first, then `note`, the handoffs (named by task
 *  when they don't fit), then what `frame` returns for the room left.
 *  `written`: what the hook writes for a text, where the limit counts that. */
export declare function withHookRules(harness: string, name: string, event: Record<string, unknown>, text: string, startedAt?: number, more?: {
    note?: string;
    frame?: (fits: HookFits) => Promise<string>;
    written?: (text: string) => string;
}): Promise<string>;
/** The Golden Rules block for a host that rebuilds its prompt on every model
 *  call: the newest whole list held once this call's own read, `onAnswer` and
 *  `work` (which must not reject) have ended. Calls count in the order they
 *  started, so a late reply never replaces a newer one. Empty when the project
 *  has no rules. */
export declare function currentRulesBlock(namespace: string, projectRoot: string, onAnswer?: () => Promise<unknown>, work?: Promise<unknown>): Promise<string>;
/** `currentRulesBlock`, asked now, once `work` has ended, well or not: the
 *  rules go above what `work` puts into the host's text. */
export declare function rulesBlockAfter(namespace: string, projectRoot: string, work: Promise<unknown>, onAnswer?: () => Promise<unknown>): Promise<string>;
/** Key of one remembered memory: namespace, id and content revision. */
declare function beforeHandledKey(namespace: string, memoryId: string, revision?: string): string;
/** Records the memories a before-handler lookup delivered for `path`. An
 *  entry without `memoryKey` pairs a pointer-only delivery by path. */
declare function recordBeforeHandled(namespace: string, entries: {
    memoryKey?: string;
    path: string;
}[], session?: string, epoch?: number): void;
/** Consumes one fresh record for `path` that `session` and `epoch` may pair
 *  with; true when the after handler can skip its duplicate lookup. */
declare function consumeBeforeHandled(namespace: string, path: string, session?: string, epoch?: number): boolean;
/** Test handle for the file-touch pair bookkeeping. */
export declare const __fileTouchDedupTest: {
    key: typeof beforeHandledKey;
    ttlMs: number;
    maxEntries: number;
    record: typeof recordBeforeHandled;
    consume: typeof consumeBeforeHandled;
    size: () => number;
    reset: () => void;
};
export interface FileMemoryHit {
    id: string;
    valid_from: string;
    memory_type: string;
    content: string;
}
export declare function parseFileMemoryHits(text: string): FileMemoryHit[];
/** The governing memories of one touched file, as a file touch shows them. */
export interface FileRecall {
    path: string;
    /** The name the block is shown under: the daemon's resolved_path. */
    label: string;
    snippets: string[];
    /** The memories shown whole, as `id:valid_from`: the pair key the after
     *  handler consumes (F0372). Pointers are not delivered content. */
    memoryIds: string[];
    /** A pointer (`not_shown`) was among the snippets: a path-level pair lets
     *  the after handler skip its duplicate lookup. Error and not-looked-up
     *  lines are snippets too, but they are not pointers: their lookup still
     *  has to happen. */
    hasPointer: boolean;
    /** The file-touch call that recorded it as sent. */
    request?: string;
}
/**
 * Recall the governing memories of the files one tool call touches: one
 * neurostrata_context_plan file_touch call. The daemon looks each file up as
 * neurostrata_memories_for_file does (no AST line) and leaves out what this
 * session, or `agentId`'s context, already got this epoch. On an error or a
 * timeout nothing is shown and the request is given back (forget_request),
 * because the daemon may still finish it and record memories never shown.
 */
export declare function prefetchMemoriesForFiles(namespace: string, filePaths: string[], opts?: {
    recordLedgerDir?: string;
    projectRoot?: string;
    sessionId?: string | null;
    agentId?: string | null;
    /** A harness that reports no context reset: every call is stateless. */
    stateless?: boolean;
    /** Held until confirmed: what it sends counts as delivered only once the
     *  caller settles it (the guard allowed the call and the agent got the
     *  reply). Until then it keeps no other touch from sending the same
     *  memories. */
    pending?: boolean;
}): Promise<FileRecall[]>;
/**
 * [`prefetchMemoriesForFiles`] for one file: its snippets, confirmed as
 * delivered since they go to the caller.
 * `opts.resolved.path` receives the daemon's `resolved_path`, the recall label.
 */
export declare function prefetchMemoriesForFile(namespace: string, filePath: string, opts?: Parameters<typeof prefetchMemoriesForFiles>[2] & {
    resolved?: {
        path?: string;
    };
}): Promise<string[]>;
/** The recall block of a file touch: one section per file with snippets. */
export declare function formatFileTouchRecallBlocks(recalls: FileRecall[]): string;
type RecallRef = Pick<FileRecall, 'path' | 'request'>;
/** Called by a per-hook runner before it handles its one event; `false`
 *  turns it back off (tests). */
export declare function deferHookReplyConfirmation(on?: boolean): void;
/** Runs the confirmations held back for this process, once. The argument
 *  is accepted for callers that pass the reply; it is not needed. */
export declare function hookReplyWritten(_reply?: unknown): Promise<void>;
/**
 * Mark recalls as delivered: their memories were handed to the caller, so
 * the dedup state stays and a later touch of the same file does not
 * re-inject them. A pending touch (every session touch: the guard may deny an edit, and a
 * reply may not reach the agent) is settled on the daemon (local map only as
 * fallback when the daemon call fails).
 */
export declare function confirmPrefetchDelivery(namespace: string, recalls: RecallRef[]): Promise<void>;
/**
 * Give back what recalls recorded as sent when they were never delivered
 * (the guard denied the edit), so the allowed retry still sees the
 * governing rules. By request: another call's record of the same rule
 * stays.
 */
export declare function restorePrefetchDelivery(namespace: string, recalls: RecallRef[]): Promise<void>;
export declare function formatFileTouchRecallBlock(filePath: string, snippets: string[]): string;
export declare const SUBAGENT_CONTEXT_MARKER = "### NeuroStrata Task & Graph Context";
export declare function isReadOnlySubagentAgent(agentId?: string | null): boolean;
/** Resolve the subagent agent id from the fields harnesses use to name it. */
export declare function resolveSubagentAgentId(target: Record<string, unknown>): string | undefined;
/** Code-Mode harnesses (OpenCode V2) expose MCP via `execute` + tools.neurostrata.*. */
export declare function detectCodeMode(ctx?: any, cfg?: PluginConfig): boolean;
export interface SubagentHeaderOptions {
    agentId?: string | null;
    codeMode?: boolean;
}
/**
 * Render a value inside a markdown backtick code span without allowing a
 * breakout: backticks close the span and newlines end its line, so both are
 * collapsed to single spaces. The namespace is not privileged input — it can
 * arrive from a committed `.NeuroStrata/session_queries.json`, plugin config,
 * or an environment variable — so every header interpolation goes through
 * here (issue #316).
 */
export declare function markdownCodeSpanValue(value: unknown): string;
/**
 * Public header builder: sanitizes the two caller-supplied values before
 * rendering (issue #316).
 */
export declare function buildSubagentContextHeader(namespace: string, taskId: string | null, extraContext?: string, options?: SubagentHeaderOptions): string;
export declare function injectSubagentPrompt(target: Record<string, unknown>, namespace: string, taskId: string | null, extraContext?: string, options?: SubagentHeaderOptions): boolean;
export declare function extractRepoFilePaths(promptText: string): string[];
/**
 * How the requested prompt block fared. `not_requested` is the lean listing
 * (`include_prompt_injection: false`); every other value answers a caller that
 * asked for the block. Subagent launch treats anything but `available` as a
 * denial: the Golden Rules are not optional context. `rules_unread`: the
 * daemon could not read the rules, so a brief without them proves nothing.
 */
export type PromptInjectionState = 'not_requested' | 'available' | 'missing' | 'malformed' | 'unavailable' | 'rules_unread';
/**
 * Resolve the active task from the daemon (fail-soft for task identity).
 * Caches activeTaskId and activeSessionId, never a block: each launch gets the
 * one its own listing carries. The promptInjectionState tells a caller that
 * asked for the block whether it is safe to launch a subagent.
 */
export declare function resolveActiveTaskFromDaemon(namespace: string, preferredTaskId: string | null, withPromptInjection: boolean, sessionId?: string | null, worktree?: string | null, fallbackToActiveTask?: boolean): Promise<{
    taskId: string | null;
    sessionId: string | null;
    promptInjection: string | null;
    promptInjectionState: PromptInjectionState;
}>;
/**
 * Strict counterpart of the fail-soft resolution: a caller about to launch a
 * subagent gets either the daemon-built Golden Rules block or a reason to
 * deny. It never falls back to the generic header. After a failed rules read
 * the denial carries the brief too, headed by the could-not-be-loaded line, for
 * a hook that cannot refuse the launch.
 */
export type SubagentPromptInjectionResult = {
    ok: true;
    taskId: string | null;
    injection: string;
} | {
    ok: false;
    reason: string;
    injection?: string;
};
export declare function resolveSubagentPromptInjection(namespace: string, preferredTaskId?: string | null, sessionId?: string | null): Promise<SubagentPromptInjectionResult>;
/**
 * Inject the Golden Rules into every prompt target or refuse the launch. Used
 * by every subagent launch path (core hooks and the harness shims), so a
 * daemon error, a malformed listing or a missing block can never degrade into
 * "allow with the generic header".
 */
export declare function guardSubagentPromptInjection(targets: Record<string, unknown>[], namespace: string, taskId?: string | null, sessionId?: string | null): Promise<{
    ok: boolean;
    reason?: string;
}>;
export declare let activeSessionId: string | null;
export declare let activeTaskId: string | null;
export declare let mutationsSinceNote: number;
/**
 * Per-(session, task, worktree) Breath mutation counters (#572) so mutations
 * in distinct worktrees or by distinct subagents do not share a scalar counter.
 */
export declare const mutationsByScope: Map<string, number>;
export declare function getMutationsSinceNote(sessionId?: string | null, taskId?: string | null, worktree?: string | null): number;
export declare function resetState(): void;
export declare function resetClientForTesting(): void;
export declare function getTrackingState(worktree?: string | null): {
    activeTaskId: string | null;
    activeSessionId: string | null;
    mutationsSinceNote: number;
};
/** Structured marker the daemon writes on its error/diagnostic channel when
 *  it reports buffer-pool / RSS pressure. Memory payloads and tool-result
 *  rows never carry it, so matching it can never misfire on user content. */
export declare const DAEMON_MEMORY_ADVICE_MARKER = "NEUROSTRATA_ADVICE[daemon_memory]";
/** Undelivered file-touch entries the plugin still holds. */
export declare function pendingPrefetchCountForTesting(): number;
/** Undelivered entries held for one session (symbol bucket for sessionless). */
export declare function pendingPrefetchCountForSessionForTesting(sessionId: string | null): number;
/** New touches refused because every session held only its last entry. */
export declare function pendingPrefetchRefusalCountForTesting(): number;
/** The pool's bounds, so tests derive from them instead of hardcoding. */
export declare function pendingPrefetchLimitsForTesting(): {
    perSession: number;
    total: number;
};
/** Test-only: seeds an oversize prestate through the same index the live
 *  pool uses, so the next insert must restore the invariant. */
export declare function seedOversizePendingPrefetchForTesting(sessionId: string, count: number): void;
export declare function resetAdvisoryStateForTesting(): void;
/** Drain the live client's pending advisory (if any). Returns-and-clears. */
export declare function flushPendingDaemonAdvisory(): string | null;
/** Pull the daemon memory advisory out of the error/diagnostic channel.
 * Only text carrying the marker is inspected — memory payloads and result
 * rows are never matched, so a memory that merely discusses
 * `NEUROSTRATA_BUFFER_POOL_BYTES` cannot synthesize an advisory. Returns the
 * guidance string once per 10-minute window, or `null` when already shown
 * or absent. */
export declare function extractDaemonMemoryAdvisory(errorChannelText: string | null | undefined, nowMs?: number): string | null;
export declare function wsRecallMemoryIds(block: string): string[];
export interface SessionEpochState {
    epoch: number;
    baselineInjectedEpoch: number;
    seenFiles: Set<string>;
}
/** Current epoch for a session (starts at 0, incremented by compaction). */
export declare function currentSessionEpoch(sessionId: string | null | undefined): number;
/** Increment the epoch and clear seen files so the next context hook re-injects. */
export declare function incrementSessionEpoch(sessionId: string | null | undefined): void;
export declare function sessionSeenFiles(sessionId: string | null | undefined): Set<string>;
export declare function resetSessionEpoch(sessionId: string | null | undefined): void;
export declare function resetAllSessionEpochs(): void;
/**
 * `session.hook("context")` handler. Reads `.NeuroStrata/active_session.json`
 * from the project root. Every event gets the daemon's Golden Rules as a block
 * of their own, whatever state the session file is in. An event with `system`
 * and `messages` lists (OpenCode) also gets the `[NeuroStrata Active Context]`
 * frame on every call, because the host rebuilds both lists for each model
 * call. Any other event gets the frame only when it changed.
 */
export declare function sessionContextHandler(event: any, config: ResolvedConfig): Promise<void>;
/** `session.hook("prompt")` handler: activate anchors before the model call. */
export declare function sessionPromptHandler(event: any, config: ResolvedConfig): Promise<{
    changed: boolean;
    activatedIds: string[];
}>;
/**
 * `session.hook("compaction")` handler. Increments the session epoch and
 * clears seen files, so the very next context hook re-injects the active
 * task / rules baseline.
 */
export declare function sessionCompactionHandler(event: any, config: ResolvedConfig): Promise<void>;
export declare const pendingRecallBlocks: string[];
export declare const pendingRecallByCall: Map<string, string>;
/** The files a tool call touches: its one path field, else every file its
 *  patch text names. */
export declare function extractFilePaths(args: Record<string, unknown>, altArgs?: Record<string, unknown>, rawPatch?: unknown): string[];
/**
 * Tool-name extraction for execute.after events. OpenCode V2 passes
 * `event.name`; V1 / Claude / Hermes pass `event.tool` / `event.tool_name`.
 * `event.toolName` is checked first.
 */
export declare function extractToolName(event: any): string;
/**
 * Read this session's active task_id from `.NeuroStrata/active_session.json`
 * so the plugin can forward it as parent_task_id on candidate submission,
 * reaching the server-side auto-commit gate (task_id.is_some()) from the live
 * hook. The session's own entry counts first; without one, a file carrying the
 * per-session map yields nothing (#517), and a file an older daemon wrote
 * without the map keeps the top-level task.
 */
export declare function readActiveTaskId(projectRoot: string, sessionId?: string | null): string | null;
export declare function initialize(ctx: any): Promise<void>;
export declare function handleHookEvent(event: Record<string, unknown>): Promise<Record<string, unknown>>;
export declare const handleClaudeHookEvent: typeof handleHookEvent;
export declare function onTurnEnd(turn: {
    role: 'user' | 'assistant';
    content: string;
}): Promise<void>;
export declare function fetchContextPlan(opts: {
    namespace: string;
    query?: string;
    file_path?: string;
    max_items?: number;
    max_bytes?: number;
    format?: 'json' | 'text';
    include_code_ast?: boolean;
    project_root?: string;
}): Promise<string>;
/** The handoff excerpt cap; the daemon caps too. */
export declare const HANDOFF_EXCERPT_MAX = 600;
/** How long after a Claude `/clear` end its start may claim the pairing. */
export declare const ENDING_SESSION_MAX_AGE_MS = 30000;
/**
 * The last assistant message in a JSONL transcript (Claude Code's
 * `{type: "assistant", message: {content}}` or Codex's
 * `{payload: {role: "assistant", content}}`), whitespace folded and cut to
 * `max` characters. Undefined when there is none or the file is unreadable.
 */
export declare function lastAssistantExcerpt(transcriptPath: string | undefined, max?: number): string | undefined;
/**
 * The session a starting one replaces, from harness facts only:
 * - Claude Code: a `clear` start in the same Claude process (`CLAUDE_PID`)
 *   and folder as a `clear` end recorded within ENDING_SESSION_MAX_AGE_MS
 *   (Claude runs that end to completion before the start).
 * - Codex: a `clear` start in the same Codex process
 *   (`NEUROSTRATA_HARNESS_PID`, set by the runner) and folder as the last
 *   start seen there; Codex ends the old session only later, so the daemon
 *   is told it ended (`replacedEnded`).
 * Any other start replaces nothing.
 */
export declare function findReplacedSession(event: Record<string, unknown>, env: Record<string, string | undefined>, state: Record<string, unknown> | null, folder: string, now?: number): {
    sessionId: string;
    replacedEnded: boolean;
    key: string;
    map: string;
} | undefined;
/**
 * Reports a compaction that no hook is told of: Antigravity only adds a line of
 * the type CHECKPOINT to the file at `transcriptPath`. Reads what was added
 * since the last hook, whose end the session file keeps. True when a new one
 * was found. A transcript that can't be read means none; never throws. While the
 * session file can't be read or written, an old checkpoint counts as new each
 * time: the daemon still records the rules then, so ignoring it could lose them.
 */
export declare function reportNewCheckpoint(event: Record<string, unknown>): Promise<boolean>;
/**
 * SessionEnd (`end`) and PreCompact (`compact`): asks the daemon to write the
 * handoff note on the session's tasks, and on `end` to end its claims. A
 * Claude `/clear` end first records itself under its Claude process, so the
 * start that follows can take its claims over. Never throws.
 */
export declare function writeSessionHandoff(event: Record<string, unknown>, env?: Record<string, string | undefined>): Promise<SessionEventResult | undefined>;
/**
 * SessionStart: reports the start, naming the session it replaces when the
 * harness facts show one (see findReplacedSession). Returns the daemon's
 * reply, whose `handoffs` the start frame shows. Never throws.
 */
export declare function reportSessionStart(event: Record<string, unknown>, env?: Record<string, string | undefined>): Promise<SessionEventResult | undefined>;
export declare function openCodeSessionReport(event: unknown, folder: string, notOurs: Set<string>, sessionDir?: string): SessionEventBody | undefined;
/**
 * Reads OpenCode's event stream (`ctx.event.subscribe()` returns an async
 * iterable) for the life of the plugin and reports each mapped event. A
 * stream that ends or fails stops the reports, never the plugin.
 */
export declare function watchOpenCodeSessions(stream: unknown, folder: string, sessionDir?: string): Promise<void>;
/** Whether this is Claude Code's hook in Cursor, which runs our own hook beside
 *  it, in no known order, and calls the conversation by the same id. Ours then
 *  brings the rules, the handoff note and the frame. Cursor gives every hook a
 *  `cursor_version` (its hooks page); Claude Code sends no such field. */
export declare function ourCursorHookRuns(event: Record<string, unknown>): boolean;
/** Whether Copilot CLI sent this input to Claude Code's hook. Claude Code never
 *  calls a start `new` and sends no timestamp. */
export declare function isClaudeHookInCopilot(event: Record<string, unknown>): boolean;
/**
 * The first step of a session start in every hook runner that can wait: hosts
 * start their MCP server, and with it the daemon, beside this hook and hold
 * the first model call for it. Runs before the start report, so that its
 * answer, the handoffs, is still shown. After a clear or compaction the MCP
 * server runs already and starts no daemon. Copilot CLI runs Claude Code's
 * hooks too, after its own: when our Copilot hook waited, that is enough.
 * With saved rules to show it does not wait; a later hook brings the rest.
 */
export declare function waitForStartingDaemon(harness: string, name: string, event: Record<string, unknown>): Promise<void>;
/**
 * A hook runner's lifecycle step, the same on every runner: SessionEnd and
 * PreCompact report the handoff; SessionStart reports the start and returns
 * the handoff text its frame shows. Event names match in any case (Copilot
 * CLI spells them in camelCase). Never throws; '' when there is nothing to
 * show.
 */
export declare function lifecycleHookStep(name: string, event: Record<string, unknown>, env?: Record<string, string | undefined>): Promise<string>;
/** @deprecated Nothing in the plugin uses this limit. */
export declare const WORKING_SET_GOLDEN_SUMMARY_MAX_BYTES: number;
/** @deprecated Nothing in the plugin uses this limit. */
export declare const WORKING_SET_TIER0_MAX_BYTES = 3072;
/** @deprecated The plugin no longer searches for a rule window. */
export declare const wsShaCallsForTesting: () => number;
/** @deprecated The plugin no longer chooses rules. */
export interface WsRuleWindow {
    body: string;
    fingerprint: string;
    branch: 'none' | 'full' | 'partial';
    start: number;
    shown: number;
}
/** @deprecated Always empty: `golden_rules` calls choose the rules. */
export declare function wsDecideRuleWindow(_input?: unknown): WsRuleWindow;
/** @deprecated Always empty, as `wsDecideRuleWindow`. */
export declare function renderRuleWindowForTesting(..._args: unknown[]): WsRuleWindow;
/** @deprecated Use `currentRulesBlock`. Says that the rules could not be
 *  loaded, because the session state no longer holds them. */
export declare function renderWorkingSetTier0Prefix(..._args: unknown[]): {
    text: string;
    usedBytes: number;
    fingerprint: string;
    goldenFingerprint: string;
    rulesLeftOut: boolean;
};
/** @deprecated The daemon records what was sent. */
export declare function recordWorkingSetFrameDelivered(..._args: unknown[]): Promise<void>;
/** @deprecated `golden` and `fallback` are not used. */
export declare function persistInjectionMarks(scope: WorkingSetScope, _golden: string, last: string | null, _fallback?: unknown, delivered?: string): Promise<void>;
/** @deprecated Always empty: every launch asks the daemon. */
export declare const cachedTaskInjection: Map<string, string | null>;
/** @deprecated The same empty map as `cachedTaskInjection`. */
export declare const cachedSubagentPromptByTask: Map<string, string | null>;
/** @deprecated Use `guardSubagentPromptInjection`, which also says why a
 *  launch must be refused. */
export declare function enrichAndInjectSubagentPrompt(target: Record<string, unknown>, namespace: string, taskId?: string | null): Promise<boolean>;
export declare function createHarnessPlugin(pluginId?: string, harnessName?: string): {
    id: string;
    name: string;
    setup: typeof initialize;
    initialize: typeof initialize;
    handleHookEvent: typeof handleHookEvent;
    handleClaudeHookEvent: typeof handleHookEvent;
    onTurnEnd: typeof onTurnEnd;
    fetchContextPlan: typeof fetchContextPlan;
    adapterStatus: typeof adapterStatus;
};
export interface OpenClawPluginContext {
    projectDir?: string;
    config?: Record<string, unknown>;
    hooks?: {
        beforeFileOp?: (handler: FileOpHandler) => void | Promise<void>;
        onTurnEnd?: (handler: TurnEndHandler) => void | Promise<void>;
    };
    conversation?: {
        injectSystemMessage?: (message: string) => void | Promise<void>;
    };
    logger?: {
        info?: (message: string, detail?: unknown) => void;
        warn?: (message: string, detail?: unknown) => void;
        error?: (message: string, detail?: unknown) => void;
    };
}
export interface FileOperation {
    type: 'write' | 'edit' | 'delete' | 'mkdir';
    path: string;
    content?: string;
    oldContent?: string;
    newContent?: string;
}
export interface FileOpResult {
    allowed: boolean;
    reason?: string;
    guardVerdict?: GuardValidateResult;
    degraded?: boolean;
}
export interface ConversationTurn {
    role: 'user' | 'assistant' | 'system';
    content: string;
    turnId?: string;
    sessionId?: string;
}
export type FileOpHandler = (op: FileOperation) => Promise<FileOpResult>;
export type TurnEndHandler = (turn: ConversationTurn) => Promise<void>;
declare const _default: {
    id: string;
    setup: (ctx: (Partial<OpenClawPluginContext> & Record<string, unknown>) | undefined) => Promise<void>;
    initialize: (ctx: (Partial<OpenClawPluginContext> & Record<string, unknown>) | undefined) => Promise<void>;
    handleHookEvent: (event: Record<string, unknown>) => Promise<Record<string, unknown>>;
    onTurnEnd: (turn: ConversationTurn) => Promise<void>;
    resetState: () => void;
};
export default _default;
//# sourceMappingURL=index.d.ts.map
