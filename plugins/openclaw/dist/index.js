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
// ──────────────────────────────────────────────────────────────────────
// Node built-ins only (ESM). Zero require(), zero external runtime deps.
// ──────────────────────────────────────────────────────────────────────
import { closeSync, constants, existsSync, fstatSync, fsyncSync, linkSync, lstatSync, mkdirSync, openSync, readFileSync, readSync, realpathSync, renameSync, statSync, unlinkSync, writeFileSync } from 'node:fs';
import { createHash, randomUUID } from 'node:crypto';
import { homedir } from 'node:os';
import { basename, dirname, join, relative, resolve, sep } from 'node:path';
// ──────────────────────────────────────────────────────────────────────
// Configuration
// ──────────────────────────────────────────────────────────────────────
export const DEFAULT_ENDPOINT = 'http://127.0.0.1:34343/mcp';
export const DEFAULT_TOKEN_FILE = 'daemon.token';
export const REQUIRED_TOOLS = [
    'neurostrata_guard_validate',
    'neurostrata_task_create'
];
const DEFAULT_CONFIG = {
    namespace: 'NeuroStrata',
    endpoint: DEFAULT_ENDPOINT,
    bearerToken: null,
    tokenFile: null,
    strictMode: true,
    requestTimeoutMs: 5000,
    intentDetection: { enabled: true, injectReminder: true }
};
function asRecord(value) {
    return typeof value === 'object' && value !== null
        ? value
        : {};
}
function firstRecord(...candidates) {
    for (const candidate of candidates) {
        if (typeof candidate === 'object' && candidate !== null) {
            return candidate;
        }
    }
    return {};
}
function asString(value) {
    return typeof value === 'string' && value.trim() !== ''
        ? value.trim()
        : undefined;
}
function asNumber(value) {
    return typeof value === 'number' && Number.isFinite(value) && value > 0
        ? value
        : undefined;
}
function asBoolean(value) {
    return typeof value === 'boolean' ? value : undefined;
}
/** Allowlist namespace/task tokens before code-span interpolation (#316). */
export function sanitizeSubagentHeaderToken(value) {
    return String(value ?? '').replace(/[^A-Za-z0-9_.:-]/g, '');
}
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
export function resolveConfig(pluginConfig = {}, cwd = process.cwd()) {
    const input = asRecord(pluginConfig);
    const intent = asRecord(input.intentDetection);
    const endpoint = asString(input.endpoint) ??
        asString(input.guardEndpoint) ??
        DEFAULT_CONFIG.endpoint;
    // Preserve the exact namespace for MCP routing; sanitization happens only
    // where the value is interpolated into a prompt header (#329 review).
    const envNamespace = process.env.NEUROSTRATA_NAMESPACE;
    const rawInputNamespace = asString(input.namespace);
    // A CLI hook runner copies NEUROSTRATA_NAMESPACE into config.namespace.
    // Validate that copy with the same rule as the env fallback, so an invalid
    // environment value cannot win before the fallback is reached (#400 finding).
    const inputNamespace = envNamespace !== undefined && rawInputNamespace === asString(envNamespace)
        ? usableNamespace(envNamespace)
        : rawInputNamespace;
    const namespace = findRootMarker(resolve(cwd))?.namespace ??
        inputNamespace ??
        usableNamespace(envNamespace) ??
        discoverProjectNamespace(cwd);
    return {
        namespace,
        endpoint,
        bearerToken: asString(input.bearerToken) ?? null,
        tokenFile: asString(input.tokenFile) ?? null,
        strictMode: asBoolean(input.strictMode) ?? DEFAULT_CONFIG.strictMode,
        requestTimeoutMs: asNumber(input.requestTimeoutMs) ?? DEFAULT_CONFIG.requestTimeoutMs,
        intentDetection: {
            enabled: asBoolean(intent.enabled) ?? DEFAULT_CONFIG.intentDetection.enabled,
            injectReminder: asBoolean(intent.injectReminder) ??
                DEFAULT_CONFIG.intentDetection.injectReminder
        }
    };
}
/** Marker files already warned about in this process: one line each. */
const warnedMarkers = new Set();
/**
 * Says on stderr, once per file, that the project marker at `path` cannot be
 * read and is skipped: the namespace then comes from the other sources, as
 * `neurostrata-mcp` does with its own warning (design section 5).
 */
function warnUnreadableMarker(path, reason) {
    if (warnedMarkers.has(path))
        return;
    warnedMarkers.add(path);
    console.error(`[NeuroStrata] warning: the project marker ${path} could not be read (${reason}); it is skipped`);
}
/** Harness configs already reported unreadable in this process. */
const warnedHarnessConfigs = new Set();
function warnUnreadableHarnessConfig(path, reason) {
    if (warnedHarnessConfigs.has(path))
        return;
    warnedHarnessConfigs.add(path);
    console.error(`[NeuroStrata] warning: the harness config ${path} could not be read (${reason}); the namespace is unknown and the hook fails closed`);
}
/**
 * The raw spelling of every top-level `version` value in a JSON object text
 * that already parsed. JSON.parse reads `1.0` as 1, but the daemon's reader
 * (an unsigned integer) refuses it, so the spelling is checked here.
 */
function topLevelVersionSpellings(text) {
    const found = [];
    let depth = 0;
    let i = 0;
    while (i < text.length) {
        const c = text[i];
        if (c === '"') {
            let j = i + 1;
            while (j < text.length && text[j] !== '"')
                j += text[j] === '\\' ? 2 : 1;
            const literal = text.slice(i, j + 1);
            i = j + 1;
            if (depth !== 1)
                continue;
            let k = i;
            while (k < text.length && /\s/.test(text[k]))
                k++;
            if (text[k] !== ':' || JSON.parse(literal) !== 'version')
                continue;
            k++;
            while (k < text.length && /\s/.test(text[k]))
                k++;
            const number = /^-?[0-9][0-9.eE+-]*/.exec(text.slice(k));
            found.push(number ? number[0] : (text[k] ?? ''));
            i = k;
            continue;
        }
        if (c === '{' || c === '[')
            depth++;
        else if (c === '}' || c === ']')
            depth--;
        i++;
    }
    return found;
}
const NAMESPACE_PATTERN = /^[A-Za-z0-9][A-Za-z0-9_.:-]*$/;
/**
 * A namespace value as written, or undefined when it is not one: empty, an
 * unexpanded variable, or anything but `[A-Za-z0-9_.:-]` starting with a
 * letter or digit. The Rust installer's `usable_namespace` rule.
 */
export function usableNamespace(raw) {
    if (typeof raw !== 'string')
        return undefined;
    // Strip quote runs by index: a quantified multi-character class (["']+)
    // is flagged as polynomial ReDoS by CodeQL even when linear in practice.
    const trimmed = raw.trim();
    let start = 0;
    let end = trimmed.length;
    while (start < end && (trimmed[start] === '"' || trimmed[start] === "'"))
        start++;
    while (end > start && (trimmed[end - 1] === '"' || trimmed[end - 1] === "'"))
        end--;
    const ns = trimmed.slice(start, end);
    return NAMESPACE_PATTERN.test(ns) ? ns : undefined;
}
/** Absolute on this host: a drive or UNC path on Windows, `/` elsewhere. */
function isHostAbsolute(p) {
    if (process.platform === 'win32') {
        return /^[A-Za-z]:[\\/]/.test(p) || /^[\\/]{2}[^\\/]/.test(p);
    }
    return p.startsWith('/');
}
/** Absolute on any host, for paths git wrote into `.git` and `commondir`. */
function isAbsoluteAny(p) {
    return p.startsWith('/') || p.startsWith('\\') || /^[A-Za-z]:[\\/]/.test(p);
}
/**
 * A tool call's file path made absolute against the folder the agent works
 * in. The daemon resolves a relative path against the project root, which is
 * the wrong file when the agent works in a subfolder. The path is prefixed,
 * not normalized: `..` after a symlink is left for the daemon to resolve.
 */
function absoluteToolPath(p, baseDir) {
    return isAbsoluteAny(p) ? p : `${baseDir}${sep}${p}`;
}
/** The canonical spelling of an existing path, as Rust's `dunce` gives it. */
function canonicalPath(p) {
    try {
        const real = realpathSync.native(p);
        // Drop the verbatim prefix where a plain spelling exists.
        if (real.startsWith('\\\\?\\UNC\\'))
            return '\\\\' + real.slice(8);
        if (real.startsWith('\\\\?\\'))
            return real.slice(4);
        return real;
    }
    catch {
        return null;
    }
}
/** `p` canonicalized through its nearest existing ancestor. */
function canonicalThroughExisting(p) {
    const missing = [];
    let existing = p;
    while (true) {
        const canonical = canonicalPath(existing);
        if (canonical !== null) {
            return missing.reduceRight((acc, part) => join(acc, part), canonical);
        }
        const parent = dirname(existing);
        if (parent === existing)
            return p;
        missing.push(basename(existing));
        existing = parent;
    }
}
function isDirectory(p) {
    try {
        return statSync(p).isDirectory();
    }
    catch {
        return false;
    }
}
/** Canonical `child` inside canonical `parent`, compared by path components. */
function canonicalInside(child, parent) {
    if (child === parent)
        return true;
    const unix = parent.endsWith('/') ? parent : parent + '/';
    const win = parent.endsWith('\\') ? parent : parent + '\\';
    return child.startsWith(unix) || child.startsWith(win);
}
function isFile(p) {
    try {
        return statSync(p).isFile();
    }
    catch {
        return false;
    }
}
function ancestorsOf(dir) {
    const out = [];
    let current = dir;
    while (true) {
        out.push(current);
        const next = dirname(current);
        if (next === current)
            return out;
        current = next;
    }
}
function pathParts(rel) {
    return rel.split(/[\\/]/).filter((part) => part !== '' && part !== '.');
}
/** The nearest folder at or above `dir` holding a real `.git` (folder or file).
 *  A linked or otherwise non-regular marker is not a checkout: the gitdir it
 *  names would be read and trusted through an arbitrary path (P3-8). */
function checkoutTop(dir) {
    return (ancestorsOf(dir).find((d) => {
        try {
            const st = lstatSync(join(d, '.git'));
            return !st.isSymbolicLink() && (st.isDirectory() || st.isFile());
        }
        catch {
            return false;
        }
    }) ?? null);
}
/** `rel` against `base` unless it is already absolute. */
function joinedGitPath(base, rel) {
    return isAbsoluteAny(rel) ? rel : join(base, rel);
}
/** The gitdir a checkout's `.git` FILE names (relative to the checkout). */
function gitdirOfFile(checkout) {
    let text;
    try {
        text = readFileSync(join(checkout, '.git'), 'utf8');
    }
    catch {
        return null;
    }
    for (const line of text.split(/\r?\n/)) {
        const trimmed = line.trim();
        if (trimmed.startsWith('gitdir:')) {
            return joinedGitPath(checkout, trimmed.slice('gitdir:'.length).trim());
        }
    }
    return null;
}
/** The common directory a linked worktree's gitdir names in `commondir`. */
function linkedCommonDir(gitdir) {
    try {
        const common = readFileSync(join(gitdir, 'commondir'), 'utf8').trim();
        return joinedGitPath(gitdir, common);
    }
    catch {
        return null;
    }
}
/**
 * The main checkout when `top` is a linked worktree's top (its gitdir names
 * a `commondir` that is a checkout's `.git`), else null. A submodule (no
 * `commondir`) or a bare repository's worktree (common dir not `.git`) has
 * none.
 */
function linkedMainCheckout(top) {
    if (isDirectory(join(top, '.git')))
        return null;
    const gitdir = gitdirOfFile(top);
    const common = gitdir === null ? null : linkedCommonDir(gitdir);
    if (common === null)
        return null;
    const normalized = resolve(common);
    if (basename(normalized) !== '.git')
        return null;
    const main = canonicalPath(dirname(normalized));
    if (main === null)
        return null;
    const own = canonicalPath(top) ?? top;
    return main === own ? null : main;
}
/** The marker in `dir`: valid, unreadable, or null when there is none. */
function readRootMarker(dir) {
    const path = join(dir, '.NeuroStrata', 'config.json');
    const unreadable = (reason) => ({
        valid: false,
        path,
        reason
    });
    let text;
    try {
        text = readFileSync(path, 'utf8');
    }
    catch (err) {
        return err?.code === 'ENOENT'
            ? null
            : unreadable(String(err?.message ?? err));
    }
    if (text.charCodeAt(0) === 0xfeff)
        text = text.slice(1);
    let parsed;
    try {
        parsed = JSON.parse(text);
    }
    catch {
        return unreadable('it is not valid JSON');
    }
    if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) {
        return unreadable('it is not a JSON object');
    }
    const doc = parsed;
    const sourceId = doc.source_id;
    const versions = topLevelVersionSpellings(text);
    if (doc.version !== 1 || versions.length !== 1 || versions[0] !== '1') {
        return unreadable('its version is not 1');
    }
    if (typeof doc.namespace !== 'string' ||
        !NAMESPACE_PATTERN.test(doc.namespace)) {
        return unreadable('its namespace is missing or not a namespace');
    }
    if (sourceId !== undefined &&
        sourceId !== null &&
        typeof sourceId !== 'string') {
        return unreadable('its source_id is not a string');
    }
    return { valid: true, namespace: doc.namespace };
}
/**
 * The marker in `dir` when there is one to report. A `.NeuroStrata` that is
 * a link pointing elsewhere, or a folder without `config.json`, is none.
 */
function markerAt(dir) {
    const folder = join(dir, '.NeuroStrata');
    try {
        const st = lstatSync(folder);
        if (st.isSymbolicLink() || !st.isDirectory())
            return null;
    }
    catch {
        return null;
    }
    const realFolder = canonicalPath(folder);
    const realDir = canonicalPath(dir);
    if (realFolder === null || realDir === null)
        return null;
    if (realFolder !== join(realDir, '.NeuroStrata'))
        return null;
    return readRootMarker(dir);
}
function depthBelow(dir, top) {
    return pathParts(relative(top, dir)).length;
}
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
export function findRootMarker(startDir) {
    if (typeof startDir !== 'string' || !isHostAbsolute(startDir))
        return null;
    let start = canonicalThroughExisting(startDir);
    if (isFile(start))
        start = dirname(start);
    const decide = (root, read, via) => {
        if (read.valid)
            return { root, namespace: read.namespace, via };
        warnUnreadableMarker(read.path, read.reason);
        return null;
    };
    const top = checkoutTop(start);
    if (top === null) {
        for (const dir of ancestorsOf(start)) {
            const read = markerAt(dir);
            if (read)
                return decide(dir, read, 'nogit');
        }
        return null;
    }
    let own = null;
    for (const dir of ancestorsOf(start)) {
        const read = markerAt(dir);
        if (read) {
            own = { depth: depthBelow(dir, top), root: dir, read };
            break;
        }
        if (dir === top)
            break;
    }
    let main = null;
    const mainTop = linkedMainCheckout(top);
    if (mainTop !== null) {
        const allowed = [mainTop];
        const mainCanonical = canonicalPath(mainTop) ?? mainTop;
        let dir = mainTop;
        for (const part of pathParts(relative(top, start))) {
            dir = join(dir, part);
            // Same guard as the Rust main_checkout_walk: a symlink/junction or a
            // folder that canonicalizes outside the main checkout belongs to
            // another project, so its markers must not enter this walk.
            let realDir = null;
            try {
                const st = lstatSync(dir);
                if (st.isSymbolicLink() || !st.isDirectory())
                    break;
                realDir = canonicalPath(dir);
            }
            catch {
                break;
            }
            if (realDir === null || !canonicalInside(realDir, mainCanonical))
                break;
            if (existsSync(join(dir, '.git')))
                break;
            allowed.push(dir);
        }
        for (let i = allowed.length - 1; i >= 0; i--) {
            const read = markerAt(allowed[i]);
            if (read) {
                const below = relative(mainTop, allowed[i]);
                main = {
                    depth: depthBelow(allowed[i], mainTop),
                    root: below === '' ? top : join(top, below),
                    read
                };
                break;
            }
        }
    }
    if (own && main) {
        return main.depth > own.depth
            ? decide(main.root, main.read, 'main')
            : decide(own.root, own.read, 'own');
    }
    if (own)
        return decide(own.root, own.read, 'own');
    if (main)
        return decide(main.root, main.read, 'main');
    return null;
}
/** Whether two folders are the same, comparing case-insensitively on Windows. */
function sameFolder(a, b) {
    const x = resolve(a);
    const y = resolve(b);
    return process.platform === 'win32'
        ? x.toLowerCase() === y.toLowerCase()
        : x === y;
}
/**
 * Walk up from resolve(startDir) looking for `.git` (dir or file); return the
 * directory containing it. A symlinked or otherwise non-regular `.git` marker
 * is ignored (same rule as `checkoutTop`) so a planted link cannot anchor the
 * root to an arbitrary gitdir. With no `.git` above (pass 2), the nearest
 * folder holding a valid project marker (`.NeuroStrata/config.json`), else the
 * nearest folder holding `.NeuroStrata` other than the home folder, else
 * resolve(startDir).
 */
export function findProjectRoot(startDir = process.cwd(), home = homedir()) {
    // Pass 1: walk up looking for `.git` first; a real `.git` anchors the root.
    const gitTop = checkoutTop(resolve(startDir));
    if (gitTop !== null)
        return gitTop;
    // Pass 2: no `.git` anywhere in the ancestor chain.
    const chain = ancestorsOf(resolve(startDir));
    const marked = chain.find((dir) => markerAt(dir)?.valid === true);
    if (marked !== undefined)
        return marked;
    // `~/.NeuroStrata` holds the user's own state, not a project's: a session
    // started below home without a marker must not take home as its root.
    const nearest = chain.find((dir) => existsSync(join(dir, '.NeuroStrata')) && !(home && sameFolder(dir, home)));
    return nearest ?? resolve(startDir);
}
/** Each harness's plugin config, relative to the project root, and the
 * namespace's place inside it. The installer writes these files. */
const HARNESS_CONFIG_FILES = {
    claude: {
        file: ['.NeuroStrata', 'plugins', 'claude', 'neurostrata.json'],
        key: ['namespace']
    },
    opencode: {
        file: ['.opencode', 'neurostrata-plugin.json'],
        key: ['neurostrata', 'namespace']
    },
    codex: {
        file: ['.codex', 'plugins', 'neurostrata.json'],
        key: ['namespace']
    },
    hermes: {
        file: ['.hermes', 'plugins', 'neurostrata', 'neurostrata.json'],
        key: ['namespace']
    },
    openclaw: {
        file: ['.openclaw', 'plugins', 'neurostrata.json'],
        key: ['namespace']
    },
    'github-cli': {
        file: ['.NeuroStrata', 'plugins', 'github-cli', 'copilot-extension.json'],
        key: ['namespace']
    },
    antigravity: {
        file: ['.NeuroStrata', 'plugins', 'antigravity', 'neurostrata.json'],
        key: ['namespace']
    },
    cursor: {
        file: ['.NeuroStrata', 'plugins', 'cursor', 'neurostrata.json'],
        key: ['namespace']
    },
    kiro: {
        file: ['.NeuroStrata', 'plugins', 'kiro', 'neurostrata.json'],
        key: ['namespace']
    },
    pi: {
        file: ['.NeuroStrata', 'plugins', 'pi', 'neurostrata.json'],
        key: ['namespace']
    },
    muse: {
        file: ['.NeuroStrata', 'plugins', 'muse', 'neurostrata.json'],
        key: ['namespace']
    }
};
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
export function readHarnessConfig(harness, projectDir, runnerDir) {
    const spec = HARNESS_CONFIG_FILES[harness];
    if (!spec)
        return {};
    const roots = [];
    if (typeof projectDir === 'string' && projectDir !== '') {
        const start = canonicalThroughExisting(resolve(projectDir));
        const top = checkoutTop(start);
        roots.push(...(top === null ? [start] : [top, linkedMainCheckout(top)]));
    }
    // Session-checkout roots come first; the runner's install root is only a
    // last resort for a checkout with no config of its own (#378 F5).
    const sessionRootCount = roots.length;
    if (typeof runnerDir === 'string' && runnerDir !== '') {
        const plugins = dirname(resolve(runnerDir));
        const stateDir = dirname(plugins);
        if (basename(resolve(runnerDir)) === harness &&
            basename(plugins) === 'plugins' &&
            basename(stateDir) === '.NeuroStrata') {
            roots.push(dirname(stateDir));
        }
    }
    // A config that exists in the session checkout but yields no usable
    // namespace must not fall through to the runner root: that would bind the
    // session to the runner's project (#400 finding).
    let sessionConfigFound = false;
    for (let i = 0; i < roots.length; i++) {
        const root = roots[i];
        if (root === null)
            continue;
        if (i >= sessionRootCount && sessionConfigFound)
            break;
        const file = join(root, ...spec.file);
        let text;
        try {
            text = readFileSync(file, 'utf8').replace(/^\uFEFF/, '');
        }
        catch (err) {
            // A missing config is normal; an existing one we cannot read is not:
            // guessing from env or the folder name would bind the wrong namespace.
            if (err?.code === 'ENOENT')
                continue;
            const reason = String(err?.message ?? err);
            warnUnreadableHarnessConfig(file, reason);
            throw new Error(`the project's namespace is unknown because the harness config ${file} could not be read: ${reason}`);
        }
        let value;
        try {
            value = JSON.parse(text);
        }
        catch (err) {
            const reason = `it is not valid JSON (${String(err?.message ?? err)})`;
            warnUnreadableHarnessConfig(file, reason);
            throw new Error(`the project's namespace is unknown because the harness config ${file} could not be read: ${reason}`);
        }
        for (const key of spec.key)
            value = asRecord(value)[key];
        const namespace = usableNamespace(value);
        if (namespace)
            return { namespace };
        if (i < sessionRootCount)
            sessionConfigFound = true;
    }
    return {};
}
/** How many SessionStart folders the Claude runner remembers. */
const CLAUDE_SESSION_DIRS_KEEP = 20;
/**
 * A preflight `lstat` may miss an entry another writer is deleting right now.
 * Windows reports that delete-pending entry as `EPERM`, the same busy state
 * the lock protocol's opens see. For the lock and break markers the
 * acquisition that follows waits it out; the session file itself is read once,
 * so tolerating the busy state here only keeps a momentary delete from
 * refusing the session -- its bounded read still decides a lasting denial.
 * Only a real miss or a lasting denial is decided here (D-2).
 */
function preflightMissIsExpected(err) {
    return errnoCode(err) === 'ENOENT' || lockEntryIsBusy(err);
}
/**
 * True only when `stateDir` is a real `.NeuroStrata` directly under `root`,
 * every step a real directory (no link/junction), and `sessionPath` is absent,
 * a real file, or momentarily busy (a delete-pending entry, which only the
 * lock protocol can wait out). A repo-controlled link can point into another
 * project, so SessionStart must not read or write session state through one
 * (#378 F8).
 */
function safeProjectStateDir(root, stateDir, sessionPath) {
    try {
        if (lstatSync(root).isSymbolicLink())
            return false;
        let cursor = root;
        for (const part of pathParts(relative(root, stateDir))) {
            cursor = join(cursor, part);
            const st = lstatSync(cursor);
            if (st.isSymbolicLink() || !st.isDirectory())
                return false;
        }
        const realRoot = canonicalPath(root);
        const realState = canonicalPath(stateDir);
        if (realRoot === null || realState === null)
            return false;
        if (realState !== join(realRoot, '.NeuroStrata'))
            return false;
        try {
            sessionLockTestHooks.beforePreflightStat?.({ path: sessionPath });
            const st = lstatSync(sessionPath);
            if (st.isSymbolicLink() || !st.isFile())
                return false;
        }
        catch (err) {
            if (!preflightMissIsExpected(err))
                return false;
        }
        // The lock and break markers are written by this protocol only. A linked
        // or non-regular entry would turn a lock into an arbitrary-file
        // read/rename/unlink, so refuse it before any acquisition starts.
        for (const suffix of ['.lock', '.lock.break']) {
            try {
                sessionLockTestHooks.beforePreflightStat?.({
                    path: `${sessionPath}${suffix}`
                });
                const st = lstatSync(`${sessionPath}${suffix}`);
                if (st.isSymbolicLink() || !st.isFile())
                    return false;
            }
            catch (err) {
                if (!preflightMissIsExpected(err))
                    return false;
            }
        }
        return true;
    }
    catch {
        return false;
    }
}
/**
 * The lock-file protocol shared with the Rust daemon: an exclusive create
 * (`'wx'`) of `<session file>.lock` holding a small JSON payload, plus a
 * short-lived `<session file>.lock.break` marker that serializes stale-lock
 * breakers. A crashed writer **can** leave a lock file behind: `create_new`
 * has no kernel cleanup. Kernel advisory locks (`flock`) are released on
 * process death, but Node's built-ins expose no portable advisory locking
 * without an external runtime or native addon, so both sides use a file and
 * recover it by age or a provably dead PID.
 */
// setTimeout clamps delays above 2^31-1 ms to 1 ms; never pass more.
const MAX_TIMER_DELAY_MS = 2_147_483_647;
const SESSION_LOCK_TIMEOUT_MS = 2500;
/** J-19: one normalized wait for every timer. Invalid overrides fall back;
 *  valid ones are clamped to what setTimeout can represent (above 2^31-1 ms
 *  Node fires almost immediately, which is the opposite of a long wait). */
export function wsEffectiveTimeoutMs(requested, fallback) {
    const value = typeof requested === 'number' && Number.isFinite(requested) && requested > 0
        ? requested
        : fallback;
    return Math.min(value, MAX_TIMER_DELAY_MS);
}
/** A lock older than this is stale even when its holder cannot be checked. */
const SESSION_LOCK_STALE_AGE_MS = 10_000;
/** A fresh lock may be broken only once a provably dead PID is this old. */
const SESSION_LOCK_DEAD_PID_AGE_MS = 500;
/** Never honor a `.break` marker past the acquisition timeout (10s > 2.5s). */
const SESSION_LOCK_BREAK_TTL_MS = SESSION_LOCK_STALE_AGE_MS;
const SESSION_LOCK_BACKOFF_MS = [5, 10, 20, 25];
/** How long a release retries a Windows delete-pending (EPERM) entry. */
const SESSION_LOCK_RELEASE_WAIT_MS = 500;
/** The same 4 KiB payload cap the Rust reader uses. */
const SESSION_LOCK_PAYLOAD_CAP = 4096;
const SESSION_LOCK_SLEEP = new Int32Array(new SharedArrayBuffer(4));
const SESSION_LOCK_NO_FOLLOW = (() => {
    const flags = constants;
    return typeof flags.O_NOFOLLOW === 'number' ? flags.O_NOFOLLOW : 0;
})();
/**
 * `O_NONBLOCK` where the platform has it: a FIFO planted in place of a state
 * file must not stall a hook inside `open` before its `fstat` can refuse it.
 */
const SESSION_LOCK_NO_BLOCK = (() => {
    const flags = constants;
    return typeof flags.O_NONBLOCK === 'number' ? flags.O_NONBLOCK : 0;
})();
let sessionLockSeq = 0;
let atomicWriteSeq = 0;
/**
 * Deadline clock for the lock protocol. `performance.now()` is monotonic, so
 * a wall-clock jump can neither stretch a retry window nor time one out
 * early. Payload `created_ms` stays wall clock: it is read by the Rust side
 * and compared across processes.
 */
function sessionLockNow() {
    return performance.now();
}
/** One lock warning per operation/path: a busy lock must not spam hooks. */
const warnedSessionFileOps = new Set();
function warnSessionFile(key, message) {
    if (warnedSessionFileOps.has(key))
        return;
    warnedSessionFileOps.add(key);
    console.error(`[NeuroStrata] warning: ${message}`);
}
function sessionLockPath(sessionPath) {
    return `${sessionPath}.lock`;
}
function sessionBreakPath(sessionPath) {
    return `${sessionLockPath(sessionPath)}.break`;
}
/** `Atomics.wait` is the synchronous sleep a hook process can use. */
function sleepSync(ms) {
    if (!(ms > 0))
        return;
    Atomics.wait(SESSION_LOCK_SLEEP, 0, 0, ms);
}
function errnoCode(err) {
    return err?.code;
}
/**
 * Windows only: opening or creating a lock or break entry was denied
 * (`EPERM`). Windows also reports a file its holder is deleting this way
 * while another handle is still open, so the acquirer cannot tell a passing
 * delete from a real refusal: it waits and retries within its deadline, then
 * gives up with the usual timeout warning. The entry never reads as absent.
 * The daemon's `lock_entry_is_busy` mirrors this. Node reports a
 * delete-pending entry as `EPERM` too, so the daemon's separate
 * `lock_entry_is_deleting` case has no plugin counterpart.
 */
function isWindowsBusyError(err, windowsBusy) {
    const code = errnoCode(err);
    // Windows reports both a delete-pending entry (`EPERM`) and a reader that
    // does not share delete access (`EBUSY`); every loop treats them alike.
    return windowsBusy && (code === 'EPERM' || code === 'EBUSY');
}
function lockEntryIsBusy(err) {
    return isWindowsBusyError(err, process.platform === 'win32' || sessionLockTestHooks.windowsBusy === true);
}
function safeUnlink(path) {
    try {
        unlinkSync(path);
    }
    catch {
        // The entry is already gone (or was never ours to remove).
    }
}
/**
 * Read a lock/break entry without following a final symlink. `missing` is a
 * normal state; `unsafe` is a symlink or non-regular entry the caller must
 * reject fast instead of waiting on, renaming or unlinking.
 */
function readLockEntry(path) {
    let st;
    try {
        st = lstatSync(path);
    }
    catch (err) {
        if (errnoCode(err) === 'ENOENT')
            return { kind: 'missing' };
        if (lockEntryIsBusy(err))
            return { kind: 'busy' };
        return { kind: 'unsafe', reason: String(err?.message ?? err) };
    }
    if (st.isSymbolicLink() || !st.isFile()) {
        return {
            kind: 'unsafe',
            reason: st.isSymbolicLink() ? 'is a symlink' : 'is not a regular file'
        };
    }
    let fd = null;
    try {
        sessionLockTestHooks.beforeLockOpen?.({ path });
        // `O_NOFOLLOW` closes the lstat/open race where the platform has it; on
        // Windows the lstat check above is the regular-file gate. `O_NONBLOCK`
        // keeps a FIFO swapped in between the lstat and the open from blocking
        // the hook inside `open` before `fstat` can refuse it.
        fd = openSync(path, constants.O_RDONLY | SESSION_LOCK_NO_FOLLOW | SESSION_LOCK_NO_BLOCK);
        const fst = fstatSync(fd);
        if (!fst.isFile()) {
            return { kind: 'unsafe', reason: 'is not a regular file' };
        }
        // Match the Rust reader: a lock/break payload is tiny, and a capped read
        // keeps a pathological file from being slurped whole. A payload whose JSON
        // starts past the cap is treated as tokenless, like a corrupt one.
        const buffer = Buffer.allocUnsafe(SESSION_LOCK_PAYLOAD_CAP);
        const read = readSync(fd, buffer, 0, SESSION_LOCK_PAYLOAD_CAP, 0);
        const text = buffer.toString('utf8', 0, read);
        let parsed = null;
        try {
            parsed = JSON.parse(text);
        }
        catch {
            parsed = null;
        }
        const doc = typeof parsed === 'object' && parsed !== null && !Array.isArray(parsed)
            ? parsed
            : null;
        const token = doc && typeof doc.token === 'string' && doc.token.length > 0
            ? doc.token
            : null;
        const pid = doc &&
            typeof doc.pid === 'number' &&
            Number.isInteger(doc.pid) &&
            doc.pid > 0
            ? doc.pid
            : null;
        return {
            kind: 'file',
            snapshot: {
                token,
                pid,
                dev: typeof fst.dev === 'number' ? fst.dev : null,
                ino: typeof fst.ino === 'number' ? fst.ino : null,
                mtimeMs: fst.mtimeMs,
                size: fst.size
            }
        };
    }
    catch (err) {
        const code = errnoCode(err);
        if (code === 'ENOENT')
            return { kind: 'missing' };
        if (lockEntryIsBusy(err))
            return { kind: 'busy' };
        return {
            kind: 'unsafe',
            reason: code === 'ELOOP'
                ? 'is a symlink'
                : String(err?.message ?? err)
        };
    }
    finally {
        if (fd !== null) {
            try {
                closeSync(fd);
            }
            catch {
                // already closed
            }
        }
    }
}
/**
 * Whether `pid` is provably dead on this host. `EPERM` (and any platform
 * limitation) counts as alive, so a lock is only broken early when the
 * process demonstrably does not exist.
 */
function processIsProvablyDead(pid) {
    // The Rust side casts to `pid_t`, so anything above `i32::MAX` is not a
    // process id there either. Keep the same range so both sides agree.
    if (!Number.isInteger(pid) || pid <= 0 || pid > 0x7fffffff)
        return false;
    try {
        process.kill(pid, 0);
        return false;
    }
    catch (err) {
        return err?.code === 'ESRCH';
    }
}
function snapshotAgeMs(snapshot) {
    return Math.max(0, Date.now() - snapshot.mtimeMs);
}
/** Age alone is enough; a fresh entry is stale only for a dead PID. */
function snapshotIsStale(snapshot, ttlMs) {
    const age = snapshotAgeMs(snapshot);
    if (age > ttlMs)
        return true;
    if (age <= SESSION_LOCK_DEAD_PID_AGE_MS)
        return false;
    return snapshot.pid !== null && processIsProvablyDead(snapshot.pid);
}
/**
 * Tokens decide identity when present: a token on only one side is a
 * different entry, so a tokenless or corrupt read never matches a tokened
 * one. Two tokenless snapshots need the untouched mtime/size and, where both
 * expose dev/ino, the same inode as well.
 */
function sameLockIdentity(left, right) {
    if (left.token !== null || right.token !== null) {
        return (left.token !== null && right.token !== null && left.token === right.token);
    }
    const sameMeta = left.mtimeMs === right.mtimeMs && left.size === right.size;
    if (left.dev !== null &&
        right.dev !== null &&
        left.ino !== null &&
        right.ino !== null) {
        return left.dev === right.dev && left.ino === right.ino && sameMeta;
    }
    return sameMeta;
}
function sameLockOwner(own, current, token) {
    if (current.token !== token)
        return false;
    if (own.dev !== null &&
        current.dev !== null &&
        own.ino !== null &&
        current.ino !== null) {
        return own.dev === current.dev && own.ino === current.ino;
    }
    return true;
}
/** Bounded jitter keeps waiters from retrying in lockstep. */
function sessionLockBackoff(attempt) {
    const base = SESSION_LOCK_BACKOFF_MS[Math.min(attempt, SESSION_LOCK_BACKOFF_MS.length - 1)];
    return base + Math.floor(Math.random() * (Math.floor(base / 2) + 1));
}
function sleepLockBackoff(deadline, attempt) {
    const now = sessionLockNow();
    if (now >= deadline)
        return;
    sleepSync(Math.min(sessionLockBackoff(attempt), deadline - now));
}
/**
 * One bounded wait on a busy entry. `true` means another attempt is worth
 * making; `false` means the deadline passed. Every busy loop shares it, so
 * they all pace and time out a busy entry the same way (D-7).
 */
function waitOutBusy(deadline, attempt) {
    if (sessionLockNow() >= deadline)
        return false;
    sleepLockBackoff(deadline, attempt);
    return true;
}
function newSessionLockToken() {
    return `${process.pid}-${Date.now()}-${sessionLockSeq++}-${Math.random()
        .toString(36)
        .slice(2)}`;
}
/**
 * Publish a lock/break payload. The preferred path is a unique temporary file
 * plus `linkSync`, so the visible name never holds a 0-byte payload; on
 * filesystems without hard links it falls back to `'wx'` at the final path.
 * Ephemeral locks are not fsynced: power-loss durability is not needed, and a
 * crash is recovered by age or a dead PID.
 */
function writeLockPayload(path, token) {
    const body = JSON.stringify({
        pid: process.pid,
        token,
        created_ms: Date.now()
    });
    const tmp = `${path}.tmp-${process.pid}-${Date.now()}-${sessionLockSeq++}`;
    let tmpCreated = false;
    try {
        const fd = openSync(tmp, 'wx', 0o600);
        tmpCreated = true;
        try {
            writeFileSync(fd, body);
        }
        finally {
            closeSync(fd);
        }
        try {
            linkSync(tmp, path);
            safeUnlink(tmp);
            return;
        }
        catch (err) {
            if (errnoCode(err) === 'EEXIST')
                throw err;
            // Hard links unsupported here: fall through to a direct create.
        }
    }
    catch (err) {
        if (errnoCode(err) === 'EEXIST') {
            if (tmpCreated)
                safeUnlink(tmp);
            throw err;
        }
        // Temp creation/write failed: fall through to a direct create.
    }
    if (tmpCreated)
        safeUnlink(tmp);
    let fd = null;
    let created = false;
    try {
        fd = openSync(path, 'wx', 0o600);
        created = true;
        try {
            writeFileSync(fd, body);
        }
        finally {
            // Close before removing: Windows cannot unlink an open file, and the
            // Rust path drops the handle before `remove_file` for the same reason.
            closeSync(fd);
            fd = null;
        }
    }
    catch (err) {
        if (fd !== null) {
            try {
                closeSync(fd);
            }
            catch {
                // already closed
            }
        }
        if (created)
            safeUnlink(path);
        throw err;
    }
}
/**
 * Remove an entry only while it still has this token and is still a regular
 * file (not a symlink swapped in after the read). `true` also covers an
 * already-absent entry.
 *
 * `callerDeadline` composes with the release's own bounded wait: a caller with
 * a shorter deadline is honored, never stretched to the full release wait
 * (D-5).
 */
function releaseSessionEntry(path, token, callerDeadline) {
    const started = sessionLockNow();
    const deadline = Math.min(callerDeadline ?? Number.POSITIVE_INFINITY, started + SESSION_LOCK_RELEASE_WAIT_MS);
    let attempt = 0;
    const giveUpBusy = (key, what) => {
        warnSessionFile(`${key}:${path}`, `could not ${what} ${path} (still busy after ${Math.round(sessionLockNow() - started)}ms)`);
        return false;
    };
    while (true) {
        const entry = readLockEntry(path);
        if (entry.kind === 'missing')
            return true;
        if (entry.kind === 'busy') {
            // Windows reports an entry its last holder is deleting as EPERM until
            // that handle closes. Giving up here would orphan the lock (or break
            // marker) for every later acquirer, so retry within the deadline.
            if (!waitOutBusy(deadline, attempt++)) {
                return giveUpBusy('unlock-busy', 'remove the session file lock');
            }
            continue;
        }
        if (entry.kind !== 'file' || entry.snapshot.token !== token)
            return false;
        let st;
        try {
            sessionLockTestHooks.beforeReleaseStat?.({ path });
            st = lstatSync(path);
        }
        catch (err) {
            if (errnoCode(err) === 'ENOENT')
                return true;
            if (lockEntryIsBusy(err)) {
                if (!waitOutBusy(deadline, attempt++)) {
                    // D-6: this expiry warns like the read and unlink branches.
                    return giveUpBusy('unlock-lstat-busy', 'inspect the session file lock');
                }
                continue;
            }
            return false;
        }
        if (st.isSymbolicLink() || !st.isFile())
            return false;
        // The verify above and the unlink below are not one operation: pin the
        // entry's identity once more immediately before removing it, so a
        // swapped-in entry is refused instead of deleted (D-4).
        sessionLockTestHooks.beforeReleaseRecheck?.({ path });
        const pinned = readLockEntry(path);
        if (pinned.kind === 'busy') {
            if (!waitOutBusy(deadline, attempt++)) {
                return giveUpBusy('unlock-busy', 'remove the session file lock');
            }
            continue;
        }
        if (pinned.kind !== 'file' ||
            !sameLockIdentity(entry.snapshot, pinned.snapshot)) {
            return false;
        }
        try {
            sessionLockTestHooks.beforeReleaseUnlink?.({ path });
            unlinkSync(path);
            return true;
        }
        catch (err) {
            if (errnoCode(err) === 'ENOENT')
                return true;
            if (lockEntryIsBusy(err)) {
                if (!waitOutBusy(deadline, attempt++)) {
                    warnSessionFile(`unlock-error:${path}`, `could not remove the session file lock ${path} (${String(err?.message ?? err)})`);
                    return false;
                }
                continue;
            }
            warnSessionFile(`unlock-error:${path}`, `could not remove the session file lock ${path} (${String(err?.message ?? err)})`);
            return false;
        }
    }
}
/**
 * Remove a stale `.break`, never across a link.
 *
 * A marker with a token is released through the token-verified path. A
 * tokenless one (0-byte, truncated or corrupt: a crashed writer can leave all
 * three) is re-verified as the same regular non-symlink entry and renamed to
 * a unique `.stale` name before unlinking, exactly like
 * `breakStaleSessionLock`. Leaving it behind would make every later
 * acquisition wait out a marker no live breaker owns.
 */
function recoverStaleBreak(breakPath, observed, deadline) {
    const entry = readLockEntry(breakPath);
    if (entry.kind !== 'file')
        return false;
    if (!snapshotIsStale(entry.snapshot, SESSION_LOCK_BREAK_TTL_MS))
        return false;
    if (!sameLockIdentity(observed, entry.snapshot))
        return false;
    if (entry.snapshot.token !== null) {
        return releaseSessionEntry(breakPath, entry.snapshot.token, deadline);
    }
    // No token to verify against: recheck that the marker is still stale and
    // still tokenless as the same identity just observed, so a concurrent
    // breaker's fresh live marker is never the one deleted. The regular,
    // non-symlink gate runs after that recheck and immediately before the
    // rename, closing the window in which a symlink could be swapped in.
    sessionLockTestHooks.beforeBreakRecheck?.({ breakPath });
    const recheck = readLockEntry(breakPath);
    if (recheck.kind !== 'file' ||
        !snapshotIsStale(recheck.snapshot, SESSION_LOCK_BREAK_TTL_MS) ||
        recheck.snapshot.token !== null ||
        !sameLockIdentity(entry.snapshot, recheck.snapshot)) {
        return false;
    }
    sessionLockTestHooks.beforeBreakRename?.({ breakPath });
    let st;
    try {
        st = lstatSync(breakPath);
    }
    catch (err) {
        return errnoCode(err) === 'ENOENT';
    }
    if (st.isSymbolicLink() || !st.isFile())
        return false;
    const stale = `${breakPath}.stale.${process.pid}.${Date.now()}.${sessionLockSeq++}`;
    try {
        renameSync(breakPath, stale);
    }
    catch (err) {
        return errnoCode(err) === 'ENOENT';
    }
    safeUnlink(stale);
    return true;
}
let sessionLockTestHooks = {};
/**
 * The Dekker barrier after creating `.lock`: wait out a `.break` that raced
 * in, then verify the `.lock` path still names our token/inode. If a breaker
 * renamed our lock, do not enter the critical section and never unlink the
 * newer file.
 */
function postAcquireBarrier(lockPath, breakPath, token, own, deadline, wait) {
    while (true) {
        if (sessionLockNow() >= deadline)
            return 'timeout';
        const entry = readLockEntry(breakPath);
        if (entry.kind === 'unsafe') {
            // The Rust side propagates the unsafe-path error from its barrier; do
            // not mislabel a refused path as a timeout.
            warnSessionFile(`lock-unsafe:${breakPath}`, `refusing the session lock break marker ${breakPath} because it ${entry.reason}; this update was skipped`);
            return 'unsafe';
        }
        if (entry.kind === 'busy') {
            wait();
            continue;
        }
        if (entry.kind === 'file') {
            if (snapshotIsStale(entry.snapshot, SESSION_LOCK_BREAK_TTL_MS) &&
                recoverStaleBreak(breakPath, entry.snapshot, deadline)) {
                continue;
            }
            wait();
            continue;
        }
        break;
    }
    const current = readLockEntry(lockPath);
    if (current.kind === 'file' && sameLockOwner(own, current.snapshot, token)) {
        return 'ok';
    }
    return 'retry';
}
/**
 * Serialized stale-lock breaker. `observed` is the stale snapshot the
 * acquirer saw; after taking `.break` this re-reads `.lock` and renames only
 * the same entry. `true` means retry acquisition. `.break` is always released
 * before returning, so acquisition never runs while holding it.
 */
function breakStaleSessionLock(lockPath, breakPath, observed, deadline) {
    if (sessionLockNow() >= deadline)
        return false;
    const token = newSessionLockToken();
    try {
        writeLockPayload(breakPath, token);
    }
    catch (err) {
        if (errnoCode(err) !== 'EEXIST') {
            warnSessionFile(`break-error:${breakPath}`, `could not create the session lock break marker ${breakPath} (${String(err?.message ?? err)})`);
            return false;
        }
        const entry = readLockEntry(breakPath);
        if (entry.kind !== 'file')
            return false;
        if (!snapshotIsStale(entry.snapshot, SESSION_LOCK_BREAK_TTL_MS))
            return false;
        if (!recoverStaleBreak(breakPath, entry.snapshot, deadline))
            return false;
        if (sessionLockNow() >= deadline)
            return false;
        try {
            writeLockPayload(breakPath, token);
        }
        catch (err2) {
            if (errnoCode(err2) !== 'EEXIST') {
                warnSessionFile(`break-error:${breakPath}`, `could not create the session lock break marker ${breakPath} (${String(err2?.message ?? err2)})`);
            }
            return false;
        }
    }
    sessionLockTestHooks.afterBreakAcquired?.({ lockPath, breakPath, token });
    try {
        const entry = readLockEntry(lockPath);
        if (entry.kind === 'missing')
            return true;
        if (entry.kind !== 'file')
            return false;
        if (!snapshotIsStale(entry.snapshot, SESSION_LOCK_STALE_AGE_MS))
            return false;
        if (!sameLockIdentity(observed, entry.snapshot))
            return false;
        const stale = `${lockPath}.stale.${process.pid}.${Date.now()}.${sessionLockSeq++}`;
        try {
            renameSync(lockPath, stale);
        }
        catch (err) {
            return errnoCode(err) === 'ENOENT';
        }
        safeUnlink(stale);
        return true;
    }
    finally {
        releaseSessionEntry(breakPath, token, deadline);
    }
}
function acquireSessionFileLock(sessionPath, timeoutMs = SESSION_LOCK_TIMEOUT_MS) {
    const lockPath = sessionLockPath(sessionPath);
    const breakPath = sessionBreakPath(sessionPath);
    const token = newSessionLockToken();
    const deadline = sessionLockNow() + timeoutMs;
    let attempt = 0;
    while (true) {
        // Every `continue` lands here, so no retry path can outlive the deadline.
        if (sessionLockNow() >= deadline) {
            warnSessionFile(`lock-timeout:${sessionPath}`, `timed out after ${timeoutMs}ms waiting for the session file lock ${lockPath}; this update was skipped`);
            return null;
        }
        // A live breaker owns the stale-lock decision right now. Wait it out (or
        // recover it when provably abandoned) before creating a lock that would
        // race its re-read.
        const breakEntry = readLockEntry(breakPath);
        if (breakEntry.kind === 'unsafe') {
            warnSessionFile(`lock-unsafe:${breakPath}`, `refusing the session lock break marker ${breakPath} because it ${breakEntry.reason}; this update was skipped`);
            return null;
        }
        if (breakEntry.kind === 'busy') {
            sleepLockBackoff(deadline, attempt);
            attempt++;
            continue;
        }
        if (breakEntry.kind === 'file') {
            if (snapshotIsStale(breakEntry.snapshot, SESSION_LOCK_BREAK_TTL_MS) &&
                recoverStaleBreak(breakPath, breakEntry.snapshot, deadline)) {
                continue;
            }
            sleepLockBackoff(deadline, attempt);
            attempt++;
            continue;
        }
        try {
            writeLockPayload(lockPath, token);
        }
        catch (err) {
            const code = errnoCode(err);
            if (code === 'EINTR')
                continue;
            if (lockEntryIsBusy(err)) {
                if (waitOutBusy(deadline, attempt))
                    attempt++;
                continue;
            }
            if (code !== 'EEXIST') {
                warnSessionFile(`lock-error:${sessionPath}`, `could not create the session file lock ${lockPath} (${String(err?.message ?? err)}); this update was skipped`);
                return null;
            }
            const entry = readLockEntry(lockPath);
            if (entry.kind === 'unsafe') {
                warnSessionFile(`lock-unsafe:${lockPath}`, `refusing the session file lock ${lockPath} because it ${entry.reason}; this update was skipped`);
                return null;
            }
            if (entry.kind === 'missing')
                continue;
            if (entry.kind === 'busy') {
                if (waitOutBusy(deadline, attempt))
                    attempt++;
                continue;
            }
            if (snapshotIsStale(entry.snapshot, SESSION_LOCK_STALE_AGE_MS) &&
                breakStaleSessionLock(lockPath, breakPath, entry.snapshot, deadline)) {
                continue;
            }
            sleepLockBackoff(deadline, attempt);
            attempt++;
            continue;
        }
        const ownEntry = readLockEntry(lockPath);
        if (ownEntry.kind !== 'file' || ownEntry.snapshot.token !== token) {
            // Already gone or replaced; it is not ours, so release only on a match.
            releaseSessionEntry(lockPath, token, deadline);
            continue;
        }
        const own = ownEntry.snapshot;
        sessionLockTestHooks.afterLockCreated?.({ lockPath, breakPath, token });
        const counter = { value: attempt };
        const outcome = postAcquireBarrier(lockPath, breakPath, token, own, deadline, () => {
            sleepLockBackoff(deadline, counter.value);
            counter.value++;
        });
        attempt = counter.value;
        if (outcome === 'ok')
            return { lockPath, breakPath, token };
        if (outcome === 'unsafe') {
            // The barrier already logged the refusal; release and skip, never wait.
            releaseSessionEntry(lockPath, token);
            return null;
        }
        if (outcome === 'timeout') {
            releaseSessionEntry(lockPath, token);
            warnSessionFile(`lock-timeout:${sessionPath}`, `timed out after ${timeoutMs}ms waiting for the session file lock ${lockPath}; this update was skipped`);
            return null;
        }
    }
}
/** Remove the lock only while it still carries this holder's token. */
function releaseSessionFileLock(handle) {
    releaseSessionEntry(handle.lockPath, handle.token);
}
/**
 * Internal seams for the deterministic race tests in `test.mjs`. Production
 * callers never touch this.
 */
export const __sessionFileLockTest = {
    acquire(sessionPath, timeoutMs) {
        return acquireSessionFileLock(sessionPath, timeoutMs);
    },
    release(handle, deadline) {
        releaseSessionEntry(handle.lockPath, handle.token, deadline);
    },
    /** Rename over an existing file with the busy retry, for busy-class tests. */
    renameReplacing(from, to) {
        renameReplacing(from, to);
    },
    /** The busy predicate with the Windows state forced on or off. */
    busyError(code, windowsBusy) {
        return isWindowsBusyError(Object.assign(new Error(code), { code }), windowsBusy);
    },
    /** Recover a stale marker using its current snapshot, for gate tests. */
    recoverStaleBreak(breakPath) {
        const entry = readLockEntry(breakPath);
        if (entry.kind !== 'file')
            return false;
        return recoverStaleBreak(breakPath, entry.snapshot);
    },
    setHooks(hooks) {
        sessionLockTestHooks = hooks ?? {};
    }
};
/**
 * Read a session file once, without following a symlink and never past
 * `maxBytes`. The `fstat` size check happens before any payload byte is
 * copied, so an oversized file is refused instead of buffered; the extra
 * byte detects a file that grew between `fstat` and `read`.
 */
function readSessionFileBounded(path, maxBytes) {
    let fd = null;
    // Gate the final entry before opening it: a symlink or a FIFO is refused
    // without being followed or opened, so a POSIX FIFO cannot block inside
    // `open` before the bounded `fstat` below would reject it. `O_NOFOLLOW`
    // and `O_NONBLOCK` close the lstat/open race where the platform has them;
    // on Windows the lstat check is the gate.
    try {
        const st = lstatSync(path);
        if (st.isSymbolicLink())
            return { status: 'refused', reason: 'is a symlink' };
        if (!st.isFile())
            return { status: 'refused', reason: 'is not a regular file' };
    }
    catch (err) {
        if (errnoCode(err) === 'ENOENT')
            return { status: 'missing' };
        return {
            status: 'refused',
            reason: `could not be opened (${String(err?.message ?? err)})`
        };
    }
    try {
        fd = openSync(path, constants.O_RDONLY | SESSION_LOCK_NO_FOLLOW | SESSION_LOCK_NO_BLOCK);
    }
    catch (err) {
        if (errnoCode(err) === 'ENOENT')
            return { status: 'missing' };
        return {
            status: 'refused',
            reason: `could not be opened (${String(err?.message ?? err)})`
        };
    }
    try {
        const stat = fstatSync(fd);
        if (!stat.isFile())
            return { status: 'refused', reason: 'is not a regular file' };
        const limit = maxBytes ?? stat.size;
        if (maxBytes !== undefined && stat.size > maxBytes)
            return {
                status: 'refused',
                reason: `exceeds the ${maxBytes}-byte session-file limit`
            };
        const buffer = Buffer.alloc(limit + 1);
        let read = 0;
        while (read < buffer.length) {
            const count = readSync(fd, buffer, read, buffer.length - read, read);
            if (count === 0)
                break;
            read += count;
        }
        if (read > limit)
            return {
                status: 'refused',
                reason: `exceeds the ${limit}-byte session-file limit`
            };
        return { status: 'ok', text: buffer.subarray(0, read).toString('utf8') };
    }
    catch (err) {
        return {
            status: 'refused',
            reason: `could not be read (${String(err?.message ?? err)})`
        };
    }
    finally {
        try {
            closeSync(fd);
        }
        catch {
            /* best effort */
        }
    }
}
/**
 * Read-modify-write `active_session.json` under the shared create_new/wx
 * lock. `mutator` receives the parsed object (`null` when the file is
 * missing) and returns the object to write, or `undefined` to leave the file
 * unchanged. An unparsable file is never overwritten. `maxBytes` bounds the
 * read: a file over the limit is refused untouched, which keeps a large or
 * corrupt payload from being buffered or replaced. Returns whether the
 * mutation ran (the write may still have failed, which is logged).
 */
export function mutateSessionFileLocked(projectRoot, sessionPath, mutator, maxBytes) {
    const stateDir = dirname(sessionPath);
    // Refuse a linked/non-project state directory before touching the file.
    if (!safeProjectStateDir(projectRoot, stateDir, sessionPath))
        return false;
    // `~/.NeuroStrata` belongs to SynapticMesh, not to a project: never write
    // session state into the home folder or a markerless descendant of it.
    if (isHomeWithoutGit(projectRoot))
        return false;
    const lock = acquireSessionFileLock(sessionPath);
    if (lock === null)
        return false;
    try {
        let current = null;
        const read = readSessionFileBounded(sessionPath, maxBytes);
        if (read.status === 'refused') {
            warnSessionFile(`unreadable:${sessionPath}`, `${sessionPath} ${read.reason}; leaving it untouched`);
            return false;
        }
        if (read.status === 'ok') {
            let parsed;
            try {
                parsed = JSON.parse(read.text);
            }
            catch (err) {
                warnSessionFile(`unparsable:${sessionPath}`, `${sessionPath} could not be parsed (${String(err?.message ?? err)}); leaving it untouched`);
                return false;
            }
            if (typeof parsed !== 'object' ||
                parsed === null ||
                Array.isArray(parsed)) {
                warnSessionFile(`unparsable:${sessionPath}`, `${sessionPath} does not hold a JSON object; leaving it untouched`);
                return false;
            }
            current = parsed;
        }
        const next = mutator(current);
        if (next === undefined)
            return true;
        return writeJsonAtomically(sessionPath, next);
    }
    finally {
        releaseSessionFileLock(lock);
    }
}
/**
 * True when `root` is the user's home folder (or a markerless descendant of
 * it) without a `.git`, mirroring the Rust session-file policy: such a folder
 * is never a project. Comparisons use canonical spellings, like Rust's
 * `dunce`, so a symlinked HOME or a root reached through a link cannot slip
 * past the textual check; a home that does not exist falls back to its
 * resolved spelling through the nearest existing ancestor.
 */
function isHomeWithoutGit(root, home = homedir()) {
    const homeCanonical = home ? canonicalThroughExisting(resolve(home)) : null;
    let current = canonicalThroughExisting(resolve(root));
    while (true) {
        if (existsSync(join(current, '.git')))
            return false;
        if (homeCanonical !== null && sameFolder(current, homeCanonical))
            return true;
        if (existsSync(join(current, '.NeuroStrata')))
            return false;
        const next = dirname(current);
        if (next === current)
            return false;
        current = next;
    }
}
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
export function resolveHookProjectDir(harness, event = {}, env = process.env, home = homedir()) {
    const cwd = asString(event?.cwd) ?? process.cwd();
    if (harness !== 'claude')
        return cwd;
    const fromEnv = asString(env.CLAUDE_PROJECT_DIR);
    if (fromEnv)
        return fromEnv;
    const sessionId = asString(event?.session_id);
    if (!sessionId)
        return cwd;
    const root = findProjectRoot(cwd, home);
    // `~/.NeuroStrata` is the user's own state, not a project's: a session
    // whose root falls back to the home folder records nothing there.
    if (home && sameFolder(root, home))
        return cwd;
    const stateDir = join(root, '.NeuroStrata');
    const sessionPath = join(stateDir, 'active_session.json');
    // Refuse a linked/non-project state directory before touching the file at
    // all: reading it can seed a session from another checkout (#378 F8).
    if (!safeProjectStateDir(root, stateDir, sessionPath))
        return cwd;
    const readSessionState = () => {
        let state = {};
        let unparsable = false;
        // Read through the same bounded, no-follow reader as
        // `mutateSessionFileLocked`: `safeProjectStateDir` checked the path, but a
        // symlink or FIFO can be swapped in between that check and this read.
        const read = readSessionFileBounded(sessionPath);
        if (read.status === 'ok') {
            try {
                const parsed = JSON.parse(read.text);
                if (typeof parsed === 'object' &&
                    parsed !== null &&
                    !Array.isArray(parsed)) {
                    state = parsed;
                }
                else {
                    unparsable = true;
                }
            }
            catch {
                unparsable = true;
            }
        }
        else if (read.status === 'refused') {
            // Refused (symlink, FIFO, oversize, unreadable) is treated like
            // unparsable: never rewrite a file this hook could not inspect.
            unparsable = true;
        }
        return { state, unparsable };
    };
    const { state, unparsable } = readSessionState();
    const dirs = asRecord(state.claude_session_dirs);
    const recorded = asString(dirs[sessionId]);
    if (asString(event?.hook_event_name) === 'SessionStart') {
        if (recorded)
            return recorded;
        // Only where NeuroStrata state already lives; never create it here.
        if (!isDirectory(stateDir) || unparsable)
            return cwd;
        mutateSessionFileLocked(root, sessionPath, (current) => {
            const merged = current ?? {};
            const currentDirs = asRecord(merged.claude_session_dirs);
            // A concurrent same-session SessionStart may have recorded a folder
            // while this hook was waiting for the lock. First writer wins: rewriting
            // it could later scope that session to a folder it never recorded.
            if (asString(currentDirs[sessionId]))
                return undefined;
            const kept = Object.entries(currentDirs).filter(([id]) => id !== sessionId);
            kept.push([sessionId, cwd]);
            return {
                ...merged,
                claude_session_dirs: Object.fromEntries(kept.slice(-CLAUDE_SESSION_DIRS_KEEP))
            };
        });
        return cwd;
    }
    return recorded ?? cwd;
}
/**
 * Replaces `path` with `value` as JSON through a uniquely named temporary
 * file in the same folder (an exclusive create, so a planted symlink is not
 * followed) and a rename, so a reader never sees half a file. Best effort:
 * on failure the old file stays, the temporary file is removed, and the
 * failure is logged.
 */
/** How long a Windows rename waits for readers of the target to close it. */
const RENAME_REPLACE_WAIT_MS = 500;
/**
 * `renameSync` over an existing file. Windows refuses to replace a file that
 * another process has open, even briefly while it reads: `EPERM`, or `EBUSY`
 * for a reader that does not share delete access. That clears when the
 * reader closes, so the rename is retried with the session lock's backoff
 * until a short deadline instead of dropping the write.
 */
function renameReplacing(from, to) {
    const deadline = sessionLockNow() + RENAME_REPLACE_WAIT_MS;
    let attempt = 0;
    while (true) {
        try {
            sessionLockTestHooks.beforeRenameReplace?.({ from, to });
            renameSync(from, to);
            return;
        }
        catch (err) {
            if (!lockEntryIsBusy(err) || !waitOutBusy(deadline, attempt++))
                throw err;
        }
    }
}
function writeJsonAtomically(path, value) {
    const tmp = `${path}.tmp-${process.pid}-${Date.now()}-${atomicWriteSeq++}`;
    let fd = null;
    try {
        fd = openSync(tmp, 'wx', 0o600);
        writeFileSync(fd, JSON.stringify(value, null, 2));
        try {
            fsyncSync(fd);
        }
        catch {
            // The close below still publishes a complete small write.
        }
        closeSync(fd);
        fd = null;
        renameReplacing(tmp, path);
        return true;
    }
    catch (err) {
        if (fd !== null) {
            try {
                closeSync(fd);
            }
            catch {
                // already closed
            }
        }
        try {
            unlinkSync(tmp);
        }
        catch {
            // nothing was written
        }
        warnSessionFile(`write-error:${path}`, `could not write ${path} (${String(err?.message ?? err)}); the previous file is unchanged`);
        return false;
    }
}
/** The NeuroStrata tools whose scope follows the session's project folder. */
const SESSION_SCOPED_TOOLS = [
    'neurostrata_task_claim',
    'neurostrata_get_snapshot'
];
/**
 * The NeuroStrata tools that carry the harness session id: every task-scoped
 * call (actions change task status too; scenarios take it for compatibility)
 * plus the graph-first
 * lookups, whose receipt (and file-lookup ledger row) it records; receipt can renew a claim. The id is
 * the host's own, never a caller-supplied label (#517, #433 point 2).
 */
const SESSION_STAMPED_TOOLS = [
    'neurostrata_task_claim',
    'neurostrata_task_create',
    'neurostrata_task_update',
    'neurostrata_task_complete',
    'neurostrata_task_get',
    'neurostrata_get_snapshot',
    'neurostrata_memories_for_file',
    'neurostrata_related',
    'neurostrata_search_memory',
    'neurostrata_sparql_query',
    'neurostrata_retrieve_context',
    'neurostrata_get_memory',
    'neurostrata_get_neighborhood',
    'neurostrata_action',
    'neurostrata_scenario'
];
/**
 * The bare `neurostrata_<tool>` name of a NeuroStrata MCP tool, however a
 * harness spells it (`mcp__<server>__neurostrata_task_claim` in Claude Code,
 * `<server>_neurostrata_task_claim` in OpenCode, `<server>.neurostrata_task_claim`).
 * Any other name comes back unchanged. Every check against a NeuroStrata
 * tool name goes through this, or the prefixed names real harnesses send
 * never match.
 */
export function canonicalToolName(toolName) {
    const name = String(toolName ?? '');
    // The last `neurostrata_` that starts the name or follows a separator. A
    // string search, not a backtracking regex: the name comes from the host.
    const at = name.lastIndexOf('neurostrata_');
    if (at < 0 || (at > 0 && !'_.:'.includes(name[at - 1])))
        return name;
    const bare = name.slice(at);
    return /^neurostrata_[A-Za-z0-9]\w*$/.test(bare) ? bare : name;
}
/**
 * Whether `toolName` is one of [SESSION_SCOPED_TOOLS], bare or as a harness
 * spells an MCP tool (see [canonicalToolName]).
 */
export function isSessionScopedTool(toolName) {
    return SESSION_SCOPED_TOOLS.includes(canonicalToolName(toolName));
}
/**
 * Claim scope from a linked worktree (design 6.5): `neurostrata_task_claim`
 * and `neurostrata_get_snapshot` without `worktree`, `project_root` or `cwd`
 * are scoped by the daemon to the namespace's registry root, the main
 * checkout when a marker applies. This passes the session's project folder
 * as `worktree` instead. Changes `args` in place; true when it did.
 */
export function addSessionWorktree(toolName, args, projectDir) {
    if (!isSessionScopedTool(toolName) || !projectDir)
        return false;
    if (args === null || typeof args !== 'object' || Array.isArray(args))
        return false;
    if (asString(args.worktree) ||
        asString(args.project_root) ||
        asString(args.cwd))
        return false;
    args.worktree = projectDir;
    return true;
}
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
export function stampHarnessSessionId(toolName, args, hostSessionId, hostAgentId) {
    if (!hostSessionId || args === null || typeof args !== 'object')
        return false;
    const tool = canonicalToolName(toolName);
    if (!SESSION_STAMPED_TOOLS.includes(tool))
        return false;
    const { sessionId, agentId } = callerSession(hostSessionId, hostAgentId);
    let changed = false;
    if (args.session_id !== sessionId) {
        args.session_id = sessionId;
        changed = true;
    }
    if (agentId) {
        if (args.agent_id !== agentId) {
            args.agent_id = agentId;
            changed = true;
        }
    }
    else if ('agent_id' in args) {
        delete args.agent_id;
        changed = true;
    }
    return changed;
}
/**
 * OpenCode runs a subagent as a child session with its own id. Every plugin
 * sends one shape: `session_id` is the top-level session and `agent_id` the
 * subagent. Filled from the event stream's `session.created` (`parentID`)
 * for this folder's sessions; see [openCodeSessionReport].
 */
const sessionParents = new Map();
/** Records that `child` is a subagent session of `parent`. */
export function recordSessionParent(child, parent) {
    if (!child || !parent || child === parent)
        return;
    sessionParents.set(child, parent);
    resolvedSessionRoots.delete(child);
    unresolvedSessionLookups.delete(child);
}
/**
 * The map is also kept in the folder's `active_session.json`: OpenCode
 * hot-reloads plugins, and a reloaded plugin sees no `session.created` for a
 * subagent that is already running. `parent` null forgets `child`; the
 * newest `SESSION_PARENTS_MAX` entries are kept.
 */
const SESSION_PARENTS_KEY = 'session_parents';
const SESSION_PARENTS_MAX = 200;
function keepSessionParent(folder, child, parent) {
    mutateSessionFileLocked(folder, sessionStatePath(folder), (current) => {
        const state = current ?? {};
        const parents = { ...asRecord(state[SESSION_PARENTS_KEY]) };
        if (parents[child] === (parent ?? undefined))
            return undefined;
        delete parents[child];
        if (parent !== null)
            parents[child] = parent;
        const kept = Object.entries(parents).slice(-SESSION_PARENTS_MAX);
        return { ...state, [SESSION_PARENTS_KEY]: Object.fromEntries(kept) };
    });
}
/** Reads the map an earlier load of the plugin kept for `folder`. */
export function loadSessionParents(folder) {
    mutateSessionFileLocked(folder, sessionStatePath(folder), (current) => {
        const kept = asRecord(current?.[SESSION_PARENTS_KEY]);
        for (const [child, parent] of Object.entries(kept))
            if (typeof parent === 'string' && !sessionParents.has(child))
                recordSessionParent(child, parent);
        return undefined;
    });
}
/**
 * The host context's session lookup, when the harness offers one. OpenCode V2
 * exposes `ctx.session.get({ sessionID })`, which answers a child's
 * `parentID` even when its `session.created` event was missed (a plugin
 * reload, or a child that started before the stream subscribed).
 */
function hostSessionGet() {
    const get = pluginCtx?.session?.get;
    if (typeof get !== 'function')
        return null;
    return (sessionID) => get.call(pluginCtx.session, { sessionID });
}
/**
 * What a host lookup answered: sessions confirmed as roots, sessions it could
 * not answer for, and folders whose persisted parent map was already read.
 * All bounded; `session.created` drops a session's entry so a later lookup
 * can answer again. A session in neither cache is not a root yet.
 */
const resolvedSessionRoots = new Set();
const unresolvedSessionLookups = new Set();
const sessionParentFolders = new Set();
/** Sessions the event stream reported deleted: their late calls are stale. */
const endedSessions = new Set();
const SESSION_PARENT_CACHE_MAX = 512;
const SESSION_PARENT_MAX_DEPTH = 8;
function boundSessionParentCache(cache) {
    while (cache.size > SESSION_PARENT_CACHE_MAX) {
        const oldest = cache.values().next().value;
        if (oldest === undefined)
            break;
        cache.delete(oldest);
    }
}
function ensureSessionParentsLoaded(folder) {
    if (sessionParentFolders.has(folder))
        return;
    sessionParentFolders.add(folder);
    boundSessionParentCache(sessionParentFolders);
    loadSessionParents(folder);
}
/**
 * Learn `sessionId`'s ancestors from the host when the event stream has not
 * recorded them. Fail-soft: a failed lookup marks the session unresolved, and
 * the working-set writers treat that as not a root, so a stale child can
 * never replace its parent's record on a guess. Nested children resolve too,
 * bounded and cycle-safe. A harness without a session lookup keeps the old
 * behavior: an unknown session is a root.
 */
export async function resolveSessionParent(sessionId, folder) {
    if (!sessionId)
        return;
    if (sessionParents.has(sessionId))
        return;
    if (resolvedSessionRoots.has(sessionId) ||
        unresolvedSessionLookups.has(sessionId))
        return;
    const root = folder ?? effectiveProjectRoot(config);
    ensureSessionParentsLoaded(root);
    if (sessionParents.has(sessionId))
        return;
    const get = hostSessionGet();
    if (get === null)
        return;
    let info;
    try {
        info = await get(sessionId);
    }
    catch {
        unresolvedSessionLookups.add(sessionId);
        boundSessionParentCache(unresolvedSessionLookups);
        return;
    }
    const parent = asString(asRecord(info).parentID);
    if (!parent || parent === sessionId) {
        resolvedSessionRoots.add(sessionId);
        boundSessionParentCache(resolvedSessionRoots);
        return;
    }
    recordSessionParent(sessionId, parent);
    keepSessionParent(root, sessionId, parent);
    const seen = new Set([sessionId, parent]);
    let current = parent;
    for (let depth = 1; depth < SESSION_PARENT_MAX_DEPTH; depth++) {
        if (sessionParents.has(current) || resolvedSessionRoots.has(current))
            return;
        let ancestorInfo;
        try {
            ancestorInfo = await get(current);
        }
        catch {
            return;
        }
        const ancestor = asString(asRecord(ancestorInfo).parentID);
        if (!ancestor || ancestor === current) {
            resolvedSessionRoots.add(current);
            boundSessionParentCache(resolvedSessionRoots);
            return;
        }
        if (seen.has(ancestor))
            return;
        seen.add(ancestor);
        recordSessionParent(current, ancestor);
        keepSessionParent(root, current, ancestor);
        current = ancestor;
    }
}
/**
 * Synchronous gate in front of [resolveSessionParent]: it loads the folder's
 * persisted parent map (cheap when already read) and answers whether a host
 * lookup could still teach anything. Awaiting the resolver when it cannot
 * would add a pointless tick to hook paths that must keep their timing.
 */
function sessionParentLookupNeeded(sessionId, folder) {
    if (!sessionId)
        return false;
    ensureSessionParentsLoaded(folder);
    if (sessionParents.has(sessionId))
        return false;
    if (resolvedSessionRoots.has(sessionId) ||
        unresolvedSessionLookups.has(sessionId))
        return false;
    return hostSessionGet() !== null;
}
/**
 * Whether this session may take the folder's single root working-set slot.
 * A known child never may. With a host lookup, only a session the host
 * confirmed as a root may; a failed lookup is not a root. Without one
 * (CLI hooks, other harnesses) an unknown session is a root, as before.
 */
function sessionOwnsRootSlot(sessionId) {
    if (rootSessionOf(sessionId) !== sessionId)
        return false;
    if (hostSessionGet() === null)
        return true;
    return resolvedSessionRoots.has(sessionId) && !sessionParents.has(sessionId);
}
/** Child sessions keep their own working-set slot, never the root's. */
function wsUsesOwnWorkingSetSlot(sessionId) {
    return !sessionOwnsRootSlot(sessionId);
}
/** The top-level session of `id`: itself unless it is a known subagent's. */
export function rootSessionOf(id) {
    let current = id;
    const seen = new Set([current]);
    for (;;) {
        const parent = sessionParents.get(current);
        if (!parent || seen.has(parent))
            return current;
        seen.add(parent);
        current = parent;
    }
}
/**
 * The caller of a call in the shape the daemon reads: the top-level session
 * and, for a subagent, its id. `agentId` is the harness's subagent id when it
 * gives one (Claude Code, Codex); an OpenCode child session is its own agent
 * id.
 */
export function callerSession(sessionId, agentId) {
    const root = rootSessionOf(sessionId);
    return {
        sessionId: root,
        agentId: agentId ?? (root !== sessionId ? sessionId : undefined)
    };
}
/**
 * 1. Walk up to findProjectRoot(startDir) checking <dir>/.NeuroStrata/session_queries.json;
 *    if it parses as JSON with a non-empty string .namespace, return it trimmed.
 * 2. Otherwise return basename(findProjectRoot(startDir)) || "default".
 */
export function discoverProjectNamespace(startDir = process.cwd()) {
    const root = findProjectRoot(startDir);
    let current = resolve(startDir);
    while (true) {
        const sessionQueriesPath = join(current, '.NeuroStrata', 'session_queries.json');
        try {
            if (existsSync(sessionQueriesPath)) {
                const content = readFileSync(sessionQueriesPath, 'utf8');
                const parsed = JSON.parse(content);
                if (parsed !== null &&
                    typeof parsed === 'object' &&
                    typeof parsed.namespace === 'string' &&
                    parsed.namespace.trim() !== '') {
                    return parsed.namespace.trim();
                }
            }
        }
        catch {
            // fall through to next ancestor
        }
        if (current === root)
            break;
        const next = dirname(current);
        if (next === current)
            break;
        current = next;
    }
    return basename(root) || 'default';
}
// ──────────────────────────────────────────────────────────────────────
// OpenCode V2 project-root & namespace resolution
// ──────────────────────────────────────────────────────────────────────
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
export function resolveProjectRoot(ctx) {
    const c = ctx ?? {};
    return (asString(c?.location?.project?.canonical) ??
        asString(c?.location?.project?.root) ??
        asString(c?.location?.directory) ??
        asString(c?.projectDir) ??
        asString(c?.directory) ??
        asString(c?.cwd) ??
        process.cwd());
}
/**
 * Load an optional plugin config from <projectRoot>/.NeuroStrata/
 * (neurostrata-plugin.json, then PluginConfig.json). Missing or malformed
 * files are a no-op; the host-supplied ctx.config always wins the merge.
 */
function loadPluginConfigFromDisk(projectRoot) {
    for (const file of ['neurostrata-plugin.json', 'PluginConfig.json']) {
        const p = join(projectRoot, '.NeuroStrata', file);
        if (existsSync(p)) {
            try {
                return asRecord(JSON.parse(readFileSync(p, 'utf8')));
            }
            catch {
                // ignore malformed / unreadable config files
            }
        }
    }
    return {};
}
/** The folder an in-process host's agent works in; tool paths start there. */
function agentDirFromCtx(ctx) {
    return (asString(ctx?.location?.directory) ??
        asString(ctx?.directory) ??
        asString(ctx?.cwd) ??
        process.cwd());
}
/** Effective project root for reading .NeuroStrata state files. */
function effectiveProjectRoot(config) {
    return config.projectRoot ?? resolveProjectRoot();
}
// ──────────────────────────────────────────────────────────────────────
// Credential
// ──────────────────────────────────────────────────────────────────────
export function daemonTokenPath(tokenFile) {
    if (tokenFile && tokenFile.trim() !== '') {
        return tokenFile.trim();
    }
    const envTokenDir = (typeof process !== 'undefined' &&
        process.env?.NEUROSTRATA_TOKEN_DIR?.trim()) ??
        '';
    if (envTokenDir) {
        return envTokenDir;
    }
    return join(homedir(), '.config', 'neurostrata', DEFAULT_TOKEN_FILE);
}
export function loadDaemonToken(tokenFile) {
    try {
        const raw = readFileSync(daemonTokenPath(tokenFile), 'utf8').trim();
        return raw.length > 0 ? raw : null;
    }
    catch {
        return null;
    }
}
export function buildHeaders(token) {
    const headers = { 'Content-Type': 'application/json' };
    if (token)
        headers.Authorization = `Bearer ${token}`;
    return headers;
}
export function buildToolCallRequest(id, name, args) {
    return {
        jsonrpc: '2.0',
        id,
        method: 'tools/call',
        params: { name, arguments: args }
    };
}
export function buildToolsListRequest(id) {
    return { jsonrpc: '2.0', id, method: 'tools/list', params: {} };
}
export function extractToolText(result) {
    const content = result?.content;
    if (!Array.isArray(content))
        throw new Error('tool result carried no content array');
    const text = content
        .map((part) => (typeof part?.text === 'string' ? part.text : ''))
        .filter((part) => part.length > 0)
        .join('\n');
    if (text.length === 0)
        throw new Error('tool result carried no text content');
    return text;
}
export function extractToolNames(result) {
    const tools = result
        ?.tools;
    if (!Array.isArray(tools))
        throw new Error('tools/list returned no tools array');
    return tools
        .map((tool) => (typeof tool?.name === 'string' ? tool.name : ''))
        .filter((name) => name.length > 0);
}
/** A hook must finish within the harness budget even when the daemon hangs. */
export const SESSION_EVENT_TIMEOUT_MS = 1500;
/** Reports kept for a retry, oldest dropped first. */
export const SESSION_EVENT_PENDING_MAX = 10;
/** End/compact TTL: below daemon OCCURRED_AT_SKEW_SECS (300s) minus 10s margin. */
export const SESSION_EVENT_PENDING_TTL_MS = 290 * 1000;
/** Start TTL: start is trusted longer and opens a recall epoch, so keep 10m. */
export const SESSION_EVENT_START_PENDING_TTL_MS = 10 * 60 * 1000;
/** A reset's TTL: the daemon drops an idle session's record after a day. */
const SESSION_EVENT_RESET_TTL_MS = 24 * 60 * 60 * 1000;
/** Future skew allowed before a queued stamp is treated as not live. */
export const SESSION_EVENT_FUTURE_SKEW_MS = 60 * 1000;
/** The plugin-only MCP tool a lifecycle report is sent as; agents do not
 *  see it in tools/list. */
const SESSION_REPORT_TOOL = 'neurostrata_session_report';
/** What a daemon without that tool answers, as a successful tool result. */
const SESSION_REPORT_UNKNOWN = `Unknown tool: ${SESSION_REPORT_TOOL}`;
/**
 * Whether a report the daemon did not accept is worth sending again: only
 * when the daemon did not answer, failed, or is too old to know the tool
 * (status 0 or 5xx; see postSessionEventOnce). Any other answer would be
 * the same next time.
 */
function sessionEventRetriable(status) {
    return status === 0 || status >= 500;
}
function escapeHandoffText(value) {
    // Handoffs are rendered as one line each inside a system block (not a
    // parsed [NeuroStrata ...] frame field). Line breaks/separators are the
    // injection vector (forged lines/markers), so collapse them. %, [, ] are
    // intentionally NOT J-9-escaped here: this block is prefix-matched as a
    // whole and percent-encoding would corrupt legitimate note content (e.g.
    // [event_id]). J-9 frame escaping remains separate (wsEscapeFrameToken).
    return value.replace(/[\r\n\u2028\u2029\u0085]+/g, ' ').trim();
}
/**
 * The handoffs a starting session should read first, one line each; empty
 * when there are none.
 */
export function renderHandoffs(handoffs) {
    const lines = (handoffs ?? [])
        .filter((h) => typeof h.note === 'string' && h.note.trim() !== '')
        .map((h) => {
        const taskId = escapeHandoffText(String(h.task_id ?? '?')) || '?';
        const title = typeof h.title === 'string' && h.title.trim()
            ? ` (${escapeHandoffText(h.title)})`
            : '';
        const note = escapeHandoffText(h.note);
        return `- ${taskId}${title}: ${note}`;
    });
    if (lines.length === 0)
        return '';
    return `${SESSION_HANDOFFS_OPEN} where earlier work stopped:\n${lines.join('\n')}`;
}
const SESSION_HANDOFFS_OPEN = '[NeuroStrata Handoffs]';
/** The handoffs a start reply named that no start frame showed, rendered,
 *  by session id: OpenCode has no start frame, and a start sent again from
 *  the pending queue is answered after its frame went out. */
const startHandoffsToShow = new Map();
/** Sessions whose hook has looked for its note: one that comes now is for the
 *  next hook, a process of its own. */
const startHandoffsTaken = new Set();
/** Hosts with hooks of ours whose text the model never sees. There a hook takes
 *  a note only once it is known to show it (`noteWanted`). */
const HOSTS_WITH_SILENT_HOOKS = new Set([
    'Antigravity',
    'Cursor',
    'Kiro',
    'Muse Code',
    'Nous Hermes',
    'Pi'
]);
let noteWanted = false;
/** Event ids of starts that this process sent and left in the queue for a hook
 *  that shows their note. */
const startsKept = new Set();
/** Whether a note that comes now has to wait for another hook. */
const noteWaits = (sessionId) => startHandoffsTaken.has(sessionId) ||
    (perEventProcess() &&
        !noteWanted &&
        HOSTS_WITH_SILENT_HOOKS.has(activeHarnessName ?? ''));
/** In-flight start reports per session so the first context hook can wait for
 *  the start handoffs instead of polling. */
const pendingStartReports = new Map();
/** Sessions for which a start report was sent or is being sent, so the
 *  watcher and the context fallback never send it twice. */
const startReportsStarted = new Set();
/** OpenCode: session reports go out one after another, from the event
 *  stream and from context-fallback starts alike, so a late answer to an
 *  older report never replaces what a newer one brought. */
let openCodeReports = Promise.resolve();
function claimStartReport(sessionId) {
    if (!sessionId)
        return false;
    if (startReportsStarted.has(sessionId))
        return false;
    startReportsStarted.add(sessionId);
    return true;
}
function trackPendingStartReport(sessionId, work) {
    const safe = work.catch(() => { });
    pendingStartReports.set(sessionId, safe);
    void safe.finally(() => {
        if (pendingStartReports.get(sessionId) === safe)
            pendingStartReports.delete(sessionId);
    });
}
async function awaitPendingStartReport(sessionId, timeoutMs = 2000) {
    if (!sessionId)
        return;
    const pending = pendingStartReports.get(sessionId);
    if (!pending)
        return;
    await finishedWithin(pending.catch(() => { }), timeoutMs);
}
/** Sends an OpenCode report once earlier ones are answered. Never rejects. */
function queueOpenCodeReport(send) {
    openCodeReports = openCodeReports.then(send).catch((err) => {
        console.error('neurostrata: session event report failed:', err);
    });
    return openCodeReports;
}
/** Compactions being reported, by session id. The next context waits for
 *  the report so it injects the refreshed handoff, not the stale one. */
const compactionReports = new Map();
/** Compactions whose outcome the stream has not told yet, by session id,
 *  with what ends the hold the compaction hook began. */
const expectedCompactions = new Map();
function holdContextFor(sessionId, report, tombstoneOnSettle) {
    // Event-first: leave settled tombstone so a late hook consumes it.
    // Hook-first: delete on settle so next compaction hook creates a fresh hold.
    const entry = {
        report,
        settled: false,
        tombstone: tombstoneOnSettle,
        hookSeen: false,
        settledAt: 0
    };
    compactionReports.set(sessionId, entry);
    const done = () => {
        const cur = compactionReports.get(sessionId);
        if (cur !== entry)
            return;
        if (tombstoneOnSettle && !cur.hookSeen) {
            cur.settled = true;
            cur.settledAt = Date.now();
        }
        else
            compactionReports.delete(sessionId);
    };
    report.then(done, done);
}
const COMPACTION_TOMBSTONE_LATE_HOOK_MS = 4000;
function expectCompactionEvent(sessionId) {
    const cur = compactionReports.get(sessionId);
    // Event arrived before hook: keep pending report; consume tombstone/mark seen.
    if (cur && !expectedCompactions.has(sessionId)) {
        if (cur.settled) {
            // A settled tombstone is a late hook only when recent; an old/stray
            // tombstone must not eat a real new hook.
            const age = Date.now() - (cur.settledAt || 0);
            compactionReports.delete(sessionId);
            if (cur.tombstone && age <= COMPACTION_TOMBSTONE_LATE_HOOK_MS)
                return;
            // Stale tombstone: drop it and fall through to create a normal hook-first
            // hold so a real next compaction (hook before event) is not missed.
        }
        else {
            // Hook arrived while event-first report still pending: consume it so it
            // deletes on settle (no stale tombstone for next compaction).
            cur.hookSeen = true;
            return;
        }
    }
    // Duplicate/late hook while already waiting for the compaction event: keep
    // the existing hold (dropping it would stall or lose the report association).
    if (expectedCompactions.has(sessionId))
        return;
    let resolve;
    const gate = new Promise((r) => {
        resolve = r;
    });
    expectedCompactions.set(sessionId, (r) => resolve(r));
    // Await gate (event arrival) then the real report; no tombstone on settle.
    const report = gate.then((r) => r ?? Promise.resolve());
    holdContextFor(sessionId, report, false);
}
function settleExpectedCompaction(sessionId, report) {
    const resolve = expectedCompactions.get(sessionId);
    if (!resolve)
        return false;
    expectedCompactions.delete(sessionId);
    resolve(report);
    return true;
}
function trackCompactionReport(sessionId, report) {
    // Hook-first: resolve deferred (held report chains to it). No tombstone.
    // Event-first: hold real report with tombstone so late hook can consume.
    if (settleExpectedCompaction(sessionId, report))
        return;
    const cur = compactionReports.get(sessionId);
    if (cur && cur.tombstone) {
        // Duplicate/stray event or failure: don't refresh a tombstone that could
        // eat the next real hook. Keep the original pending/settled entry.
        // A stale settled tombstone is cleared so a real later event can proceed.
        if (cur.settled) {
            const age = Date.now() - (cur.settledAt || 0);
            if (age > COMPACTION_TOMBSTONE_LATE_HOOK_MS) {
                compactionReports.delete(sessionId);
            }
            else {
                return;
            }
        }
        else {
            return;
        }
    }
    holdContextFor(sessionId, report, true);
}
async function awaitCompactionReport(sessionId) {
    const held = compactionReports.get(sessionId);
    if (!held || held.settled)
        return;
    held.wait ??= (async () => {
        const finished = await finishedWithin(held.report.catch(() => undefined), 2 * SESSION_EVENT_TIMEOUT_MS);
        // If we timed out waiting for an event that never arrived, drop the hold so
        // later compactions are not stalled or mis-associated.
        if (!finished) {
            const cur = compactionReports.get(sessionId);
            if (cur === held && !cur.settled) {
                settleExpectedCompaction(sessionId);
                compactionReports.delete(sessionId);
            }
        }
    })();
    await held.wait;
}
function clearCompactionReports(sessionId) {
    if (!sessionId)
        return;
    settleExpectedCompaction(sessionId);
    compactionReports.delete(sessionId);
}
function clearAllCompactionReports() {
    for (const sessionId of [...expectedCompactions.keys()])
        settleExpectedCompaction(sessionId);
    compactionReports.clear();
}
/** True when a compaction report is pending for this session. */
function hasPendingCompactionReport(sessionId) {
    if (!sessionId)
        return false;
    const cur = compactionReports.get(sessionId);
    return !!cur && !cur.settled;
}
/** Keeps the handoffs a delivered start or compaction named until its
 *  session is shown them. A compact clears any older handoff first (the
 *  pre-compaction note never outlives compaction); a successful reply may
 *  store fresh handoffs, a rejected/failed reply leaves none. False when
 *  they came too late for this hook: the start then stays queued. */
function rememberStartHandoffs(body, result) {
    if (body.kind === 'compact') {
        startHandoffsToShow.delete(body.session_id);
        if (!result.ok)
            return true;
        const text = renderHandoffs(result.handoffs);
        if (text)
            startHandoffsToShow.set(body.session_id, text);
        return true;
    }
    if (body.kind !== 'start' || !result.ok)
        return true;
    const text = renderHandoffs(result.handoffs);
    if (text && noteWaits(body.session_id)) {
        if (body.event_id)
            startsKept.add(body.event_id);
        return false;
    }
    if (text)
        startHandoffsToShow.set(body.session_id, text);
    return true;
}
/** The handoffs a session has not been shown yet, given once. */
function takeStartHandoffs(sessionId) {
    if (!sessionId)
        return undefined;
    const text = startHandoffsToShow.get(sessionId);
    startHandoffsToShow.delete(sessionId);
    return text;
}
/** OpenCode: puts the handoffs a session's start named into its context, as
 *  one system block kept in place on every call until the session compacts
 *  or ends (OpenCode builds the context for each model call). */
function injectStartHandoffs(event, sessionId) {
    const text = sessionId ? startHandoffsToShow.get(sessionId) : undefined;
    if (!text || !event || typeof event !== 'object')
        return;
    if (Array.isArray(event.system)) {
        upsertWorkingSetSystemPrefix(event.system, text, SESSION_HANDOFFS_OPEN);
    }
    else if (typeof event.additionalContext === 'string' &&
        !event.additionalContext.includes(SESSION_HANDOFFS_OPEN)) {
        event.additionalContext = event.additionalContext
            ? `${event.additionalContext}\n${text}`
            : text;
    }
    else if (event.additionalContext === undefined) {
        event.additionalContext = text;
    }
}
/** The binding of a daemon client: a hash of its endpoint and token. A
 *  planter who cannot read the token cannot forge an entry that matches. */
export function sessionEventAuthBinding(endpoint, token) {
    return createHash('sha256')
        .update(`${endpoint}\n${token ?? ''}`, 'utf8')
        .digest('hex');
}
/** Whether a queued report belongs to this client: one bound to its own
 *  endpoint/token, or a legacy unbound report when the client has no token.
 *  A caller with no binding owns only unbound reports. */
function sessionEventOwned(e, binding, tokenless) {
    if (binding === undefined)
        return !e.auth;
    return e.auth === binding || (tokenless && !e.auth);
}
/** Whether `a` and `b` are the two halves of one handover: an end of the
 *  session a queued start replaces (#672 PR #631 P3-20). */
function pendingPairPartner(a, b) {
    return ((a.body.kind === 'end' &&
        b.body.kind === 'start' &&
        b.body.replaces === a.body.session_id) ||
        (b.body.kind === 'end' &&
            a.body.kind === 'start' &&
            a.body.replaces === b.body.session_id));
}
/** Whether no other pending report depends on this one's delivery: an end
 *  whose replacing start is queued, or that start itself, is protected —
 *  per pair, not per entry, so ten orphan starts are all expendable and
 *  force no compromise (P3-20). Every other report — a compaction, a
 *  plain start, an orphan start whose end was already delivered, an
 *  orphan end no start waits on — goes without breaking a pair. */
function expendablePendingEvent(e, list) {
    return !list.some((o) => o !== e && pendingPairPartner(e, o));
}
/** Event time in epoch ms, matching daemon epoch_of semantics. */
function eventTimeMs(raw) {
    if (typeof raw === 'number') {
        if (!Number.isInteger(raw))
            return Number.NaN;
        return Math.abs(raw) > 10_000_000_000 ? raw : raw * 1000;
    }
    if (typeof raw !== 'string')
        return Number.NaN;
    const s = raw.trim();
    if (/^[+-]?\d+$/.test(s))
        return Number(s) * 1000;
    if (!/^\d{4}-\d{2}-\d{2}[Tt ]\d{2}:\d{2}:\d{2}(\.\d+)?([Zz]|[+-]\d{2}:\d{2})$/.test(s))
        return Number.NaN;
    return Date.parse(s.replace(' ', 'T'));
}
/** The sessions whose other reports must keep their order with this one. */
const reportSessions = (body) => [body.session_id, body.replaces].filter((id) => id !== undefined);
/** Whether the report says that the session's context was emptied. */
function reportsReset({ kind, reason }) {
    return (kind === 'compact' ||
        (kind === 'start' &&
            /^(startup|clear|compact)$/i.test((reason ?? '').trim())));
}
/** The body to send at `now`, its age taken from the older of queued-at and
 *  occurred_at. Past the daemon's trust window a reset goes out as that alone,
 *  because without it the session's record would keep hiding rules. Null when
 *  the report is too old for that too. */
function bodyAtAge({ at, body }, now) {
    const happened = eventTimeMs(body.occurred_at);
    const age = now - (Number.isFinite(happened) ? Math.min(at, happened) : at);
    const ttl = body.kind === 'start'
        ? SESSION_EVENT_START_PENDING_TTL_MS
        : SESSION_EVENT_PENDING_TTL_MS;
    if (age <= ttl)
        return body;
    if (!reportsReset(body) || age > SESSION_EVENT_RESET_TTL_MS)
        return null;
    const { excerpt: _notRead, ...reset } = body;
    return { ...reset, recall_only: true };
}
/** Whether an entry is a report that the daemon takes: it skips one without
 *  these fields. */
function isQueuedReport(e) {
    const { at, body } = asRecord(e);
    const { namespace, session_id, folder, kind } = asRecord(body);
    return (typeof at === 'number' &&
        [namespace, session_id, folder].every((v) => asString(v)) &&
        /^(start|end|compact)$/.test(asString(kind) ?? ''));
}
/** Live pending reports, oldest first; respects ownership/cap/pair/future-skew rules. */
function livePendingEvents(raw, now, cap = SESSION_EVENT_PENDING_MAX, excludeId, owned = () => true, protectedId) {
    if (!Array.isArray(raw))
        return [];
    const valid = raw
        .filter(isQueuedReport)
        .map((e, i) => typeof e.id === 'string' && e.id ? e : { ...e, id: `queued-${e.at}-${i}` });
    const live = valid
        .filter((e) => !(e.id === excludeId && owned(e)) &&
        e.at - now <= SESSION_EVENT_FUTURE_SKEW_MS &&
        bodyAtAge(e, now) !== null)
        .sort((a, b) => a.at - b.at);
    while (live.filter(owned).length > cap) {
        // Never drop newest/protected entry; evict only owned expendable entries/pairs.
        const protectedAt = (e, k) => k === live.length - 1 || e.id === protectedId;
        const canGo = (e, k) => !protectedAt(e, k) && owned(e) && expendablePendingEvent(e, live);
        // A session's last reset goes last: losing it would hide rules.
        const lastReset = (e, k) => reportsReset(e.body) &&
            !live.some((o, n) => n > k &&
                reportsReset(o.body) &&
                o.body.session_id === e.body.session_id);
        const other = live.findIndex((e, k) => canGo(e, k) && !lastReset(e, k));
        const i = other >= 0 ? other : live.findIndex(canGo);
        if (i >= 0) {
            live.splice(i, 1);
            continue;
        }
        let droppedPair = false;
        for (let first = 0; first < live.length - 1 && !droppedPair; first++) {
            if (!owned(live[first]) || protectedAt(live[first], first))
                continue;
            const partner = live.findIndex((e, k) => k !== first &&
                !protectedAt(e, k) &&
                owned(e) &&
                pendingPairPartner(live[first], e));
            if (partner >= 0) {
                live.splice(Math.max(first, partner), 1);
                live.splice(Math.min(first, partner), 1);
                droppedPair = true;
            }
        }
        if (droppedPair)
            continue;
        break;
    }
    return live;
}
function sessionStatePath(projectRoot) {
    return join(projectRoot, '.NeuroStrata', 'active_session.json');
}
/** Queue report for retry in active_session.json; excerpt is reread from transcript. */
function enqueuePendingSessionEvent(projectRoot, body, now = Date.now(), transcriptPath, auth, cap = SESSION_EVENT_PENDING_MAX, tokenless = false) {
    const owned = (e) => sessionEventOwned(e, auth, tokenless);
    const { excerpt: _notKept, ...stored } = body;
    if (!stored.occurred_at)
        stored.occurred_at = new Date(now).toISOString();
    if (!stored.event_id)
        stored.event_id = randomUUID();
    const entry = {
        id: stored.event_id,
        at: now,
        body: stored
    };
    if (transcriptPath)
        entry.transcript_path = transcriptPath;
    if (auth)
        entry.auth = auth;
    let kept = false;
    const saved = mutateSessionFileLocked(projectRoot, sessionStatePath(projectRoot), (current) => {
        const state = current ?? {};
        const pending = livePendingEvents([
            ...(Array.isArray(state.pending_events) ? state.pending_events : []),
            entry
        ], now, cap, undefined, owned, entry.id);
        kept = pending.some((e) => e === entry);
        return { ...state, pending_events: pending };
    });
    return saved && kept ? entry : null;
}
/**
 * Keeps a report for a retry in `active_session.json` (#467's lock). Its
 * excerpt is not written: `transcriptPath` is, and the excerpt is read from
 * it again when the report goes out.
 */
export function queuePendingSessionEvent(projectRoot, body, now = Date.now(), transcriptPath, auth, tokenless = false) {
    return (enqueuePendingSessionEvent(projectRoot, body, now, transcriptPath, auth, SESSION_EVENT_PENDING_MAX, tokenless) !== null);
}
/** The queued reports; null when the file could not be read. */
function readPendingSessionEvents(projectRoot, now, cap = SESSION_EVENT_PENDING_MAX, owned) {
    let pending = [];
    const read = mutateSessionFileLocked(projectRoot, sessionStatePath(projectRoot), (current) => {
        pending = livePendingEvents(current?.pending_events, now, cap, undefined, owned);
        return undefined;
    });
    return read || !existsSync(sessionStatePath(projectRoot)) ? pending : null;
}
function dropPendingSessionEvent(projectRoot, id, now, owned) {
    mutateSessionFileLocked(projectRoot, sessionStatePath(projectRoot), (current) => {
        if (current === null || !('pending_events' in current))
            return undefined;
        const queued = current.pending_events;
        const rest = livePendingEvents(queued, now, Number.POSITIVE_INFINITY, id, owned);
        // A damaged entry can be a reset, so it has to stay visible.
        if (Array.isArray(queued))
            rest.push(...queued.filter((e) => !isQueuedReport(e)));
        if (rest.length > 0)
            return { ...current, pending_events: rest };
        const { pending_events: _done, ...state } = current;
        return state;
    });
}
/** Brings the queue back to its limit, never at the cost of `keepId`. */
function trimPendingSessionEvents(projectRoot, keepId, owned) {
    mutateSessionFileLocked(projectRoot, sessionStatePath(projectRoot), (current) => {
        const queued = current?.pending_events;
        const kept = livePendingEvents(queued, Date.now(), SESSION_EVENT_PENDING_MAX, undefined, owned, keepId);
        if (!Array.isArray(queued) || kept.length === queued.length)
            return undefined;
        return { ...current, pending_events: kept };
    });
}
function warnExpiredReport(body) {
    console.warn('[NeuroStrata] Dropped expired session report (past daemon trust window)', { kind: body.kind, session_id: body.session_id, event_id: body.event_id });
}
function pendingBody(e) {
    const excerpt = lastAssistantExcerpt(e.transcript_path);
    const body = e.body.occurred_at
        ? e.body
        : { ...e.body, occurred_at: new Date(e.at).toISOString() };
    return excerpt ? { ...body, excerpt } : body;
}
/** Decode one neurostrata_session_report reply (200=drop/unread, 403=auth, 503=retry). */
function decodeSessionReportReply(envelope, id) {
    const unread = { ok: false, status: 200 };
    if (typeof envelope !== 'object' || envelope === null)
        return unread;
    const rpc = envelope;
    if (rpc.jsonrpc !== '2.0' || rpc.id !== id)
        return unread;
    if (rpc.error !== undefined && rpc.error !== null)
        return unread;
    const result = rpc.result;
    if (typeof result !== 'object' || result === null || Array.isArray(result))
        return unread;
    if (result.isError)
        return unread;
    const content = result.content;
    const first = Array.isArray(content) ? content[0] : undefined;
    if (typeof first !== 'object' || first === null)
        return unread;
    const block = first;
    if (block.type !== 'text' || typeof block.text !== 'string')
        return unread;
    const text = block.text;
    if (text === SESSION_REPORT_UNKNOWN ||
        text.startsWith(`${SESSION_REPORT_UNKNOWN}\n\n`))
        return { ok: false, status: 503 };
    let reply;
    try {
        reply = JSON.parse(text);
    }
    catch {
        return unread;
    }
    if (typeof reply !== 'object' || reply === null || Array.isArray(reply))
        return unread;
    const fields = reply;
    if (typeof fields.ok !== 'boolean')
        return unread;
    if (fields.skipped === 'folder not authorized')
        return { ok: false, status: 403 };
    if (fields.error !== undefined && fields.error !== null)
        return { ok: false, status: 503, answered: true };
    if (fields.ok !== true)
        return { ok: false, status: 200 };
    if (!Array.isArray(fields.handoffs))
        return { ok: true, status: 200 };
    const handoffs = fields.handoffs.filter((h) => typeof h === 'object' && h !== null && !Array.isArray(h));
    return { ok: true, status: 200, handoffs };
}
/** Marks `err` with its kind. The error itself stays as it is, so callers that
 *  read its message, name or cause see no difference. */
function mcpError(kind, err) {
    return Object.assign(err, { kind });
}
function mcpErrorKind(err) {
    return err?.kind;
}
/** The JSON body of a reply the daemon marked as an error; empty without one. */
function failedReplyBody(err) {
    const { replyText } = asRecord(err);
    try {
        return typeof replyText === 'string' ? asRecord(JSON.parse(replyText)) : {};
    }
    catch {
        return {};
    }
}
/** How long a session's start may wait for a daemon that its host is starting:
 *  2 to 2.5 s where measured. A project whose daemon never starts pays this at
 *  every session start. */
const DAEMON_START_WAIT_MS = 5000;
const DAEMON_START_POLL_MS = 100;
/** False when the connection to `endpoint` is refused: nothing listens there.
 *  Any answer counts, and so does none in half a second or in `leftMs`. */
async function takesConnections(endpoint, leftMs) {
    try {
        const signal = AbortSignal.timeout(Math.max(1, Math.min(DAEMON_START_POLL_MS * 5, Math.floor(leftMs))));
        await (await fetch(endpoint, { signal })).body?.cancel();
        return true;
    }
    catch (err) {
        // Node gives the code on the error's cause, Bun on the error itself.
        const { code, cause } = asRecord(err);
        return ![code, asRecord(cause).code].some((c) => c === 'ECONNREFUSED' || c === 'ConnectionRefused');
    }
}
/** Waits for `work` at most `timeoutMs` (no limit when undefined); false when
 *  the time ran out first. `work` goes on in the background then. */
async function finishedWithin(work, timeoutMs) {
    if (timeoutMs === undefined) {
        await work;
        return true;
    }
    let timer;
    try {
        return await Promise.race([
            work.then(() => true),
            new Promise((resolve) => {
                timer = setTimeout(() => resolve(false), timeoutMs);
            })
        ]);
    }
    finally {
        clearTimeout(timer);
    }
}
export class NeuroStrataMCPClient {
    endpoint;
    token;
    formerBindings = new Set();
    timeoutMs;
    requestId = 0;
    /** The last call to end ran into its time limit. In memory only: the next
     *  hook is a new process and asks again. */
    hangs = false;
    /** The same for the last lifecycle report. */
    reportHung = false;
    /** An untracked rules call was answered beside a call that was slow. */
    answeredBeside = false;
    /** Project folder whose queue of lifecycle reports this client sends. That
     *  file alone tells which reports the daemon may not have yet. */
    queueRoot = null;
    /** The queue may hold a report that no flush is sending. */
    flushDue = false;
    /** Sessions and agents this process works for: those whose reports it queued
     *  and those that its calls named, until it reports their end. */
    hosted = new Set();
    /** Reports sent but not answered yet, by id. */
    sending = new Map();
    /** Reports not to send again before `retryOtherReports`, by id: those that
     *  got no answer in time, and other sessions' reports that failed at all. */
    failedReports = new Map();
    /** Queued reports that wait here for their turn, by id, with the answer if a
     *  flush of this client sent one meanwhile. Another process can trim one
     *  from the file, so its reset counts from here too. */
    waiting = new Map();
    /** Sessions with a report that the queue file did not take. */
    unsaved = new Set();
    /** The last flush before a call; it can outlast that call's time limit. */
    lastFlush = Promise.resolve();
    /** Daemon context epoch last seen per bounded session key.
     *  a clear or compaction in another process advances it, so a touch
     *  sends the stale known_epoch and the daemon re-sends what the caller
     *  may have lost (F0373). Empty after a restart: the first touch then
     *  sends no known_epoch and adopts the epoch from the daemon's reply. */
    contextEpochs = new Map();
    /** Daemon memory advisory captured on the last errored tool call, drained by
     *  the plugin's execute.after handler so the agent sees it as a suffix line
     *  rather than an opaque throw. Cleared on every callTool. */
    pendingDaemonAdvisory = null;
    constructor(options) {
        this.endpoint = options.endpoint;
        this.token = options.token;
        this.timeoutMs = options.timeoutMs;
    }
    /** Names this daemon address and token without giving the token away. */
    authBinding() {
        return sessionEventAuthBinding(this.endpoint, this.token);
    }
    /** Uses `token` from the next request on. Reports this client queued under
     *  the old one stay its own: left behind, a compaction would never reach
     *  the daemon and rules would count as still held. */
    replaceToken(token) {
        this.formerBindings.add(this.authBinding());
        this.token = token;
    }
    ownsReport(e) {
        return (sessionEventOwned(e, this.authBinding(), !this.token) ||
            (e.auth !== undefined && this.formerBindings.has(e.auth)));
    }
    /** Waits while nothing listens at the endpoint, for at most
     *  `DAEMON_START_WAIT_MS`. True when it had to wait and something listens
     *  now. A wait that nobody awaits (`background`) does not keep an ending
     *  process alive. */
    async waitForStart(background = false) {
        const until = performance.now() + DAEMON_START_WAIT_MS;
        for (let waited = false;; waited = true) {
            if (await takesConnections(this.endpoint, until - performance.now())) {
                // What failed before found nothing listening.
                if (waited)
                    this.retryOtherReports();
                return waited;
            }
            if (performance.now() + DAEMON_START_POLL_MS > until)
                return false;
            await new Promise((resolve) => {
                const poll = setTimeout(resolve, DAEMON_START_POLL_MS);
                if (background)
                    poll.unref();
            });
        }
    }
    /** Drain the advisory captured by the last errored callTool, if any. */
    flushPendingAdvisory() {
        const advisory = this.pendingDaemonAdvisory;
        this.pendingDaemonAdvisory = null;
        return advisory;
    }
    /** Notes whom this process works for. A start that waited for one of them can
     *  go out now. */
    host(ids) {
        for (const id of ids)
            if (id && !this.hosted.has(id)) {
                this.hosted.add(id);
                this.flushDue = true;
            }
    }
    /** Flush queued reports for watched folder, those of the sessions or agents
     *  in `callers` first; false if any remain. Does not wait for a flush that
     *  runs already. */
    async flushWatchedSessionEvents(...callers) {
        this.host(callers);
        if (this.queueRoot === null || !this.flushDue)
            return true;
        if (hookReplyIsOut)
            return false;
        const flush = this.sendQueuedReports(this.queueRoot, callers);
        this.lastFlush = flush;
        return (await flush) === 'sent';
    }
    /** Sends what waits in the queue for this session, and nothing else. Does
     *  not wait for it when the last report got no answer in time: every model
     *  call would wait that long again. */
    async flushOwnSessionEvents(sessionId) {
        this.host([sessionId]);
        if (this.queueRoot === null || !this.flushDue)
            return;
        const own = [sessionId];
        const flush = this.sendQueuedReports(this.queueRoot, own, undefined, true);
        if (this.reportHung)
            flush.catch(() => { });
        else
            await finishedWithin(flush, SESSION_EVENT_TIMEOUT_MS);
    }
    /** Waits at most `timeoutMs` for a flush that still has a start of this
     *  session to send: its answer can name a handoff note. */
    async startAnswered(sessionId, timeoutMs) {
        const queued = this.sending.size > 0 && this.queuedReports();
        if (queued &&
            queued.some((b) => b.kind === 'start' && b.session_id === sessionId))
            await finishedWithin(this.lastFlush, timeoutMs);
    }
    /** This client's reports in the queue file; null when it can't be read. */
    queuedReports() {
        if (this.queueRoot === null)
            return [];
        const owned = (e) => this.ownsReport(e);
        // A damaged entry can be a reset: not known is not none.
        const raw = readSavedState(this.queueRoot)?.pending_events;
        if (raw !== undefined && !(Array.isArray(raw) && raw.every(isQueuedReport)))
            return null;
        const queued = readPendingSessionEvents(this.queueRoot, Date.now(), Number.POSITIVE_INFINITY, owned);
        return queued && queued.filter(owned).map((e) => e.body);
    }
    /** `timeoutMs` bounds the whole call, queued reports included; without it
     *  the request alone has the client's own timeout. `skipReports` leaves
     *  queued reports to the next call, for one whose answer they can't change.
     *  Aborting `controller` with a reason ends a request nobody needs; `hangs`
     *  stays as it is then. */
    async callTool(name, args, timeoutMs, skipReports = false, controller) {
        // The agent has its reply; what is lost now only costs a second copy.
        if (hookReplyIsOut)
            timeoutMs = Math.min(timeoutMs ?? HOOK_AFTER_REPLY_WAIT_MS, HOOK_AFTER_REPLY_WAIT_MS);
        const started = performance.now();
        // With no time left a queued report is not sent either: nothing would
        // wait for it, but it would keep a hook process alive.
        if (!skipReports && !(timeoutMs !== undefined && timeoutMs <= 0)) {
            const { session_id: session, agent_id: agent } = asRecord(args);
            await finishedWithin(this.flushWatchedSessionEvents(asString(session), asString(agent)), timeoutMs);
        }
        const left = timeoutMs === undefined
            ? undefined
            : timeoutMs - (performance.now() - started);
        if (left !== undefined && left <= 0) {
            this.hangs = true;
            throw mcpError('no_answer', new Error(`request timed out after ${timeoutMs}ms`));
        }
        const id = ++this.requestId;
        const response = await this.post(buildToolCallRequest(id, name, args), left, controller);
        // Compute tool text once; scan only error channel for advisory marker.
        const text = response.result === undefined || response.result === null
            ? ''
            : (() => {
                try {
                    return extractToolText(response.result);
                }
                catch {
                    return '';
                }
            })();
        if (response.error) {
            this.pendingDaemonAdvisory = extractDaemonMemoryAdvisory(typeof response.error.message === 'string' ? response.error.message : '');
            throw mcpError('tool_failed', new Error(`[${response.error.code ?? '?'}] ${response.error.message ?? 'tool call failed'}`));
        }
        if (response.result === undefined || response.result === null) {
            this.pendingDaemonAdvisory = null;
            throw mcpError('malformed', new Error(`${name} returned no result`));
        }
        if (response.result.isError) {
            this.pendingDaemonAdvisory = extractDaemonMemoryAdvisory(text);
            throw Object.assign(mcpError('tool_failed', new Error(`${name} failed: ${text}`)), { replyText: text });
        }
        this.pendingDaemonAdvisory = null;
        return text;
    }
    /** Send one lifecycle report as MCP tool call; never throws. */
    async postSessionEvent(body) {
        return this.postSessionEventOnce(body);
    }
    /** Sends the report `id`, or waits with whoever is sending it already. */
    sendOnce(id, body) {
        let sending = this.sending.get(id);
        if (!sending) {
            sending = this.postSessionEvent(body).finally(() => {
                this.sending.delete(id);
                this.reportHung = this.hangs;
            });
            this.sending.set(id, sending);
        }
        return sending;
    }
    /** True when the queue holds a report other than an end for this session or
     *  agent (for any, without a session), so the daemon may not have its reset
     *  yet, or when that is not known: the queue can't be read, or a report
     *  could not be put there. Sends the queue first, for at most `timeoutMs`. */
    async recallEpochUnsure(sessionId, agentId, timeoutMs) {
        const flushed = this.flushWatchedSessionEvents(sessionId, agentId);
        // What it did not send in time is still in the queue, also another
        // session's report, which says nothing about this one.
        await finishedWithin(flushed, timeoutMs);
        const names = (id) => !sessionId || id === sessionId || id === agentId;
        if ([...this.unsaved].some(names))
            return true;
        const resets = (b) => b.kind !== 'end' && names(b.session_id);
        for (const { body, answer } of this.waiting.values())
            if (!answer && resets(body))
                return true;
        const unsure = this.queuedReports()?.some(resets) ?? true;
        // Another process can have left it there.
        if (unsure && this.sending.size === 0)
            this.flushDue = true;
        return unsure;
    }
    /** The daemon's context epoch this process last saw for a session, if
     *  any. Unknown after a restart: the touch then sends no known_epoch and
     *  its reply gives the value (F0373). */
    knownContextEpoch(key) {
        return this.contextEpochs.get(key);
    }
    /** Adopts the daemon's epoch from a file-touch reply. */
    noteContextEpoch(key, epoch) {
        if (typeof epoch !== 'number' || !Number.isSafeInteger(epoch) || epoch < 0)
            return;
        this.contextEpochs.delete(key);
        this.contextEpochs.set(key, epoch);
        while (this.contextEpochs.size > FAILED_GIVE_BACKS_MAX_KEYS) {
            const oldest = this.contextEpochs.keys().next().value;
            if (oldest === undefined)
                break;
            this.contextEpochs.delete(oldest);
        }
    }
    /** One report, one request: a JSON-RPC `tools/call` with the body under
     *  `arguments.report`, posted to the endpoint every tool call uses. Not
     *  through callTool, which flushes pending reports first. One abort
     *  covers the headers and the body. */
    async postSessionEventOnce(body) {
        const controller = new AbortController();
        const timer = setTimeout(() => controller.abort(), SESSION_EVENT_TIMEOUT_MS);
        const id = ++this.requestId;
        try {
            let response;
            try {
                response = await fetch(this.endpoint, {
                    method: 'POST',
                    headers: buildHeaders(this.token),
                    body: JSON.stringify(buildToolCallRequest(id, SESSION_REPORT_TOOL, { report: body })),
                    signal: controller.signal
                });
                this.hangs = false;
            }
            catch {
                this.hangs = controller.signal.aborted;
                return { ok: false, status: 0 };
            }
            if (!response.ok)
                return { ok: false, status: response.status };
            let envelope;
            try {
                envelope = await response.json();
            }
            catch (err) {
                if (err instanceof SyntaxError)
                    return { ok: false, status: 200 };
                // Half an answer does not say that the daemon took the report.
                this.hangs = controller.signal.aborted;
                return { ok: false, status: 0 };
            }
            return decodeSessionReportReply(envelope, id);
        }
        finally {
            clearTimeout(timer);
        }
    }
    /** Sends a report after those queued before it. */
    async sendSessionEvent(rawBody, projectRoot, transcriptPath) {
        return this.queueSessionEvent(rawBody, projectRoot, transcriptPath)();
    }
    /** Puts a report into the queue file at once and returns what sends it. It
     *  leaves the file when the daemon answered it or it is too old, so a runner
     *  killed in between loses nothing (issue #767 / neurostrata-a6q2). */
    queueSessionEvent(rawBody, projectRoot, transcriptPath) {
        // Carry event time + stable identity for replay-vs-real-end detection.
        const body = {
            ...rawBody,
            occurred_at: rawBody.occurred_at || new Date().toISOString(),
            event_id: rawBody.event_id || randomUUID()
        };
        const { event_id: id, session_id: session } = body;
        // Another process can resume an ended session.
        if (body.kind === 'end')
            this.hosted.delete(session);
        else
            this.host([session]);
        const now = Date.now();
        const auth = sessionEventAuthBinding(this.endpoint, this.token);
        const save = (cap) => enqueuePendingSessionEvent(projectRoot, body, now, transcriptPath, auth, cap, !this.token) !== null;
        const owned = (e) => this.ownsReport(e);
        // Over the limit if need be: a failed send trims the queue.
        let saved = save(Number.POSITIVE_INFINITY);
        // One fresh try for a new report: no other call may follow an end. A burst
        // still pays for one failure.
        if (this.waiting.size === 0)
            this.retryOtherReports();
        this.waiting.set(id, { body });
        this.queueRoot = projectRoot;
        const current = () => bodyAtAge({ at: now, body }, Date.now());
        if (!saved && body.kind !== 'end' && current())
            this.unsaved.add(session);
        const keep = (result) => {
            // One that still waits here was not tried yet.
            const tried = (e) => owned(e) && !this.waiting.has(e.id);
            const { POSITIVE_INFINITY: all } = Number;
            const queued = readPendingSessionEvents(projectRoot, now, all, owned);
            // Another process can have trimmed it during the send.
            if (saved && queued?.every((e) => e.id !== id || !owned(e))) {
                saved = false;
                if (body.kind !== 'end')
                    this.unsaved.add(session);
            }
            if (!saved && (saved = save(all)))
                this.unsaved.delete(session);
            if (saved)
                trimPendingSessionEvents(projectRoot, id, tried);
            this.flushDue = true;
            // Compact clears stale pre-compaction handoffs even when it waits.
            rememberStartHandoffs(body, result);
            return result;
        };
        const done = (result) => {
            if (saved)
                dropPendingSessionEvent(projectRoot, id, Date.now(), owned);
            // An answered reset covers an older one that was never saved.
            if (body.kind !== 'end')
                this.unsaved.delete(session);
            return result;
        };
        return async () => {
            const flush = () => this.sendQueuedReports(projectRoot, reportSessions(body), saved ? id : undefined);
            let left = await flush();
            const answer = this.waiting.get(id)?.answer;
            this.waiting.delete(id);
            if (left === 'gone') {
                if (answer)
                    return answer;
                // Another process sent or trimmed it. A second send does no harm: the
                // daemon knows the event id, and only this answer brings the handoffs.
                saved = save(Number.POSITIVE_INFINITY);
                left = await flush();
            }
            if (left === 'own' || left === 'no_answer')
                return keep({ ok: false, status: 0 });
            // The flush above may have waited on slow answers: a report past the
            // window is dropped, not sent for the daemon to stamp at receipt.
            const aged = current();
            if (!aged) {
                warnExpiredReport(body);
                return done({ ok: false, status: 410 });
            }
            const result = await this.sendOnce(id, aged);
            if (!result.ok && sessionEventRetriable(result.status)) {
                if (this.hangs)
                    this.failedReports.set(id, { result, hung: true });
                return keep(result);
            }
            return (rememberStartHandoffs(body, result) ? done : keep)(result);
        };
    }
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
    async flushSessionEvents(projectRoot, ...callers) {
        this.host(callers);
        this.retryOtherReports();
        return (await this.sendQueuedReports(projectRoot, callers)) === 'sent';
    }
    /** Lets the next flush try failed reports again. A process that serves one
     *  hook needs it only for a call that the agent makes to NeuroStrata. */
    retryOtherReports() {
        this.failedReports.clear();
    }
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
    async sendQueuedReports(projectRoot, callers, newId, ownOnly = false) {
        const now = Date.now();
        const owned = (e) => this.ownsReport(e);
        const pending = readPendingSessionEvents(projectRoot, now, Number.POSITIVE_INFINITY, owned);
        const end = newId ? pending?.findIndex((e) => e.id === newId) : undefined;
        if (end === -1)
            return 'gone';
        const queued = (pending ?? []).slice(0, end).filter(owned);
        const own = new Set(callers);
        const isOwn = (e) => reportSessions(e.body).some((id) => own.has(id));
        // A replaced session can itself have replaced one.
        for (let size = -1; size !== own.size;) {
            size = own.size;
            for (const e of queued.filter(isOwn))
                for (const id of reportSessions(e.body))
                    own.add(id);
        }
        // Only the process that a session runs in, or a hook of it, can show its
        // handoff note, so a start that can still bring one waits for that. It does
        // not when it moves claims, or when a later report must not overtake it.
        const keepsNote = ({ at, body }, k) => !this.hosted.has(body.session_id) &&
            body.kind === 'start' &&
            !body.replaces &&
            !bodyAtAge({ at, body }, now)?.recall_only &&
            !queued
                .slice(k + 1)
                .some((later) => reportSessions(later.body).includes(body.session_id));
        const others = queued.filter((e, k) => !isOwn(e) && !keepsNote(e, k));
        const mine = queued.filter(isOwn);
        // An unread queue may still hold a reset. A start that waits needs no
        // further flush: `host` asks for one when its session comes.
        this.queueRoot = projectRoot;
        this.flushDue = pending === null || (ownOnly && others.length > 0);
        // Only reports queued under this client's authority go out with its
        // token (P2-11): a planted or missing-auth entry is never delivered by a
        // tokened client. Legacy no-auth entries are accepted only for no-token
        // clients (cannot bypass a real token binding).
        for (const e of ownOnly ? mine : [...mine, ...others]) {
            if (startsKept.has(e.id) && noteWaits(e.body.session_id)) {
                this.flushDue = true;
                return isOwn(e) ? 'own' : 'others';
            }
            const failed = this.failedReports.get(e.id);
            if (failed && (!isOwn(e) || (failed.hung && !newId))) {
                this.flushDue = true;
                if (isOwn(e))
                    return 'own';
                return failed.result.answered ? 'others' : 'no_answer';
            }
            if (!isOwn(e) &&
                [...this.failedReports.values()].some((f) => !f.result.answered)) {
                this.flushDue = true;
                return 'no_answer';
            }
            // The body is built first (its excerpt is read from the transcript,
            // which can stall), then the age is checked right before the send:
            // slow answers or a slow read may have carried the report past the
            // daemon's trust window.
            const whole = pendingBody(e);
            const at = Date.now();
            const body = bodyAtAge({ at: e.at, body: whole }, at);
            if (!body) {
                warnExpiredReport(e.body);
                dropPendingSessionEvent(projectRoot, e.id, at, owned);
                continue;
            }
            const result = await this.sendOnce(e.id, body);
            // A compact clears stale pre-compaction handoffs even when delivery is
            // deferred/retried; a later successful retry may store fresh handoffs.
            if (e.body.kind === 'compact')
                rememberStartHandoffs(e.body, result);
            if (!result.ok && sessionEventRetriable(result.status)) {
                this.flushDue = true;
                if (this.hangs || !isOwn(e))
                    this.failedReports.set(e.id, { result, hung: this.hangs });
                if (isOwn(e))
                    return 'own';
                return result.answered ? 'others' : 'no_answer';
            }
            if (e.body.kind !== 'compact' && !rememberStartHandoffs(e.body, result)) {
                this.flushDue = true;
                return isOwn(e) ? 'own' : 'others';
            }
            const waits = this.waiting.get(e.id);
            if (waits)
                waits.answer = result;
            dropPendingSessionEvent(projectRoot, e.id, now, owned);
        }
        return 'sent';
    }
    /** Bind the folder whose pending reports go out before the next call. */
    watchPendingSessionEvents(projectRoot) {
        this.queueRoot = projectRoot;
        this.flushDue = true;
    }
    async listToolNames(timeoutMs) {
        const id = ++this.requestId;
        const response = await this.post(buildToolsListRequest(id), timeoutMs);
        if (response.error)
            throw mcpError('tool_failed', new Error(`[${response.error.code ?? '?'}] ${response.error.message ?? 'tools/list failed'}`));
        return extractToolNames(response.result);
    }
    async post(body, timeoutMs = this.timeoutMs, controller = new AbortController()) {
        const effectiveTimeoutMs = wsEffectiveTimeoutMs(timeoutMs, this.timeoutMs);
        const timer = setTimeout(() => controller.abort(), effectiveTimeoutMs);
        try {
            const response = await fetch(this.endpoint, {
                method: 'POST',
                headers: buildHeaders(this.token),
                body: JSON.stringify(body),
                signal: controller.signal
            });
            this.hangs = false;
            if (!response.ok)
                throw mcpError(response.status === 401 || response.status === 403
                    ? 'refused'
                    : 'no_answer', new Error(`HTTP ${response.status} ${response.statusText}`));
            return (await response.json());
        }
        catch (err) {
            if (err instanceof Error && err.name === 'AbortError') {
                this.hangs = true;
                throw mcpError('no_answer', new Error(`request timed out after ${effectiveTimeoutMs}ms`));
            }
            if (err instanceof Error && mcpErrorKind(err) === undefined)
                throw mcpError(err instanceof SyntaxError ? 'malformed' : 'no_answer', err);
            throw err;
        }
        finally {
            clearTimeout(timer);
        }
    }
}
export function parseGuardValidate(text) {
    const start = text.indexOf('{');
    const end = text.lastIndexOf('}');
    if (start === -1 || end <= start)
        throw new Error(`guard_validate returned no JSON body: ${text.slice(0, 200)}`);
    let body;
    try {
        body = JSON.parse(text.slice(start, end + 1));
    }
    catch (err) {
        throw new Error(`guard_validate returned an unreadable body: ${String(err)}`);
    }
    const verdict = asRecord(body.verdict);
    const bucket = asString(verdict.bucket) ?? 'Unknown';
    const reasons = Array.isArray(verdict.reasons)
        ? verdict.reasons.map((r) => String(r))
        : [];
    const constraints = Array.isArray(verdict.constraints)
        ? verdict.constraints.map((c) => String(c))
        : [];
    const notes = Array.isArray(verdict.notes)
        ? verdict.notes.map((n) => String(n))
        : [];
    const rule_ids = Array.isArray(body.rule_ids_triggered)
        ? body.rule_ids_triggered.map((id) => String(id))
        : [];
    const rejecting = bucket === 'DeterministicReject' || bucket === 'SandboxReject';
    return {
        verdict: rejecting ? 'reject' : 'pass',
        bucket,
        reasons,
        constraints,
        notes,
        rule_ids
    };
}
function initialStatus() {
    return {
        state: 'uninitialized',
        endpoint: DEFAULT_ENDPOINT,
        namespace: 'NeuroStrata',
        authenticated: false,
        missingTools: [],
        updatedAt: new Date(0).toISOString()
    };
}
let status = initialStatus();
export function adapterStatus() {
    return { ...status, missingTools: [...status.missingTools] };
}
function setStatus(patch) {
    status = { ...status, ...patch, updatedAt: new Date().toISOString() };
}
export const MARKERS = [
    ['todo:', 'todo:'],
    ['fixme:', 'fixme:'],
    ['follow-up:', 'follow-up:'],
    ['followup:', 'followup:'],
    ['next step:', 'next step:'],
    ['action item:', 'action item:'],
    ['remaining work:', 'remaining work:'],
    ['we should also ', 'we should also'],
    ['later we need to ', 'later we need to'],
    ['need to follow up ', 'need to follow up'],
    ['still need to ', 'still need to'],
    ['must also fix ', 'must also fix'],
    ['filed follow-up ', 'filed follow-up'],
    ['defer ', 'defer'],
    ['deferred ', 'deferred']
];
export const NEGATION_PREFIXES = ['never ', 'do not ', "don't ", 'do not, '];
export function detectTaskIntentsLocal(text) {
    const lower = text.toLowerCase();
    const out = [];
    const seen = new Set();
    for (const [matchStr, canonical] of MARKERS) {
        const idx = lower.indexOf(matchStr);
        if (idx === -1)
            continue;
        if (seen.has(canonical))
            continue;
        const clauseStart = text.slice(0, idx).lastIndexOf('\n') + 1;
        let start = clauseStart;
        const sentPos = text.slice(0, idx).lastIndexOf('. ');
        if (sentPos !== -1 && sentPos + 2 > start)
            start = sentPos + 2;
        const clausePrefix = text.slice(start, idx).trimStart().toLowerCase();
        if (NEGATION_PREFIXES.some((p) => clausePrefix.startsWith(p)))
            continue;
        const rest = text.slice(idx);
        const end = Math.min(rest.indexOf('\n') === -1 ? rest.length : rest.indexOf('\n'), 160);
        let excerpt = rest.slice(0, end).trimEnd();
        if (excerpt.length > 160)
            excerpt = excerpt.slice(0, 160);
        seen.add(canonical);
        out.push({ marker: canonical, excerpt });
    }
    return out;
}
/**
 * Extract task-obligation candidates from a turn's content. Detects local
 * task-intent markers (TODO:, FIXME:, follow-up:, ...) via
 * `detectTaskIntentsLocal` and attaches a provenance span
 * (turn_id, role, source_tool, channel, evidence_quote, quote, char_range,
 * confidence) to each. Pure: no daemon interaction. Rule candidates are
 * never produced here (rule candidates never auto-promote).
 */
export function extractTurnCandidates(turn) {
    const { content, role, turn_id, source_tool, channel, parent_task_id } = turn;
    const signals = detectTaskIntentsLocal(content);
    const out = [];
    for (const signal of signals) {
        // Guard: never indexOf an empty excerpt.
        if (signal.excerpt.length === 0)
            continue;
        // `signal.marker` is the lowercase canonical form; `signal.excerpt` is the
        // verbatim content substring, so index off the excerpt to land the span at
        // the actual (case-varying) marker text in `content`.
        const idx = content.indexOf(signal.excerpt);
        const start = idx === -1 ? 0 : idx;
        const end = Math.min(content.length, start + signal.excerpt.length);
        out.push({
            kind: 'task_obligation',
            title: signal.excerpt,
            confidence: 0.9,
            auto_commit: false,
            provenance: {
                turn_id,
                role,
                source_tool,
                channel,
                evidence_quote: signal.excerpt,
                quote: signal.excerpt,
                char_range: [start, end],
                parent_task_id,
                confidence: 0.9
            }
        });
    }
    // Decision / fact markers: explicit DECISION:/FACT:/Architectural decision:/
    // We decided to: claims emitted as memory_candidate candidates with
    // ProvenanceSpan so the intake Lock 2 gate can see them.
    const DF_MARKERS = /\b(?:DECISION|FACT|Architectural decision|We decided to)\s*:\s*([^\n.]{8,200})/gi;
    for (const m of content.matchAll(DF_MARKERS)) {
        const marker = m[0].split(':')[0].trim();
        const category = /^(?:DECISION|Architectural decision|We decided to)$/i.test(marker)
            ? 'decision'
            : 'fact';
        const excerpt = m[1];
        const start = m.index + m[0].indexOf(excerpt);
        const end = start + excerpt.length;
        out.push({
            kind: 'memory_candidate',
            category,
            title: excerpt,
            confidence: 0.9,
            auto_commit: role === 'user' || role === 'checker',
            provenance: {
                turn_id,
                role,
                source_tool,
                channel,
                evidence_quote: excerpt,
                quote: excerpt,
                char_range: [start, end],
                parent_task_id,
                confidence: 0.9
            }
        });
    }
    return out;
}
/**
 * Post turn candidates fail-soft to the intake ledger via
 * `neurostrata_task_candidates` (`action: "record"`). Never throws: a missing
 * MCP client or a daemon error is swallowed so a turn is never blocked by
 * intake-ledger submission.
 */
export async function postTurnCandidates(candidates, namespace) {
    if (!mcpClient || candidates.length === 0)
        return;
    for (const cand of candidates) {
        try {
            await mcpClient.callTool('neurostrata_task_candidates', {
                namespace,
                action: 'record',
                kind: cand.kind,
                category: cand.category,
                confidence: cand.confidence,
                title: cand.title,
                description: cand.description,
                auto_commit: cand.auto_commit,
                task_id: cand.provenance?.parent_task_id ?? activeTaskId,
                provenance: cand.provenance
            });
        }
        catch {
            // fail-soft: intake-ledger submission never blocks a turn
        }
    }
}
/**
 * Extract de-duplicated conceptual bridges from `memories_for_file` hits.
 * Each hit may carry a `conceptual_bridges` array (source -> via -> target
 * 2-hop cross-domain paths). Bridges are de-duplicated by `path`.
 */
export function extractConceptualBridges(hits) {
    const out = [];
    const seen = new Set();
    for (const hit of hits) {
        if (typeof hit !== 'object' || hit === null)
            continue;
        const rec = hit;
        const cbs = rec.conceptual_bridges;
        if (!Array.isArray(cbs))
            continue;
        for (const cb of cbs) {
            if (typeof cb !== 'object' || cb === null)
                continue;
            const b = cb;
            const path = asString(b.path);
            if (!path || seen.has(path))
                continue;
            seen.add(path);
            out.push({
                source_id: asString(b.source_id),
                via_id: asString(b.via_id),
                target_id: asString(b.target_id),
                target_domain: asString(b.target_domain),
                target_type: asString(b.target_type),
                target_summary: asString(b.target_summary),
                path
            });
        }
    }
    return out;
}
/**
 * Persist conceptual bridges into `.NeuroStrata/active_session.json` under
 * the `conceptual_bridges` key, merging with any existing fields so the
 * `sessionContextHandler` can inject them as `[NeuroStrata Conceptual Bridges]`.
 */
export function persistConceptualBridges(projectRoot, bridges, home = homedir()) {
    const root = resolve(projectRoot);
    // `~/.NeuroStrata` belongs to SynapticMesh, not to a project: never write
    // session state into the home folder or a markerless descendant of it.
    if (isHomeWithoutGit(root, home))
        return;
    try {
        if (lstatSync(root).isSymbolicLink() || !lstatSync(root).isDirectory())
            return;
    }
    catch {
        return;
    }
    const nsDir = join(root, '.NeuroStrata');
    const sessionPath = join(nsDir, 'active_session.json');
    let nsDirExists = false;
    try {
        const st = lstatSync(nsDir);
        if (st.isSymbolicLink() || !st.isDirectory())
            return;
        nsDirExists = true;
    }
    catch (err) {
        if (err?.code !== 'ENOENT')
            return;
    }
    if (nsDirExists) {
        if (!safeProjectStateDir(root, nsDir, sessionPath))
            return;
    }
    else {
        // The folder is created only after the home and link checks above, and
        // then re-verified as a real `.NeuroStrata` inside the project.
        try {
            mkdirSync(nsDir);
        }
        catch (err) {
            if (err?.code !== 'EEXIST')
                return;
        }
        if (!safeProjectStateDir(root, nsDir, sessionPath))
            return;
    }
    mutateSessionFileLocked(root, sessionPath, (current) => {
        // An unparsable file never reaches here: the mutation reads it under the
        // lock and bails instead of replacing it with `{}`.
        const active = current ?? {};
        const existing = Array.isArray(active.conceptual_bridges)
            ? active.conceptual_bridges
            : [];
        const byId = new Map();
        let seq = 0;
        const keyOf = (b) => b.target_id ?? b.source_id ?? b.via_id ?? `bridge:${seq++}`;
        for (const b of existing)
            byId.set(keyOf(b), b);
        for (const b of bridges)
            byId.set(keyOf(b), b); // newer wins on dup id
        active.conceptual_bridges = Array.from(byId.values()).slice(0, 4);
        return active;
    });
}
// ──────────────────────────────────────────────────────────────────────
// Generational context-graph working set
// ──────────────────────────────────────────────────────────────────────
export const WORKING_SET_MAX_FRAME_BYTES = 4096;
/** Startup capability negotiation is a probe, not a request: session start
 *  must not wait out the full daemon request timeout on a cold daemon. */
export const STARTUP_CAPABILITY_TIMEOUT_MS = 750;
export const WORKING_SET_MAX_IDLE_TURNS = 3;
export const WORKING_SET_STUB_MAX_BYTES = 192;
export const WORKING_SET_MAX_ROOTS = 32;
export const WORKING_SET_MAX_YOUNG_GEN = 64;
export const WORKING_SET_MAX_STUBS = 128;
export const WORKING_SET_MAX_TOOL_STUBS = 128;
export const WORKING_SET_MAX_TOOL_DIGESTS = 128;
export const WORKING_SET_MAX_EVENT_IDS = 128;
export const WORKING_SET_MAX_INJECTION_KEYS = 128;
export const WORKING_SET_MAX_ACTIVE_SESSION_BYTES = 1048576;
/** Child sessions (OpenCode subagents) kept in their own slot of the shared
 *  file; the oldest entry is dropped first. */
export const WORKING_SET_MAX_CHILD_SESSIONS = 64;
/** The child slots' share of the session file, so they cannot push it past
 *  WORKING_SET_MAX_ACTIVE_SESSION_BYTES and wedge every later read. */
const WORKING_SET_MAX_CHILD_BYTES = 512 * 1024;
/** @deprecated Whole read results are never shortened; retained for compatibility. */
export const TOOL_GC_INLINE_THRESHOLD_BYTES = 3072;
/** @deprecated Whole read results are never shortened; retained for compatibility. */
export const TOOL_GC_HEAD_BYTES = 512;
/** @deprecated Whole read results are never shortened; retained for compatibility. */
export const TOOL_GC_TAIL_BYTES = 512;
export const TOOL_GC_STUB_MAX_BYTES = 512;
export const WORKING_SET_SUMMARY_MAX_BYTES = 512;
/** The `ids:` manifest of a Golden Rules Not Shown line is one joined list, not
 *  one summary. It starts at the same 512-byte size as
 *  WORKING_SET_SUMMARY_MAX_BYTES but is a separate budget: changing the cap on
 *  a working-set line must not silently resize the id manifest (or the
 *  reverse). */
export const GOLDEN_RULES_NOT_SHOWN_IDS_MAX_BYTES = 512;
export const WORKING_SET_FRAME_OPEN = '[NeuroStrata Active Context]';
export const WORKING_SET_FRAME_CLOSE = '[NeuroStrata End Active Context]';
const WORKING_SET_HEADING = '[NeuroStrata Working Set]\n';
export const WORKING_SET_MAX_EDGES = 128;
export const WORKING_SET_STRIDE_MESSAGES = 8;
export const WORKING_SET_HOT_TAIL_MESSAGES = 12;
export const WORKING_SET_TIER0_OPEN = '[NeuroStrata Golden Rules — IMMORTAL PREFIX]';
export const WORKING_SET_TIER0_CLOSE = '[NeuroStrata End Immortal Prefix]';
export const WORKING_SET_STRIDE_MARKER = '[NeuroStrata Quantized History Stride ';
const U32_MAX = 0xffffffff;
const HEX64 = /^[0-9a-f]{64}$/;
const HEX12 = /^[0-9a-f]{12}$/;
const CONTROL_CHARS = /[\u0000-\u001f\u007f-\u009f]/u;
const NODE_KINDS = new Set([
    'task_header',
    'file',
    'symbol',
    'memory',
    'ast_summary',
    'conceptual_bridge',
    'recall_text'
]);
const EXPAND_TOOLS = new Set([
    'neurostrata_get_memory',
    'neurostrata_memories_for_file',
    'neurostrata_related',
    'neurostrata_get_snapshot'
]);
const IMMORTAL_KINDS = new Set(['task_header']);
const PINNED_KINDS = new Set(['file', 'symbol']);
const YOUNG_KINDS = new Set([
    'memory',
    'ast_summary',
    'conceptual_bridge'
]);
const STATE_KEYS = [
    'version',
    'project_id',
    'namespace',
    'session_id',
    'epoch',
    'turn_seq',
    'rule_window_seq',
    'active_turn_id',
    'recent_event_ids',
    'max_frame_bytes',
    'max_idle_turns',
    'used_frame_bytes',
    'frame_fingerprint',
    'last_injected_fingerprint',
    'last_delivered_fingerprint',
    'roots',
    'young_gen',
    'evicted_stubs',
    'edges',
    'tool_output_stubs',
    'tool_output_digests'
];
const EDGE_KINDS = new Set([
    'GOVERNS',
    'DEPENDS_ON',
    'CALLS',
    'IMPORTS',
    'CONCEPTUAL_BRIDGE',
    'EXTRACTED_FROM'
]);
const EDGE_KEYS = ['from', 'to', 'kind', 'weight_bps', 'last_touched_turn'];
const ONE_HOP_EDGE_KINDS = new Set([
    'GOVERNS',
    'EXTRACTED_FROM',
    'CONCEPTUAL_BRIDGE'
]);
const STRUCTURAL_EDGE_KINDS = new Set([
    'CALLS',
    'IMPORTS',
    'DEPENDS_ON'
]);
const NODE_REQUIRED = [
    'id',
    'kind',
    'label',
    'summary',
    'governing_ids',
    'byte_cost',
    'last_touched_turn',
    'expand_tool'
];
const NODE_OPTIONAL = ['path', 'symbol', 'memory_type'];
const STUB_REQUIRED = [
    'id',
    'kind',
    'pointer',
    'byte_cost',
    'last_touched_turn',
    'governing_ids'
];
const STUB_OPTIONAL = ['path', 'memory_type', 'sha256'];
const TOOL_STUB_KEYS = [
    'id',
    'tool_name',
    'rel_path',
    'sha256',
    'bytes',
    'epoch',
    'last_touched_turn',
    'governing_ids',
    'pointer',
    'byte_cost'
];
const TOOL_DIGEST_KEYS = [
    'id',
    'project_id',
    'path_key',
    'tool_name',
    'sha256',
    'bytes',
    'epoch',
    'last_touched_turn',
    'read_count'
];
function wsRecord(value) {
    return typeof value === 'object' && value !== null && !Array.isArray(value)
        ? value
        : null;
}
function wsExactKeys(value, required, optional = []) {
    const allowed = new Set([...required, ...optional]);
    return (required.every((key) => Object.hasOwn(value, key)) &&
        Object.keys(value).every((key) => allowed.has(key)));
}
function wsU32(value) {
    return (Number.isSafeInteger(value) &&
        value >= 0 &&
        value <= U32_MAX);
}
function wsText(value, maxBytes, singleLine = false) {
    return (typeof value === 'string' &&
        Buffer.byteLength(value) <= maxBytes &&
        !CONTROL_CHARS.test(value) &&
        (!singleLine || !/[\r\n]/u.test(value)));
}
function wsNormalizedText(text) {
    return text.replace(/\r\n/g, '\n');
}
function wsEscapePointerToken(value) {
    return value.replace(/[% ,|\[\]\r\n]/gu, (char) => `%${Buffer.from(char).toString('hex').toUpperCase()}`);
}
function wsEscapeFrameToken(value) {
    // J-9: line breaks are escaped too. A frame line is one line: a stored note
    // carrying "\n[NeuroStrata ...]" must not be able to forge a new frame line.
    return value.replace(/[%\[\]\r\n]/gu, (char) => `%${Buffer.from(char).toString('hex').toUpperCase()}`);
}
function wsTruncateUtf8(text, maxBytes) {
    if (maxBytes <= 0)
        return '';
    let used = 0;
    let out = '';
    for (const char of text) {
        const size = Buffer.byteLength(char);
        if (used + size > maxBytes)
            break;
        out += char;
        used += size;
    }
    return out;
}
function wsSha(text) {
    return createHash('sha256').update(text, 'utf8').digest('hex');
}
function wsCanonicalProjectRoot(projectRoot) {
    try {
        const real = realpathSync.native(projectRoot);
        const normalized = real.replace(/\\/g, '/');
        return normalized.length > 1 ? normalized.replace(/\/+$/u, '') : normalized;
    }
    catch {
        return null;
    }
}
/**
 * The working set's project id: SHA-256 of the real root written with `/`
 * and trailing slashes removed -- except a lone `/`, which is already the
 * whole root (a drive root `C:\` hashes as `C:`).
 */
function wsProjectId(projectRoot) {
    const canonical = wsCanonicalProjectRoot(projectRoot);
    return canonical === null ? null : wsSha(canonical);
}
/** Internal seams for the working-set tests in `test.mjs`. */
export const __workingSetTest = {
    projectId(projectRoot) {
        return wsProjectId(projectRoot);
    },
    truncateEscapedToken(text, maxBytes) {
        return wsTruncateEscapedToken(text, maxBytes);
    }
};
function wsScope(value) {
    const rec = wsRecord(value);
    if (!rec)
        return null;
    const projectRoot = wsCanonicalProjectRoot(value.projectRoot);
    const projectId = wsProjectId(value.projectRoot);
    if (projectRoot === null ||
        projectId === null ||
        value.projectId !== projectId)
        return null;
    if (!wsText(value.namespace, 128) || !wsText(value.sessionId, 256))
        return null;
    if (!value.sessionId.trim())
        return null;
    if (!wsU32(value.epoch))
        return null;
    return {
        projectRoot,
        projectId,
        namespace: value.namespace,
        sessionId: value.sessionId,
        epoch: value.epoch
    };
}
function wsEmptyFingerprint() {
    return '0'.repeat(64);
}
/** Never let a stale snapshot's never-delivered sentinel erase a mark another
 *  writer already delivered: the file's mark is the newer one (F0523/F0586).
 *  A non-empty incoming mark always wins -- it names the current frame. */
function wsKeepDeliveredMark(incoming, held, empty = wsEmptyFingerprint()) {
    const existing = held ?? empty;
    return incoming === empty && existing !== empty ? existing : incoming;
}
function wsMergeDeliveredMarks(next, held) {
    return {
        ...next,
        last_injected_fingerprint: wsKeepDeliveredMark(next.last_injected_fingerprint, held.last_injected_fingerprint),
        // `last_delivered_fingerprint` uses '' as its never-delivered sentinel
        // (not the 64-zero frame fingerprint).
        last_delivered_fingerprint: wsKeepDeliveredMark(next.last_delivered_fingerprint, held.last_delivered_fingerprint, '')
    };
}
function wsBlankState(scope) {
    return {
        version: 1,
        project_id: scope.projectId,
        namespace: scope.namespace,
        session_id: scope.sessionId,
        epoch: scope.epoch,
        turn_seq: 0,
        rule_window_seq: 0,
        active_turn_id: null,
        recent_event_ids: [],
        max_frame_bytes: WORKING_SET_MAX_FRAME_BYTES,
        max_idle_turns: WORKING_SET_MAX_IDLE_TURNS,
        used_frame_bytes: 0,
        frame_fingerprint: wsEmptyFingerprint(),
        last_injected_fingerprint: wsEmptyFingerprint(),
        last_delivered_fingerprint: '',
        roots: [],
        young_gen: [],
        evicted_stubs: [],
        edges: [],
        tool_output_stubs: [],
        tool_output_digests: []
    };
}
function wsFallbackScope(value) {
    return {
        projectRoot: resolve(value.projectRoot || process.cwd()),
        projectId: HEX64.test(value.projectId) ? value.projectId : '0'.repeat(64),
        namespace: wsText(value.namespace, 128) ? value.namespace : 'NeuroStrata',
        sessionId: wsText(value.sessionId, 256)
            ? value.sessionId
            : '__no_session__',
        epoch: wsU32(value.epoch) ? value.epoch : 0
    };
}
const CHILD_WORKING_SETS_KEY = 'child_working_sets';
/** The child map of a session file, as a plain object (never an array). */
function wsChildWorkingSets(parent) {
    return wsRecord(parent[CHILD_WORKING_SETS_KEY]) ?? {};
}
function wsChildWorkingSetRaw(parent, sessionId) {
    const map = wsRecord(parent[CHILD_WORKING_SETS_KEY]);
    return map !== null && Object.hasOwn(map, sessionId)
        ? map[sessionId]
        : undefined;
}
/** Store a child's state newest-last, dropping the oldest entries beyond the
 *  count and byte budgets. */
function wsSetChildWorkingSet(parent, sessionId, state) {
    const map = { ...wsChildWorkingSets(parent) };
    delete map[sessionId];
    map[sessionId] = state;
    const keys = Object.keys(map);
    while (keys.length > WORKING_SET_MAX_CHILD_SESSIONS ||
        (keys.length > 1 &&
            Buffer.byteLength(JSON.stringify(map)) > WORKING_SET_MAX_CHILD_BYTES))
        delete map[keys.shift()];
    parent[CHILD_WORKING_SETS_KEY] = map;
}
function wsNodeTier(node, collection) {
    if (collection === 'roots')
        return IMMORTAL_KINDS.has(node.kind) ? 'Immortal' : 'PinnedRoot';
    return 'YoungGen';
}
function wsCanonicalNodeLine(node, collection) {
    const prefix = collection === 'roots' ? 'Root' : 'Young';
    return `[${prefix}] ${wsEscapeFrameToken(node.id)} | ${wsEscapeFrameToken(node.summary)} | expand:${wsEscapeFrameToken(node.expand_tool)}\n`;
}
function wsTierRank(tier) {
    return tier === 'Immortal'
        ? 0
        : tier === 'PinnedRoot'
            ? 1
            : tier === 'YoungGen'
                ? 2
                : 3;
}
function wsNodeCompare(a, b, aTier, bTier) {
    return (wsTierRank(aTier) - wsTierRank(bTier) ||
        b.last_touched_turn - a.last_touched_turn ||
        b.byte_cost - a.byte_cost ||
        (a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
}
function wsStubCompare(a, b) {
    return (b.last_touched_turn - a.last_touched_turn ||
        b.byte_cost - a.byte_cost ||
        (a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
}
function wsToolCompare(a, b) {
    return ((a.path_key ?? a.rel_path ?? '').localeCompare(b.path_key ?? b.rel_path ?? '') ||
        a.tool_name.localeCompare(b.tool_name) ||
        a.sha256.localeCompare(b.sha256) ||
        a.id.localeCompare(b.id));
}
function wsVisibleIds(value) {
    if (!Array.isArray(value) || value.length > 8)
        return null;
    const ids = value.map((id) => (typeof id === 'string' ? id.trim() : ''));
    if (ids.some((id) => !wsText(id, 256)))
        return null;
    const sorted = [...new Set(ids)].sort();
    return sorted.length === value.length &&
        sorted.every((id, i) => id === value[i])
        ? sorted
        : null;
}
function wsRelPath(value) {
    return (wsText(value, 512) &&
        !value.startsWith('/') &&
        !value.includes('\\') &&
        !/^[A-Za-z]:/u.test(value) &&
        value
            .split('/')
            .every((part) => part !== '' && part !== '.' && part !== '..'));
}
function wsValidateNode(value, collection) {
    const rec = wsRecord(value);
    if (!rec || !wsExactKeys(rec, NODE_REQUIRED, NODE_OPTIONAL))
        return null;
    if (!wsText(rec.id, 1024) || !NODE_KINDS.has(rec.kind))
        return null;
    if (!wsText(rec.label, 128, true) ||
        !wsText(rec.summary, WORKING_SET_SUMMARY_MAX_BYTES, true))
        return null;
    const governing_ids = wsVisibleIds(rec.governing_ids);
    if (governing_ids === null ||
        !wsU32(rec.byte_cost) ||
        rec.byte_cost < 1 ||
        !wsU32(rec.last_touched_turn))
        return null;
    if (typeof rec.expand_tool !== 'string' || !EXPAND_TOOLS.has(rec.expand_tool))
        return null;
    if (Object.hasOwn(rec, 'path') && !wsRelPath(rec.path))
        return null;
    if (Object.hasOwn(rec, 'symbol') && !wsText(rec.symbol, 256, true))
        return null;
    if (Object.hasOwn(rec, 'memory_type') && !wsText(rec.memory_type, 64, true))
        return null;
    const kind = rec.kind;
    if (collection === 'roots' &&
        !IMMORTAL_KINDS.has(kind) &&
        !PINNED_KINDS.has(kind))
        return null;
    if (collection === 'young_gen' && !YOUNG_KINDS.has(kind))
        return null;
    const node = {
        id: rec.id,
        kind,
        label: rec.label,
        summary: rec.summary,
        governing_ids,
        byte_cost: rec.byte_cost,
        last_touched_turn: rec.last_touched_turn,
        expand_tool: rec.expand_tool,
        ...(Object.hasOwn(rec, 'path') ? { path: rec.path } : {}),
        ...(Object.hasOwn(rec, 'symbol') ? { symbol: rec.symbol } : {}),
        ...(Object.hasOwn(rec, 'memory_type')
            ? { memory_type: rec.memory_type }
            : {})
    };
    if (node.byte_cost !== Buffer.byteLength(wsCanonicalNodeLine(node, collection)))
        return null;
    return node;
}
function wsValidateStub(value) {
    const rec = wsRecord(value);
    if (!rec || !wsExactKeys(rec, STUB_REQUIRED, STUB_OPTIONAL))
        return null;
    if (!wsText(rec.id, 1024) || !NODE_KINDS.has(rec.kind))
        return null;
    if (!wsText(rec.pointer, WORKING_SET_STUB_MAX_BYTES, true) ||
        !wsU32(rec.byte_cost) ||
        !wsU32(rec.last_touched_turn))
        return null;
    const governing_ids = wsVisibleIds(rec.governing_ids);
    if (governing_ids === null ||
        rec.byte_cost !== Buffer.byteLength(`${rec.pointer}\n`))
        return null;
    if (Object.hasOwn(rec, 'path') && !wsRelPath(rec.path))
        return null;
    if (Object.hasOwn(rec, 'memory_type') && !wsText(rec.memory_type, 64, true))
        return null;
    if (Object.hasOwn(rec, 'sha256') && !HEX12.test(rec.sha256))
        return null;
    const kind = rec.kind;
    if ((kind === 'file' || kind === 'symbol') &&
        !HEX12.test(rec.sha256))
        return null;
    return {
        id: rec.id,
        kind,
        pointer: rec.pointer,
        byte_cost: rec.byte_cost,
        last_touched_turn: rec.last_touched_turn,
        governing_ids,
        ...(Object.hasOwn(rec, 'path') ? { path: rec.path } : {}),
        ...(Object.hasOwn(rec, 'memory_type')
            ? { memory_type: rec.memory_type }
            : {}),
        ...(Object.hasOwn(rec, 'sha256') ? { sha256: rec.sha256 } : {})
    };
}
function wsNormalizeToolName(value) {
    const tool = value.trim().toLowerCase();
    return /^[a-z][a-z0-9_]*$/u.test(tool) ? tool : null;
}
function wsValidateToolStub(value) {
    const rec = wsRecord(value);
    if (!rec || !wsExactKeys(rec, TOOL_STUB_KEYS))
        return null;
    if (typeof rec.id !== 'string' || !/^tool:[0-9a-f]{64}$/u.test(rec.id))
        return null;
    if (wsNormalizeToolName(rec.tool_name) !== rec.tool_name)
        return null;
    if (!wsRelPath(rec.rel_path) && rec.rel_path !== '-')
        return null;
    if (!HEX12.test(rec.sha256) ||
        !wsU32(rec.bytes) ||
        !wsU32(rec.epoch) ||
        !wsU32(rec.last_touched_turn))
        return null;
    const governing_ids = wsVisibleIds(rec.governing_ids);
    if (governing_ids === null ||
        !wsText(rec.pointer, TOOL_GC_STUB_MAX_BYTES, true) ||
        !wsU32(rec.byte_cost))
        return null;
    if (rec.byte_cost !== Buffer.byteLength(`${rec.pointer}\n`))
        return null;
    return rec;
}
function wsValidateDigest(value) {
    const rec = wsRecord(value);
    if (!rec || !wsExactKeys(rec, TOOL_DIGEST_KEYS))
        return null;
    if (typeof rec.id !== 'string' || !/^tool:[0-9a-f]{64}$/u.test(rec.id))
        return null;
    if (!HEX64.test(rec.project_id))
        return null;
    if (!wsRelPath(rec.path_key) && rec.path_key !== '-')
        return null;
    if (wsNormalizeToolName(rec.tool_name) !== rec.tool_name)
        return null;
    if (!HEX12.test(rec.sha256) ||
        !wsU32(rec.bytes) ||
        !wsU32(rec.epoch) ||
        !wsU32(rec.last_touched_turn))
        return null;
    if (!wsU32(rec.read_count) || rec.read_count < 1)
        return null;
    return rec;
}
function wsCanonicalNodeId(value) {
    return (wsText(value, 1024) &&
        /^(?:task|rule|file|symbol|mem|bridge|text|ast):/u.test(value));
}
function wsValidateEdge(value) {
    const rec = wsRecord(value);
    if (!rec || !wsExactKeys(rec, EDGE_KEYS))
        return null;
    if (!wsCanonicalNodeId(rec.from) ||
        !wsCanonicalNodeId(rec.to) ||
        !EDGE_KINDS.has(rec.kind) ||
        !wsU32(rec.weight_bps) ||
        rec.weight_bps > 10000 ||
        !wsU32(rec.last_touched_turn))
        return null;
    return {
        from: rec.from,
        to: rec.to,
        kind: rec.kind,
        weight_bps: rec.weight_bps,
        last_touched_turn: rec.last_touched_turn
    };
}
function wsEdgeCompare(a, b) {
    return (b.last_touched_turn - a.last_touched_turn ||
        b.weight_bps - a.weight_bps ||
        (a.from < b.from ? -1 : a.from > b.from ? 1 : 0) ||
        (a.kind < b.kind ? -1 : a.kind > b.kind ? 1 : 0) ||
        (a.to < b.to ? -1 : a.to > b.to ? 1 : 0));
}
function wsEdgeKey(edge) {
    return `${edge.from}\u0000${edge.kind}\u0000${edge.to}`;
}
function wsSameOrder(values, sorted, compare) {
    if (values.length !== sorted.length)
        return false;
    for (let i = 0; i < values.length; i++)
        if (compare(values[i], sorted[i]) !== 0)
            return false;
    return true;
}
/** A copy of a saved record without what older plugins kept about Golden
 *  Rules: delivery marks, rule nodes and the edges of those nodes. An older
 *  plugin running beside this one can write them again, so every read drops
 *  them, whatever they hold. */
function wsWithoutStoredRules(saved) {
    const rec = { ...saved };
    delete rec.golden_injected_fingerprint;
    delete rec.golden_injected_mac;
    const ruleIds = new Set();
    for (const list of ['roots', 'evicted_stubs']) {
        const nodes = rec[list];
        if (!Array.isArray(nodes))
            continue;
        rec[list] = nodes.filter((value) => {
            const node = wsRecord(value);
            if (node?.kind !== 'golden_rule')
                return true;
            ruleIds.add(node.id);
            return false;
        });
    }
    if (ruleIds.size > 0 && Array.isArray(rec.edges))
        rec.edges = rec.edges.filter((value) => {
            const edge = wsRecord(value);
            return !ruleIds.has(edge?.from) && !ruleIds.has(edge?.to);
        });
    return rec;
}
function wsValidateState(value, scope) {
    const saved = wsRecord(value);
    const rec = saved && wsWithoutStoredRules(saved);
    if (!rec ||
        !wsExactKeys(rec, STATE_KEYS.filter((key) => key !== 'edges' &&
            key !== 'rule_window_seq' &&
            key !== 'last_delivered_fingerprint'), ['edges', 'rule_window_seq', 'last_delivered_fingerprint']))
        return null;
    if (rec.version !== 1 ||
        rec.project_id !== scope.projectId ||
        rec.namespace !== scope.namespace ||
        rec.session_id !== scope.sessionId ||
        rec.epoch !== scope.epoch)
        return null;
    if (!wsU32(rec.turn_seq) ||
        (Object.hasOwn(rec, 'rule_window_seq') && !wsU32(rec.rule_window_seq)) ||
        // Not held to the frame budget: an older plugin's frame could pass it.
        !wsU32(rec.used_frame_bytes))
        return null;
    if (rec.max_frame_bytes !== WORKING_SET_MAX_FRAME_BYTES ||
        !wsU32(rec.max_idle_turns) ||
        rec.max_idle_turns > 30)
        return null;
    if (!HEX64.test(rec.frame_fingerprint) ||
        !HEX64.test(rec.last_injected_fingerprint) ||
        (Object.hasOwn(rec, 'last_delivered_fingerprint') &&
            rec.last_delivered_fingerprint !== '' &&
            !HEX64.test(rec.last_delivered_fingerprint)))
        return null;
    if (rec.active_turn_id !== null && !wsText(rec.active_turn_id, 128))
        return null;
    if (!Array.isArray(rec.recent_event_ids) ||
        rec.recent_event_ids.length > WORKING_SET_MAX_EVENT_IDS)
        return null;
    if (rec.recent_event_ids.some((id) => !wsText(id, 256)) ||
        new Set(rec.recent_event_ids).size !== rec.recent_event_ids.length)
        return null;
    if (!Array.isArray(rec.roots) ||
        !Array.isArray(rec.young_gen) ||
        !Array.isArray(rec.evicted_stubs) ||
        (Object.hasOwn(rec, 'edges') && !Array.isArray(rec.edges)) ||
        !Array.isArray(rec.tool_output_stubs) ||
        !Array.isArray(rec.tool_output_digests))
        return null;
    const rawEdges = (Object.hasOwn(rec, 'edges') ? rec.edges : []);
    if (rawEdges.length > WORKING_SET_MAX_EDGES)
        return null;
    const roots = rec.roots.map((node) => wsValidateNode(node, 'roots'));
    const young = rec.young_gen.map((node) => wsValidateNode(node, 'young_gen'));
    const stubs = rec.evicted_stubs.map(wsValidateStub);
    const edges = rawEdges.map(wsValidateEdge);
    const toolStubs = rec.tool_output_stubs.map(wsValidateToolStub);
    const digests = rec.tool_output_digests.map(wsValidateDigest);
    if ([...roots, ...young].some((node) => node === null) ||
        stubs.some((stub) => stub === null) ||
        edges.some((edge) => edge === null) ||
        toolStubs.some((stub) => stub === null) ||
        digests.some((digest) => digest === null))
        return null;
    const rootNodes = roots;
    const youngNodes = young;
    const stubNodes = stubs;
    const edgeNodes = edges;
    const toolStubNodes = toolStubs;
    const digestNodes = digests;
    const allIds = [...rootNodes, ...youngNodes, ...stubNodes].map((node) => node.id);
    if (new Set(allIds).size !== allIds.length)
        return null;
    if (new Set(edgeNodes.map(wsEdgeKey)).size !== edgeNodes.length ||
        !wsSameOrder(edgeNodes, [...edgeNodes].sort(wsEdgeCompare), wsEdgeCompare))
        return null;
    if (!wsSameOrder(rootNodes, [...rootNodes].sort((a, b) => wsNodeCompare(a, b, wsNodeTier(a, 'roots'), wsNodeTier(b, 'roots'))), (a, b) => wsNodeCompare(a, b, wsNodeTier(a, 'roots'), wsNodeTier(b, 'roots'))))
        return null;
    if (!wsSameOrder(youngNodes, [...youngNodes].sort((a, b) => wsNodeCompare(a, b, 'YoungGen', 'YoungGen')), (a, b) => wsNodeCompare(a, b, 'YoungGen', 'YoungGen')))
        return null;
    if (!wsSameOrder(stubNodes, [...stubNodes].sort(wsStubCompare), wsStubCompare))
        return null;
    if (!wsSameOrder(toolStubNodes, [...toolStubNodes].sort((a, b) => wsToolCompare(a, b)), (a, b) => wsToolCompare(a, b)))
        return null;
    if (!wsSameOrder(digestNodes, [...digestNodes].sort(wsToolCompare), wsToolCompare))
        return null;
    if (rootNodes.filter((node) => !IMMORTAL_KINDS.has(node.kind)).length >
        WORKING_SET_MAX_ROOTS ||
        youngNodes.length > WORKING_SET_MAX_YOUNG_GEN ||
        stubNodes.length > WORKING_SET_MAX_STUBS ||
        toolStubNodes.length > WORKING_SET_MAX_TOOL_STUBS ||
        digestNodes.length > WORKING_SET_MAX_TOOL_DIGESTS)
        return null;
    const digestIds = new Set(digestNodes.map((digest) => digest.id));
    if (toolStubNodes.length !== digestNodes.length ||
        toolStubNodes.some((stub) => !digestIds.has(stub.id)))
        return null;
    if (digestNodes.some((digest) => digest.project_id !== scope.projectId || digest.epoch !== scope.epoch) ||
        toolStubNodes.some((stub) => stub.epoch !== scope.epoch))
        return null;
    return {
        version: 1,
        project_id: scope.projectId,
        namespace: scope.namespace,
        session_id: scope.sessionId,
        epoch: scope.epoch,
        turn_seq: rec.turn_seq,
        // Additive rotation cursor: absent in caches written before it existed.
        rule_window_seq: rec.rule_window_seq ?? 0,
        active_turn_id: rec.active_turn_id,
        recent_event_ids: [...rec.recent_event_ids],
        max_frame_bytes: WORKING_SET_MAX_FRAME_BYTES,
        max_idle_turns: rec.max_idle_turns,
        used_frame_bytes: rec.used_frame_bytes,
        frame_fingerprint: rec.frame_fingerprint,
        last_injected_fingerprint: rec.last_injected_fingerprint,
        last_delivered_fingerprint: rec.last_delivered_fingerprint ?? '',
        roots: rootNodes,
        young_gen: youngNodes,
        evicted_stubs: stubNodes,
        edges: edgeNodes,
        tool_output_stubs: toolStubNodes,
        tool_output_digests: digestNodes
    };
}
function wsNormalizeState(value, scope) {
    return wsValidateState(value, scope) ?? wsBlankState(scope);
}
/** True when a persisted working set names this exact project, namespace and session. */
function wsSameWorkingSetIdentity(value, scope) {
    return (value.project_id === scope.projectId &&
        value.namespace === scope.namespace &&
        value.session_id === scope.sessionId);
}
/**
 * Adopt a same-identity working set written under another epoch. Everything
 * epoch-derived is cleared; only durable graph state (roots, generation) is
 * carried forward. The caller decides which epoch the adopted state lives in.
 */
function wsAdoptPersistedWorkingSet(raw, active, persisted) {
    const adoptedScope = { ...active, epoch: persisted.epoch };
    const adopted = wsValidateState(raw, adoptedScope);
    if (adopted === null)
        return null;
    adopted.tool_output_stubs = [];
    adopted.tool_output_digests = [];
    adopted.recent_event_ids = [];
    adopted.frame_fingerprint = wsEmptyFingerprint();
    adopted.last_injected_fingerprint = wsEmptyFingerprint();
    adopted.last_delivered_fingerprint = '';
    return adopted;
}
/**
 * Resolve a persisted working set for this scope. A state that names a
 * different project, namespace or session, has no usable identity or epoch, or
 * was written under a newer epoch is refused: a caller must leave it untouched
 * rather than overwrite it with a blank or older state. A same-identity state
 * at this or an older epoch that is not usable resolves to a blank state (the
 * epoch-derived bookkeeping is dropped, as supersession requires); a valid
 * newer epoch is adopted without that bookkeeping.
 */
function wsInspectWorkingSet(raw, active) {
    const exact = wsValidateState(raw, active);
    if (exact !== null)
        return { state: exact, refusal: null };
    const persisted = wsRecord(raw);
    if (persisted === null)
        return { state: null, refusal: 'unreadable' };
    if (!wsSameWorkingSetIdentity(persisted, active))
        return { state: null, refusal: 'foreign' };
    if (!wsU32(persisted.epoch))
        return { state: null, refusal: 'unreadable' };
    if (persisted.epoch <= active.epoch)
        return { state: wsBlankState(active), refusal: null };
    const adopted = wsAdoptPersistedWorkingSet(raw, active, persisted);
    return adopted === null
        ? { state: null, refusal: 'newer' }
        : { state: adopted, refusal: null };
}
/**
 * Writer policy: a writer may change this session's state at this epoch. A
 * state of another session in the same project and namespace is replaced with
 * a blank one of this session: the root slot has one record and nothing clears
 * it when a session ends, so keeping that state would leave every later
 * session without its own. A child session (an OpenCode subagent) never
 * replaces one, nor does a session the host could not confirm as a root or one
 * the event stream already saw end: their late calls must not overwrite a
 * newer record. Anything else is named in a warning and left byte-identical,
 * so an older caller can never downgrade a newer working set or claim another
 * project's.
 */
function wsWritableWorkingSet(sessionPath, active, raw) {
    const owner = wsRecord(raw);
    if (owner !== null &&
        owner.session_id !== active.sessionId &&
        wsSameWorkingSetIdentity({ ...owner, session_id: active.sessionId }, active)) {
        if (!wsText(owner.session_id, 256) || !owner.session_id.trim()) {
            warnSessionFile(`working-set-unreadable:${sessionPath}`, `${sessionPath} holds a working set with no verifiable owner or epoch; leaving it untouched`);
            return null;
        }
        if (endedSessions.has(active.sessionId))
            return null;
        if (!sessionOwnsRootSlot(active.sessionId))
            return null;
        return wsBlankState(active);
    }
    const held = wsInspectWorkingSet(raw, active);
    if (held.refusal === 'foreign') {
        warnSessionFile(`working-set:${sessionPath}`, `${sessionPath} holds a working set for another project or namespace; leaving it untouched`);
        return null;
    }
    if (held.refusal === 'unreadable') {
        warnSessionFile(`working-set-unreadable:${sessionPath}`, `${sessionPath} holds a working set with no verifiable owner or epoch; leaving it untouched`);
        return null;
    }
    if (held.refusal === 'newer' ||
        (held.state !== null && held.state.epoch > active.epoch)) {
        warnSessionFile(`working-set-newer:${sessionPath}`, `${sessionPath} holds a working set from a newer epoch; leaving it untouched`);
        return null;
    }
    return held.state;
}
/**
 * Writer policy for a child session's own slot. It never touches the root
 * record, but a slot that names another project/session or a newer epoch is
 * still refused untouched, exactly like the root's.
 */
function wsWritableChildWorkingSet(sessionPath, active, raw) {
    if (raw === undefined)
        return wsBlankState(active);
    const held = wsInspectWorkingSet(raw, active);
    if (held.refusal === 'foreign') {
        warnSessionFile(`working-set-child:${sessionPath}`, `${sessionPath} holds a child working set for another project or namespace; leaving it untouched`);
        return null;
    }
    if (held.refusal === 'unreadable') {
        warnSessionFile(`working-set-child-unreadable:${sessionPath}`, `${sessionPath} holds a child working set with no verifiable owner or epoch; leaving it untouched`);
        return null;
    }
    if (held.refusal === 'newer' ||
        (held.state !== null && held.state.epoch > active.epoch)) {
        warnSessionFile(`working-set-child-newer:${sessionPath}`, `${sessionPath} holds a child working set from a newer epoch; leaving it untouched`);
        return null;
    }
    return held.state;
}
/** Refuse a write whose scope an earlier compaction already superseded. */
function wsRefusesStaleScope(sessionPath, scope) {
    const current = currentSessionEpoch(scope.sessionId);
    if (scope.epoch >= current)
        return false;
    warnSessionFile(`working-set-stale:${sessionPath}`, `${sessionPath}: refusing a working set write from an earlier epoch (${scope.epoch} < ${current}); the session compacted since`);
    return true;
}
/** Whether the file already holds this session's own working set, as opposed
 *  to no record or one another session left behind. A context cycle folds old
 *  messages only when it is continuing its own frame, never when it just took
 *  the shared slot over. */
function wsHasOwnPersistedState(scope) {
    return wsSlotOwner(scope) === scope.sessionId;
}
/** The session whose working set is in this session's slot, if any. */
function wsSlotOwner(scope) {
    const loaded = wsReadParent(scope);
    if (loaded.status !== 'valid' || !loaded.parent)
        return undefined;
    const raw = wsUsesOwnWorkingSetSlot(scope.sessionId)
        ? wsChildWorkingSetRaw(loaded.parent, scope.sessionId)
        : loaded.parent.working_set;
    return asString(wsRecord(raw)?.session_id);
}
/** Whether saving would only put an empty working set over another session's:
 *  `frame` is this one's. */
function wsLeavesSlotAlone(scope, frame) {
    if (workingSetFrameHasContent(frame))
        return false;
    const owner = wsSlotOwner(scope);
    return owner !== undefined && owner !== scope.sessionId;
}
function wsReadBounded(path) {
    let fd = null;
    // Same pre-open gate as the session-file reader: refuse a symlink or FIFO
    // before it can be followed or block the open on a POSIX FIFO.
    try {
        const st = lstatSync(path);
        if (st.isSymbolicLink() || !st.isFile())
            return null;
    }
    catch {
        return null;
    }
    try {
        fd = openSync(path, constants.O_RDONLY | SESSION_LOCK_NO_FOLLOW | SESSION_LOCK_NO_BLOCK);
        const stat = fstatSync(fd);
        if (!stat.isFile() || stat.size > WORKING_SET_MAX_ACTIVE_SESSION_BYTES)
            return null;
        const buffer = Buffer.alloc(WORKING_SET_MAX_ACTIVE_SESSION_BYTES + 1);
        let read = 0;
        while (read < buffer.length) {
            const count = readSync(fd, buffer, read, buffer.length - read, read);
            if (count === 0)
                break;
            read += count;
        }
        if (read > WORKING_SET_MAX_ACTIVE_SESSION_BYTES)
            return null;
        return buffer.subarray(0, read).toString('utf8');
    }
    catch {
        return null;
    }
    finally {
        if (fd !== null)
            try {
                closeSync(fd);
            }
            catch {
                /* best effort */
            }
    }
}
const warnedWorkingSetParents = new Set();
function wsReadParent(scope) {
    const stateDir = join(scope.projectRoot, '.NeuroStrata');
    const path = join(stateDir, 'active_session.json');
    if (!isDirectory(stateDir) ||
        !safeProjectStateDir(scope.projectRoot, stateDir, path)) {
        return { path, status: 'absent', parent: null };
    }
    if (!existsSync(path))
        return { path, status: 'absent', parent: null };
    const text = wsReadBounded(path);
    let parent = null;
    if (text !== null) {
        try {
            parent = wsRecord(JSON.parse(text));
        }
        catch {
            parent = null;
        }
    }
    if (parent === null) {
        if (!warnedWorkingSetParents.has(path)) {
            warnedWorkingSetParents.add(path);
            console.error(`[NeuroStrata] warning: ignoring invalid active session state at ${path}`);
        }
        return { path, status: 'invalid', parent: null };
    }
    return { path, status: 'valid', parent };
}
/** Mirrors the first-match Rust/Lean working-set decision table exactly. */
export function evaluateWorkingSetEviction(input) {
    if (input.tier === 'Immortal')
        return 'retain_full';
    if (input.tier === 'EvictedStub') {
        return input.is_re_referenced &&
            input.projected_frame_bytes <= input.max_frame_bytes
            ? 'promote_to_young_gen'
            : 'retain_stub';
    }
    if (input.tier === 'YoungGen') {
        return (!input.is_re_referenced && input.turn_age > input.max_idle_turns) ||
            input.projected_frame_bytes > input.max_frame_bytes
            ? 'demote_to_stub'
            : 'retain_full';
    }
    return !input.is_re_referenced &&
        input.turn_age > 0 &&
        input.projected_frame_bytes > input.max_frame_bytes
        ? 'demote_to_stub'
        : 'retain_full';
}
/** Rust `WorkingSetCacheTier::as_tag` mirror. */
export function workingSetCacheTierAsTag(tier) {
    switch (tier) {
        case 'Tier0SystemPrefix':
            return 'tier0_system_prefix';
        case 'Tier1QuantizedHistory':
            return 'tier1_quantized_history';
        case 'Tier2TailDelta':
            return 'tier2_tail_delta';
        case 'EvictedHeapStub':
            return 'evicted_heap_stub';
    }
}
/** Mirrors `evaluate_working_set_cache_tier` exactly. Tier 1 is state-only. */
export function evaluateWorkingSetCacheTier(tier, hasSystemChannel) {
    if (tier === 'Immortal')
        return hasSystemChannel ? 'Tier0SystemPrefix' : 'Tier2TailDelta';
    if (tier === 'EvictedStub')
        return 'EvictedHeapStub';
    return 'Tier2TailDelta';
}
/** Mirrors `compute_working_set_quantized_frontier` exactly. */
export function computeWorkingSetQuantizedFrontier(totalMessages, hotTailCount, stride) {
    if (stride === 0 || totalMessages <= hotTailCount)
        return 0;
    return Math.floor((totalMessages - hotTailCount) / stride) * stride;
}
/** Mirrors `evaluate_working_set_stride_fold` exactly (first match wins). */
export function evaluateWorkingSetStrideFold(input) {
    if (input.message_index >= input.total_messages)
        return 'invalid_message_index';
    if (input.is_protected_system_or_pinned ||
        input.stride === 0 ||
        input.total_messages <= input.hot_tail_count)
        return 'retain_raw_message';
    return input.message_index <
        computeWorkingSetQuantizedFrontier(input.total_messages, input.hot_tail_count, input.stride)
        ? 'fold_into_quantized_stub'
        : 'retain_raw_message';
}
/** Load and strictly validate the reconstructible local L1 cache. */
export async function loadWorkingSet(scopeInput) {
    const active = wsScope(scopeInput);
    if (active === null)
        return wsBlankState(wsFallbackScope(scopeInput));
    if (sessionParentLookupNeeded(active.sessionId, active.projectRoot))
        await resolveSessionParent(active.sessionId, active.projectRoot);
    const clean = wsBlankState(active);
    const loaded = wsReadParent(active);
    if (loaded.status !== 'valid' || !loaded.parent)
        return clean;
    const raw = wsUsesOwnWorkingSetSlot(active.sessionId)
        ? wsChildWorkingSetRaw(loaded.parent, active.sessionId)
        : Object.hasOwn(loaded.parent, 'working_set')
            ? loaded.parent.working_set
            : undefined;
    if (raw === undefined)
        return clean;
    const inspected = wsInspectWorkingSet(raw, active);
    if (inspected.refusal === 'newer') {
        // A newer-epoch working set that this build cannot adopt is refused:
        // leave it untouched instead of replacing it with a blank state, and warn
        // the operator. A same-epoch malformed or older state still resolves to a
        // blank state below.
        warnSessionFile(`working-set-newer-read:${loaded.path}`, `${loaded.path} holds a working set from a newer epoch that could not be` +
            ` adopted; leaving it untouched`);
        // The raw state is unvalidated (the inspection refused it), so it must
        // never reach a caller as a WorkingSetState: render, touch and mark code
        // walks its fields and would throw. View it as blank at this epoch; the
        // file itself stays byte-identical.
        return inspected.state ?? clean;
    }
    return inspected.state ?? clean;
}
/** Merge only working_set into a valid parent session file, best effort. */
export async function persistWorkingSet(scopeInput, stateInput) {
    const scope = wsScope(scopeInput);
    if (scope === null)
        return;
    // `~/.NeuroStrata` belongs to SynapticMesh, not to a project.
    if (isHomeWithoutGit(scope.projectRoot))
        return;
    if (sessionParentLookupNeeded(scope.sessionId, scope.projectRoot))
        await resolveSessionParent(scope.sessionId, scope.projectRoot);
    const state = wsValidateState(stateInput, scope);
    if (state === null)
        return;
    // The session file's create_new/wx lock covers every writer, so a
    // working-set persist and a task, bridge or session-dir update cannot lose
    // each other's fields. The parent read is bounded and symlink-refusing: a
    // file over the cap stays untouched rather than being buffered or replaced.
    const sessionPath = join(scope.projectRoot, '.NeuroStrata', 'active_session.json');
    if (wsRefusesStaleScope(sessionPath, scope))
        return;
    const childSlot = wsUsesOwnWorkingSetSlot(scope.sessionId);
    mutateSessionFileLocked(scope.projectRoot, sessionPath, (current) => {
        const parent = current ?? {};
        if (childSlot) {
            const held = wsWritableChildWorkingSet(sessionPath, scope, wsChildWorkingSetRaw(parent, scope.sessionId));
            if (held === null)
                return undefined;
            wsSetChildWorkingSet(parent, scope.sessionId, {
                ...wsMergeDeliveredMarks(state, held),
                tool_output_stubs: held.tool_output_stubs,
                tool_output_digests: held.tool_output_digests
            });
            return parent;
        }
        if (!Object.hasOwn(parent, 'working_set')) {
            parent.working_set = state;
            return parent;
        }
        // wsWritableWorkingSet says which working sets this caller may replace.
        const held = wsWritableWorkingSet(sessionPath, scope, parent.working_set);
        if (held === null)
            return undefined;
        parent.working_set = {
            ...wsMergeDeliveredMarks(state, held),
            tool_output_stubs: held.tool_output_stubs,
            tool_output_digests: held.tool_output_digests
        };
        return parent;
    }, WORKING_SET_MAX_ACTIVE_SESSION_BYTES);
}
// ──────────────────────────────────────────────────────────────────────
// Bug 3: canonical tool classification
// ──────────────────────────────────────────────────────────────────────
export const READ_FILE_TOOLS = new Set([
    'read',
    'Read',
    'read_file',
    'view_file',
    'grep',
    'Grep',
    'glob',
    'Glob',
    'mcp_glob',
    'view',
    'cat'
]);
export const MUTATING_FILE_TOOLS = new Set([
    'write',
    'Write',
    'write_file',
    'write_to_file',
    'create_file',
    'create',
    'edit',
    'Edit',
    'MultiEdit',
    'edit_file',
    'replace_file_content',
    'multi_replace_file_content',
    'str_replace_editor',
    'patch',
    'patch_file',
    'apply_patch',
    'replace_string_in_file',
    'insert_edit_into_file',
    // Claude Code edits notebook cells with NotebookEdit (#333/B3).
    'NotebookEdit'
]);
export const SHELL_TOOLS = new Set([
    'bash',
    'Bash',
    'shell',
    'local_shell',
    'exec_command',
    'run_shell_command',
    'run_command',
    'execute_command',
    'terminal',
    'gh_exec'
]);
export const MUTATING_TOOLS = new Set([...MUTATING_FILE_TOOLS, ...SHELL_TOOLS]);
export const SUBAGENT_TOOLS = new Set([
    'subagent',
    'Task',
    'task',
    'dispatch_agent',
    'spawn_agent',
    'agent',
    'delegate_task',
    'invoke_subagent'
]);
export const CODE_EXEC_TOOLS = new Set(['execute', 'mcp_execute']);
export const TOOL_CLASSIFICATION = {
    READ_FILE_TOOLS,
    MUTATING_FILE_TOOLS,
    SHELL_TOOLS,
    MUTATING_TOOLS,
    SUBAGENT_TOOLS,
    CODE_EXEC_TOOLS
};
export function isFileTouchTool(name) {
    return READ_FILE_TOOLS.has(name) || MUTATING_FILE_TOOLS.has(name);
}
export function isMutatingTool(name) {
    return MUTATING_TOOLS.has(name);
}
function wsStateScope(state) {
    return {
        projectRoot: '',
        project_id: state.project_id,
        projectId: state.project_id,
        namespace: state.namespace,
        sessionId: state.session_id,
        epoch: state.epoch
    };
}
function wsCloneState(state) {
    const cloneNode = (node) => ({
        ...node,
        governing_ids: [...node.governing_ids]
    });
    const cloneStub = (stub) => ({
        ...stub,
        governing_ids: [...stub.governing_ids]
    });
    return {
        ...state,
        recent_event_ids: [...state.recent_event_ids],
        roots: state.roots.map(cloneNode),
        young_gen: state.young_gen.map(cloneNode),
        evicted_stubs: state.evicted_stubs.map(cloneStub),
        edges: (state.edges ?? []).map((edge) => ({ ...edge })),
        tool_output_stubs: state.tool_output_stubs.map((stub) => ({
            ...stub,
            governing_ids: [...stub.governing_ids]
        })),
        tool_output_digests: state.tool_output_digests.map((digest) => ({
            ...digest
        }))
    };
}
function wsMakeStub(node) {
    const path = wsEscapePointerToken(node.path ?? '-');
    let pointer;
    if (node.kind === 'memory') {
        pointer = `[GCStub ${wsEscapePointerToken(node.id)} | ${wsEscapePointerToken(node.memory_type ?? 'memory')} | governs:${path} | expand:neurostrata_get_memory]`;
    }
    else if (node.kind === 'file' || node.kind === 'symbol') {
        const identity = node.kind === 'symbol' && node.symbol
            ? node.id.startsWith('symbol:')
                ? node.id
                : `symbol:${node.path ?? '-'}#${node.symbol}`
            : node.id;
        pointer = `[GCStub ${wsEscapePointerToken(identity)} | sha256:${wsSha(node.id).slice(0, 12)} | expand:neurostrata_memories_for_file]`;
    }
    else {
        pointer = `[GCStub ${wsEscapePointerToken(node.id)} | ${wsEscapePointerToken(node.kind)} | governs:${path} | expand:${wsEscapePointerToken(node.expand_tool)}]`;
    }
    const byte_cost = Buffer.byteLength(`${pointer}\n`);
    if (byte_cost > WORKING_SET_STUB_MAX_BYTES)
        return null;
    return {
        id: node.id,
        kind: node.kind,
        pointer,
        byte_cost,
        last_touched_turn: node.last_touched_turn,
        governing_ids: [...node.governing_ids],
        ...(node.path ? { path: node.path } : {}),
        ...(node.memory_type ? { memory_type: node.memory_type } : {}),
        ...(node.kind === 'file' || node.kind === 'symbol'
            ? { sha256: wsSha(node.id).slice(0, 12) }
            : {})
    };
}
function wsDemote(state, node, collection) {
    const stub = wsMakeStub(node);
    if (stub === null || stub.byte_cost >= node.byte_cost)
        return false;
    if (collection === 'roots')
        state.roots = state.roots.filter((entry) => entry.id !== node.id);
    else
        state.young_gen = state.young_gen.filter((entry) => entry.id !== node.id);
    const prior = state.evicted_stubs.find((entry) => entry.id === node.id);
    if (prior && prior.kind !== node.kind)
        return false;
    state.evicted_stubs = [
        ...state.evicted_stubs.filter((entry) => entry.id !== node.id),
        stub
    ];
    return true;
}
function wsCapToolPairs(state) {
    const byId = new Map(state.tool_output_digests.map((digest) => [digest.id, digest]));
    const pairs = [...byId.values()]
        .sort((a, b) => a.last_touched_turn - b.last_touched_turn || a.id.localeCompare(b.id))
        .slice(-WORKING_SET_MAX_TOOL_DIGESTS);
    const ids = new Set(pairs.map((digest) => digest.id));
    state.tool_output_digests = pairs.sort(wsToolCompare);
    state.tool_output_stubs = state.tool_output_stubs
        .filter((stub) => ids.has(stub.id))
        .sort((a, b) => wsToolCompare(a, b));
}
function wsSortAndCap(state) {
    state.roots.sort((a, b) => wsNodeCompare(a, b, wsNodeTier(a, 'roots'), wsNodeTier(b, 'roots')));
    const immortal = state.roots.filter((node) => IMMORTAL_KINDS.has(node.kind));
    const pinned = state.roots.filter((node) => !IMMORTAL_KINDS.has(node.kind));
    while (pinned.length > WORKING_SET_MAX_ROOTS) {
        const node = pinned.pop();
        if (!wsDemote(state, node, 'roots'))
            state.roots = state.roots.filter((entry) => entry.id !== node.id);
    }
    state.roots = [...immortal, ...pinned].sort((a, b) => wsNodeCompare(a, b, wsNodeTier(a, 'roots'), wsNodeTier(b, 'roots')));
    state.young_gen.sort((a, b) => wsNodeCompare(a, b, 'YoungGen', 'YoungGen'));
    while (state.young_gen.length > WORKING_SET_MAX_YOUNG_GEN) {
        const node = state.young_gen.pop();
        if (!wsDemote(state, node, 'young_gen'))
            state.young_gen = state.young_gen.filter((entry) => entry.id !== node.id);
    }
    state.evicted_stubs.sort(wsStubCompare);
    if (state.evicted_stubs.length > WORKING_SET_MAX_STUBS)
        state.evicted_stubs = state.evicted_stubs.slice(0, WORKING_SET_MAX_STUBS);
    wsCapToolPairs(state);
    state.recent_event_ids = state.recent_event_ids.slice(0, WORKING_SET_MAX_EVENT_IDS);
}
function wsChargedBytes(state) {
    const fullBytes = [...state.roots, ...state.young_gen].reduce((sum, node) => sum + node.byte_cost, 0);
    const stubBytes = state.evicted_stubs.reduce((sum, stub) => sum + stub.byte_cost, 0) +
        state.tool_output_stubs.reduce((sum, stub) => sum + stub.byte_cost, 0);
    return fullBytes + Math.min(Math.floor(state.max_frame_bytes / 2), stubBytes);
}
/** Apply TTL and deterministic pressure demotion without changing immortal nodes. */
export function sweepWorkingSet(stateInput) {
    const state = wsCloneState(stateInput);
    for (const node of [...state.young_gen]) {
        const age = Math.max(0, state.turn_seq - node.last_touched_turn);
        const current = node.last_touched_turn === state.turn_seq;
        const action = evaluateWorkingSetEviction({
            tier: 'YoungGen',
            turn_age: age,
            max_idle_turns: state.max_idle_turns,
            node_bytes: node.byte_cost,
            projected_frame_bytes: wsChargedBytes(state),
            max_frame_bytes: state.max_frame_bytes,
            is_re_referenced: current
        });
        if (action === 'demote_to_stub')
            wsDemote(state, node, 'young_gen');
    }
    let charged = wsChargedBytes(state);
    if (charged > state.max_frame_bytes) {
        const candidates = [
            ...state.young_gen.map((node) => ({ node, tier: 'YoungGen' })),
            ...state.roots
                .filter((node) => !IMMORTAL_KINDS.has(node.kind) &&
                node.last_touched_turn !== state.turn_seq)
                .map((node) => ({ node, tier: 'PinnedRoot' }))
        ].sort((a, b) => wsTierRank(a.tier) - wsTierRank(b.tier) ||
            Math.max(0, state.turn_seq - b.node.last_touched_turn) -
                Math.max(0, state.turn_seq - a.node.last_touched_turn) ||
            b.node.byte_cost - a.node.byte_cost ||
            (a.node.id < b.node.id ? -1 : a.node.id > b.node.id ? 1 : 0));
        for (const candidate of candidates) {
            if (charged <= state.max_frame_bytes)
                break;
            const age = Math.max(0, state.turn_seq - candidate.node.last_touched_turn);
            const action = evaluateWorkingSetEviction({
                tier: candidate.tier,
                turn_age: age,
                max_idle_turns: state.max_idle_turns,
                node_bytes: candidate.node.byte_cost,
                projected_frame_bytes: charged,
                max_frame_bytes: state.max_frame_bytes,
                is_re_referenced: candidate.node.last_touched_turn === state.turn_seq
            });
            if (action !== 'demote_to_stub')
                continue;
            const collection = candidate.tier === 'YoungGen' ? 'young_gen' : 'roots';
            const before = charged;
            if (wsDemote(state, candidate.node, collection))
                charged = wsChargedBytes(state);
            if (charged >= before)
                continue;
        }
    }
    const liveIds = new Set([...state.roots, ...state.young_gen, ...state.evicted_stubs].map((node) => node.id));
    state.edges = state.edges
        .filter((edge) => liveIds.has(edge.from) && liveIds.has(edge.to))
        .sort(wsEdgeCompare)
        .slice(0, WORKING_SET_MAX_EDGES);
    wsSortAndCap(state);
    return state;
}
/** Record typed graph edges with deterministic dedup, ordering, and cap. */
export function recordWorkingSetEdges(stateInput, edges) {
    const state = wsCloneState(stateInput);
    const seen = new Set();
    const collected = [];
    for (const edge of [...edges, ...(state.edges ?? [])]) {
        if (!wsCanonicalNodeId(edge.from) || !wsCanonicalNodeId(edge.to))
            continue;
        if (!EDGE_KINDS.has(edge.kind))
            continue;
        const weight = wsU32(edge.weight_bps) ? edge.weight_bps : 10000;
        if (weight > 10000)
            continue;
        const last = wsU32(edge.last_touched_turn)
            ? edge.last_touched_turn
            : state.turn_seq;
        if (!wsU32(last))
            continue;
        const candidate = {
            from: edge.from,
            to: edge.to,
            kind: edge.kind,
            weight_bps: weight,
            last_touched_turn: last
        };
        const key = wsEdgeKey(candidate);
        if (seen.has(key))
            continue;
        seen.add(key);
        collected.push(candidate);
    }
    state.edges = collected.sort(wsEdgeCompare).slice(0, WORKING_SET_MAX_EDGES);
    return state;
}
function wsTouchForId(state, id) {
    const node = state.roots.find((entry) => entry.id === id) ??
        state.young_gen.find((entry) => entry.id === id);
    if (node) {
        if (node.kind === 'file' || node.kind === 'symbol')
            return {
                id,
                kind: node.kind,
                ...(node.path ? { path: node.path } : {}),
                ...(node.symbol ? { symbol: node.symbol } : {})
            };
        if (node.kind === 'recall_text')
            return null;
        if (node.kind === 'memory')
            return { id, kind: 'memory', memoryId: id.slice(4) };
        return { id, kind: node.kind };
    }
    const stub = state.evicted_stubs.find((entry) => entry.id === id);
    if (stub) {
        if (stub.kind === 'recall_text')
            return null;
        if (stub.kind === 'file' || stub.kind === 'symbol')
            return {
                id,
                kind: stub.kind,
                ...(stub.path ? { path: stub.path } : {})
            };
        if (stub.kind === 'memory')
            return { id, kind: 'memory', memoryId: id.slice(4) };
        return { id, kind: stub.kind };
    }
    if (id.startsWith('file:'))
        return { id, kind: 'file', path: id.slice(5) };
    if (id.startsWith('symbol:')) {
        const body = id.slice(7);
        const hash = body.indexOf('#');
        return hash === -1
            ? { id, kind: 'symbol', path: body }
            : {
                id,
                kind: 'symbol',
                path: body.slice(0, hash),
                symbol: body.slice(hash + 1)
            };
    }
    if (id.startsWith('mem:'))
        return { id, kind: 'memory', memoryId: id.slice(4) };
    return null;
}
function wsIncidentNeighbors(state, id, kinds) {
    const neighbors = new Set();
    for (const edge of state.edges) {
        if (!kinds.has(edge.kind))
            continue;
        if (edge.from === id)
            neighbors.add(edge.to);
        else if (edge.to === id)
            neighbors.add(edge.from);
    }
    return [...neighbors];
}
/**
 * Deterministic 1-hop normative and 2-hop structural-to-normative spreading.
 * A visited key terminates cycles on both hops; the 128-edge cap bounds work.
 */
function wsSpreadActivationIds(state, touchedIds) {
    const candidates = touchedIds.filter((id) => {
        const kind = wsTouchForId(state, id)?.kind;
        return kind === 'file' || kind === 'symbol' || kind === 'memory';
    });
    const activated = new Set();
    const touches = new Map();
    const add = (id) => {
        if (id === '' || activated.has(id))
            return;
        activated.add(id);
        const touch = wsTouchForId(state, id);
        if (touch)
            touches.set(id, touch);
    };
    for (const u of candidates)
        for (const neighbor of wsIncidentNeighbors(state, u, ONE_HOP_EDGE_KINDS))
            add(neighbor);
    const visited = new Set();
    for (const u of candidates) {
        const kind = wsTouchForId(state, u)?.kind;
        if (kind !== 'file' && kind !== 'symbol')
            continue;
        for (const w of wsIncidentNeighbors(state, u, STRUCTURAL_EDGE_KINDS)) {
            if (w === u)
                continue;
            for (const m of wsIncidentNeighbors(state, w, new Set(['GOVERNS']))) {
                const key = `${u}\u0000${w}\u0000${m}`;
                if (visited.has(key))
                    continue;
                visited.add(key);
                add(m);
            }
        }
    }
    return { activatedIds: [...activated].sort(), touches: [...touches.values()] };
}
function wsNormalizeTouchPath(raw, projectRoot) {
    const spelling = raw.replace(/\\/g, '/');
    if (CONTROL_CHARS.test(spelling))
        return null;
    const absolute = resolve(projectRoot, spelling);
    const rel = relative(projectRoot, absolute).replace(/\\/g, '/');
    return wsRelPath(rel) ? rel : null;
}
function wsTouchNode(touch, turn, projectRoot) {
    if (!wsText(touch.id, 1024) || !NODE_KINDS.has(touch.kind))
        return null;
    const path = touch.path === undefined
        ? undefined
        : wsNormalizeTouchPath(touch.path, projectRoot);
    if (touch.path !== undefined && path === null)
        return null;
    if (touch.symbol !== undefined && !wsText(touch.symbol, 256, true))
        return null;
    const label = wsTruncateUtf8(touch.symbol ?? path ?? touch.memoryId ?? touch.id, 128);
    const summary = wsTruncateUtf8(touch.symbol
        ? `${path ?? '-'}#${touch.symbol}`
        : (path ?? touch.memoryId ?? touch.id), WORKING_SET_SUMMARY_MAX_BYTES);
    const collection = IMMORTAL_KINDS.has(touch.kind) || PINNED_KINDS.has(touch.kind)
        ? 'roots'
        : 'young_gen';
    const expand_tool = touch.kind === 'task_header'
        ? 'neurostrata_get_snapshot'
        : touch.kind === 'file' || touch.kind === 'symbol'
            ? 'neurostrata_memories_for_file'
            : touch.kind === 'conceptual_bridge' || touch.kind === 'ast_summary'
                ? 'neurostrata_related'
                : 'neurostrata_get_memory';
    const node = {
        id: touch.id,
        kind: touch.kind,
        label,
        summary,
        governing_ids: [],
        byte_cost: 1,
        last_touched_turn: turn,
        expand_tool,
        ...(path ? { path } : {}),
        ...(touch.symbol ? { symbol: touch.symbol } : {})
    };
    node.byte_cost = Buffer.byteLength(wsCanonicalNodeLine(node, collection));
    return node;
}
function wsExpansionInput(stub, namespace) {
    if (stub.kind === 'file' || stub.kind === 'symbol')
        return { namespace, path: stub.path ?? '-' };
    if (stub.kind === 'memory')
        return {
            namespace,
            id: stub.id.startsWith('mem:') ? stub.id.slice(4) : stub.id
        };
    return { namespace, id: stub.id };
}
function wsExpansionTool(stub) {
    if (stub.kind === 'file' || stub.kind === 'symbol')
        return 'neurostrata_memories_for_file';
    if (stub.kind === 'memory')
        return 'neurostrata_get_memory';
    return 'neurostrata_related';
}
/** Advance one deterministic turn, mark touches, and retry fitting page faults. */
export async function advanceWorkingSetTurn(stateInput, namespace, sessionId, projectRoot, touched, expand) {
    const scope = wsScope({
        projectRoot,
        projectId: wsProjectId(projectRoot) ?? '',
        namespace,
        sessionId,
        epoch: stateInput.epoch
    });
    if (scope === null ||
        stateInput.project_id !== scope.projectId ||
        stateInput.namespace !== namespace ||
        stateInput.session_id !== sessionId)
        return wsCloneState(stateInput);
    const state = wsCloneState(stateInput);
    if (state.turn_seq === U32_MAX) {
        state.turn_seq = 0;
        state.active_turn_id = null;
        state.recent_event_ids = [];
        state.frame_fingerprint = wsEmptyFingerprint();
        state.last_injected_fingerprint = wsEmptyFingerprint();
        state.last_delivered_fingerprint = '';
        workingSetInjectionFingerprints.delete(workingSetInjectionKey(scope));
        for (const node of [...state.roots, ...state.young_gen])
            node.last_touched_turn = 0;
        for (const item of [
            ...state.evicted_stubs,
            ...state.edges,
            ...state.tool_output_stubs,
            ...state.tool_output_digests
        ])
            item.last_touched_turn = 0;
    }
    else {
        state.turn_seq++;
    }
    const turn = state.turn_seq;
    const touches = new Map();
    for (const touch of touched)
        if (wsText(touch.id, 1024))
            touches.set(touch.id, touch);
    const activation = wsSpreadActivationIds(state, [...touches.keys()]);
    for (const touch of activation.touches)
        if (!touches.has(touch.id))
            touches.set(touch.id, touch);
    for (const touch of touches.values()) {
        const full = state.roots.find((node) => node.id === touch.id) ??
            state.young_gen.find((node) => node.id === touch.id);
        if (full) {
            if (full.kind !== touch.kind)
                continue;
            full.last_touched_turn = turn;
            continue;
        }
        const prior = state.evicted_stubs.find((stub) => stub.id === touch.id);
        if (prior) {
            if (prior.kind !== touch.kind)
                continue;
            prior.last_touched_turn = turn;
            try {
                const expanded = await expand({
                    id: prior.id,
                    expandTool: wsExpansionTool(prior),
                    input: wsExpansionInput(prior, namespace)
                });
                const candidate = expanded === null
                    ? null
                    : wsValidateNode(expanded, YOUNG_KINDS.has(expanded.kind) ? 'young_gen' : 'roots');
                if (candidate === null ||
                    candidate.id !== prior.id ||
                    candidate.kind !== prior.kind)
                    continue;
                const projectedFull = wsChargedBytes(state) - prior.byte_cost + candidate.byte_cost;
                if (evaluateWorkingSetEviction({
                    tier: 'EvictedStub',
                    turn_age: 0,
                    max_idle_turns: state.max_idle_turns,
                    node_bytes: candidate.byte_cost,
                    projected_frame_bytes: projectedFull,
                    max_frame_bytes: state.max_frame_bytes,
                    is_re_referenced: true
                }) !== 'promote_to_young_gen')
                    continue;
                candidate.last_touched_turn = turn;
                state.evicted_stubs = state.evicted_stubs.filter((stub) => stub.id !== prior.id);
                if (IMMORTAL_KINDS.has(candidate.kind) ||
                    PINNED_KINDS.has(candidate.kind))
                    state.roots.push(candidate);
                else
                    state.young_gen.push(candidate);
            }
            catch {
                // Expansion is advisory; a denied or unavailable page fault stays resident.
            }
            continue;
        }
        const node = wsTouchNode(touch, turn, projectRoot);
        if (node === null)
            continue;
        if (IMMORTAL_KINDS.has(node.kind) || PINNED_KINDS.has(node.kind))
            state.roots.push(node);
        else
            state.young_gen.push(node);
    }
    return sweepWorkingSet(state);
}
function wsEligibleTool(toolName) {
    const normalized = wsNormalizeToolName(toolName);
    if (normalized === null)
        return null;
    const approved = new Set([...READ_FILE_TOOLS].map((tool) => tool.toLowerCase()));
    return approved.has(normalized) ? normalized : null;
}
function wsToolPath(filePath, toolName, projectRoot) {
    if (toolName === 'grep' || toolName === 'glob' || toolName === 'mcp_glob')
        return '-';
    if (filePath === null || filePath.trim() === '')
        return null;
    return wsNormalizeTouchPath(filePath, projectRoot);
}
function wsGoverningIds(value) {
    if (!Array.isArray(value) || value.length > 8)
        return null;
    const ids = value.map((id) => (typeof id === 'string' ? id.trim() : ''));
    if (ids.some((id) => !wsText(id, 256)))
        return null;
    return [...new Set(ids)].sort();
}
function wsToolPointer(path, sha256, bytes, governingIds) {
    const base = `[NeuroStrata GC Stub -> path=${wsEscapePointerToken(path)} | sha256=${sha256} | bytes=${bytes}`;
    const withIds = `${base} | governing_ids=[${governingIds.map(wsEscapePointerToken).join(',')}]]`;
    const pointer = Buffer.byteLength(withIds) <= TOOL_GC_STUB_MAX_BYTES
        ? withIds
        : `${base} | governing_ids=[]]`;
    return Buffer.byteLength(pointer) <= TOOL_GC_STUB_MAX_BYTES ? pointer : null;
}
function wsReadOutputMetadata(scope, rawText, toolName, filePath, governingIds) {
    const tool = wsEligibleTool(toolName);
    const path = tool === null ? null : wsToolPath(filePath, tool, scope.projectRoot);
    const ids = wsGoverningIds(governingIds);
    if (tool === null ||
        path === null ||
        ids === null ||
        typeof rawText !== 'string')
        return null;
    const normalized = wsNormalizedText(rawText);
    const bytes = Buffer.byteLength(normalized);
    const sha256 = wsSha(normalized).slice(0, 12);
    const pointer = wsToolPointer(path, sha256, bytes, ids);
    if (pointer === null)
        return null;
    const id = `tool:${wsSha(`${scope.projectId}\n${scope.namespace}\n${scope.sessionId}\n${scope.epoch}\n${tool}\n${path}\n${sha256}`)}`;
    return { tool, path, ids, bytes, sha256, pointer, id };
}
function wsRecordToolOutput(state, scope, output) {
    const { tool, path, ids, bytes, sha256, pointer, id } = output;
    const prior = state.tool_output_digests.find((digest) => digest.id === id);
    const digest = {
        id,
        project_id: scope.projectId,
        path_key: path,
        tool_name: tool,
        sha256,
        bytes,
        epoch: scope.epoch,
        last_touched_turn: state.turn_seq,
        read_count: prior ? Math.min(U32_MAX, prior.read_count + 1) : 1
    };
    const stub = {
        id,
        tool_name: tool,
        rel_path: path,
        sha256,
        bytes,
        epoch: scope.epoch,
        last_touched_turn: state.turn_seq,
        governing_ids: ids,
        pointer,
        byte_cost: Buffer.byteLength(`${pointer}\n`)
    };
    state.tool_output_digests = [
        ...state.tool_output_digests.filter((entry) => entry.id !== id),
        digest
    ];
    state.tool_output_stubs = [
        ...state.tool_output_stubs.filter((entry) => entry.id !== id),
        stub
    ];
    wsCapToolPairs(state);
}
/**
 * @deprecated Read results always reach the agent whole. Retained for one
 * compatibility release; callers should use runWorkingSetToolCycle.
 */
export function dehydrateToolOutput(rawText, _toolName, _filePath, _governingIds) {
    return { text: rawText, dehydrated: false };
}
/** @deprecated Use recordReadOutput; this compatibility wrapper never cuts text. */
export async function dehydrateRepeatedReadOutput(scopeInput, rawText, toolName, filePath, governingIds) {
    await recordReadOutput(scopeInput, rawText, toolName, filePath, governingIds);
    return { text: rawText, dehydrated: false };
}
/**
 * Record a read result's digest and stub for the working-set frame. The
 * result itself always reaches the agent whole.
 */
export async function recordReadOutput(scopeInput, rawText, toolName, filePath, governingIds) {
    const scope = wsScope(scopeInput);
    if (scope === null)
        return;
    const output = wsReadOutputMetadata(scope, rawText, toolName, filePath, governingIds);
    if (output === null)
        return;
    const sessionPath = join(scope.projectRoot, '.NeuroStrata', 'active_session.json');
    if (sessionParentLookupNeeded(scope.sessionId, scope.projectRoot))
        await resolveSessionParent(scope.sessionId, scope.projectRoot);
    if (wsRefusesStaleScope(sessionPath, scope))
        return;
    const childSlot = wsUsesOwnWorkingSetSlot(scope.sessionId);
    mutateSessionFileLocked(scope.projectRoot, sessionPath, (current) => {
        const parent = current ?? {};
        let held;
        if (childSlot) {
            held = wsWritableChildWorkingSet(sessionPath, scope, wsChildWorkingSetRaw(parent, scope.sessionId));
        }
        else {
            held = Object.hasOwn(parent, 'working_set')
                ? wsWritableWorkingSet(sessionPath, scope, parent.working_set)
                : wsBlankState(scope);
        }
        // wsWritableWorkingSet already warned, where there is a reason to.
        if (held === null)
            return undefined;
        wsRecordToolOutput(held, scope, output);
        const next = wsValidateState(sweepWorkingSet(held), scope);
        if (next === null) {
            // The locked mutation did run, so returning silently would look like
            // a successful record. Name the refusal: the frame may under-report
            // this read, but the caller and the operator can see why.
            warnSessionFile(`working-set-sweep:${sessionPath}`, `${sessionPath}: the read record was not persisted because the swept working set failed validation`);
            return undefined;
        }
        if (childSlot)
            wsSetChildWorkingSet(parent, scope.sessionId, next);
        else
            parent.working_set = next;
        return parent;
    }, WORKING_SET_MAX_ACTIVE_SESSION_BYTES);
}
function wsRecallStub(state, block, memoryIds) {
    const normalized = wsNormalizedText(block);
    const ids = wsGoverningIds(memoryIds);
    if (ids === null)
        return { text: block, changed: false };
    const resident = new Set([...state.roots, ...state.young_gen, ...state.evicted_stubs].map((node) => node.id));
    const allResident = ids.length > 0 && ids.every((id) => resident.has(`mem:${id}`));
    const duplicateText = ids.length === 0 &&
        state.evicted_stubs.some((stub) => stub.id === `text:${wsSha(normalized)}`);
    // A recall block is never cut for size: prefetchMemoriesForFile already
    // sends each memory whole or as a pointer. It turns into pointers only when
    // it repeats what the working set already holds.
    if (!allResident && !duplicateText)
        return { text: block, changed: false };
    const pointers = [];
    const additions = [];
    if (ids.length > 0) {
        for (const id of ids) {
            const node = {
                id: `mem:${id}`,
                kind: 'memory',
                label: id,
                summary: '',
                governing_ids: [id],
                byte_cost: WORKING_SET_STUB_MAX_BYTES + 1,
                last_touched_turn: state.turn_seq,
                expand_tool: 'neurostrata_get_memory',
                memory_type: 'memory'
            };
            const stub = wsMakeStub(node);
            if (stub === null)
                continue;
            pointers.push(stub.pointer);
            additions.push(stub);
        }
    }
    else {
        const sha = wsSha(normalized);
        const pointer = `[GCStub text:${sha} | bytes=${Buffer.byteLength(normalized)} | expand:none]`;
        const stub = {
            id: `text:${sha}`,
            kind: 'recall_text',
            pointer,
            byte_cost: Buffer.byteLength(`${pointer}\n`),
            last_touched_turn: state.turn_seq,
            governing_ids: []
        };
        pointers.push(pointer);
        additions.push(stub);
    }
    if (pointers.length === 0)
        return { text: block, changed: false };
    for (const stub of additions)
        state.evicted_stubs = [
            ...state.evicted_stubs.filter((entry) => entry.id !== stub.id),
            stub
        ];
    return { text: [...pointers, ''].join('\n'), changed: true };
}
function wsHeaderValue(value, maxBytes) {
    const text = typeof value === 'string' ? value : '';
    const clean = text.replace(CONTROL_CHARS, '');
    const escaped = wsEscapeFrameToken(clean || '-');
    // maxBytes bounds the rendered value. Escaping expands a token up to 3x, so
    // a value that fits raw can still overflow once escaped and eat the handoff
    // reserve. Such a value keeps a stable SHA-256 identity instead, clamped to
    // the caller's byte budget so a status slot never exceeds its documented cap.
    if (Buffer.byteLength(escaped) > maxBytes) {
        const hash = wsSha(clean);
        return Buffer.byteLength(hash) <= maxBytes
            ? hash
            : wsTruncateUtf8(hash, maxBytes);
    }
    return escaped;
}
function wsRenderNodeLine(node, collection, summary = node.summary) {
    const prefix = collection === 'roots' ? 'Root' : 'Young';
    return `[${prefix}] ${wsEscapeFrameToken(node.id)} | ${wsEscapeFrameToken(summary)} | expand:${wsEscapeFrameToken(node.expand_tool)}\n`;
}
function wsFitNodeLine(node, collection, available) {
    const full = wsRenderNodeLine(node, collection);
    if (Buffer.byteLength(full) <= available)
        return { line: full, node };
    if (IMMORTAL_KINDS.has(node.kind))
        return null;
    const fixed = Buffer.byteLength(wsRenderNodeLine(node, collection, ''));
    if (fixed >= available)
        return null;
    const summary = wsTruncateUtf8(node.summary, available - fixed);
    if (summary === '')
        return null;
    const shortened = { ...node, summary };
    shortened.byte_cost = Buffer.byteLength(wsCanonicalNodeLine(shortened, collection));
    return { line: wsRenderNodeLine(shortened, collection), node: shortened };
}
function wsGoldenProjection(node, summary) {
    return `  - ${wsEscapeFrameToken(node.id)} | ${wsEscapeFrameToken(summary)}\n`;
}
/** Truncate escaped text without cutting a `%XX` escape or a UTF-8 char. */
function wsTruncateEscapedToken(text, maxBytes) {
    let out = wsTruncateUtf8(text, maxBytes);
    // Trimming a partial `%XX` can expose another one ("%%2" -> "%"), so
    // repeat until the tail is not a partial escape (F0228).
    while (true) {
        const lastPercent = out.lastIndexOf('%');
        if (lastPercent === -1 || out.length - lastPercent >= 3)
            return out;
        out = out.slice(0, lastPercent);
    }
}
/** The handoff note the session file carries, as the first context line. */
// prettier-ignore
function wsHandoffLine(activeSession, maxBytes = WORKING_SET_SUMMARY_MAX_BYTES) {
    const note = wsNormalizedText(asString(activeSession.handoff_note) ?? '').trim();
    if (note === '')
        return '';
    // J-9: escape frame tokens like other frame lines; cap escaped form (escaping expands up to 3x).
    return `[NeuroStrata Handoff] ${wsTruncateEscapedToken(wsEscapeFrameToken(note), maxBytes)}\n`;
}
/** Render one bounded, marker-safe frame; state nodes are never demoted here.
 *  The Golden Rules are a block of their own, never part of it. */
export function renderWorkingSetFrame(state, activeSession, 
/** @deprecated Without effect: a frame holds no rules. */
_options) {
    const close = `${WORKING_SET_FRAME_CLOSE}\n`;
    const header = `${WORKING_SET_FRAME_OPEN} Namespace: ${wsHeaderValue(activeSession.namespace ?? state.namespace, 128)} | Active Task: ${wsHeaderValue(activeSession.task_id ?? activeSession.active_task_id, 128)} [${wsHeaderValue(activeSession.status, 32)}] | Epoch: ${state.epoch} | Turn: ${state.turn_seq}\n`;
    const handoff = wsHandoffLine(activeSession);
    const workingHeading = WORKING_SET_HEADING;
    const roots = [...state.roots].sort((a, b) => wsNodeCompare(a, b, wsNodeTier(a, 'roots'), wsNodeTier(b, 'roots')));
    const young = [...state.young_gen].sort((a, b) => wsNodeCompare(a, b, 'YoungGen', 'YoungGen'));
    const taskHeaders = roots
        .filter((node) => node.kind === 'task_header')
        .map((node) => wsRenderNodeLine(node, 'roots'));
    const taskHeaderBytes = taskHeaders.reduce((sum, line) => sum + Buffer.byteLength(line), 0);
    const baseBytes = Buffer.byteLength(header + handoff + workingHeading + close);
    const workingLines = [...taskHeaders];
    const candidates = [
        ...roots
            .filter((node) => !IMMORTAL_KINDS.has(node.kind))
            .map((node) => ({
            line: wsRenderNodeLine(node, 'roots'),
            node,
            collection: 'roots'
        })),
        ...young.map((node) => ({
            line: wsRenderNodeLine(node, 'young_gen'),
            node,
            collection: 'young_gen'
        })),
        ...[...state.evicted_stubs]
            .sort(wsStubCompare)
            .map((stub) => ({ line: `[Stub] ${stub.pointer}\n` })),
        ...[...state.tool_output_stubs]
            .sort(wsToolCompare)
            .map((stub) => ({ line: `[ToolStub] ${stub.pointer}\n` }))
    ];
    let used = baseBytes + taskHeaderBytes;
    for (const candidate of candidates) {
        // baseBytes already carries the frame close: charging it again per
        // candidate would defer a line that exactly fits the budget.
        const available = WORKING_SET_MAX_FRAME_BYTES - used;
        if (available <= 0)
            break;
        if (candidate.node && candidate.collection) {
            const fitted = wsFitNodeLine(candidate.node, candidate.collection, available);
            if (fitted) {
                workingLines.push(fitted.line);
                used += Buffer.byteLength(fitted.line);
            }
        }
        else if (Buffer.byteLength(candidate.line) <= available) {
            workingLines.push(candidate.line);
            used += Buffer.byteLength(candidate.line);
        }
    }
    // When the task headers alone overflow the frame they are dropped for this
    // frame.
    const text = baseBytes + taskHeaderBytes > WORKING_SET_MAX_FRAME_BYTES
        ? `${WORKING_SET_FRAME_OPEN}\n${handoff}${workingHeading}${close}`
        : header + handoff + workingHeading + workingLines.join('') + close;
    return {
        text,
        usedBytes: Buffer.byteLength(text),
        fingerprint: wsSha(text),
        goldenFingerprint: '',
        goldenBranch: 'none'
    };
}
/** One id in a Not Shown manifest: comma and pipe are manifest delimiters, escaped with frame tokens. */
// prettier-ignore
function wsEscapeManifestId(value) {
    return value.replace(/[%[\]\r\n,|]/gu, (char) => `%${Buffer.from(char).toString('hex').toUpperCase()}`);
}
const WS_RULES_NOT_SHOWN_TAG = '[NeuroStrata Golden Rules Not Shown]';
/** Left-out Golden Rule pointer: snapshot returns every rule whole (id alone doesn't identify namespace). */
const WS_RULES_EXPAND_TOOL = 'neurostrata_get_snapshot';
/** Names Golden Rules a block does not show whole. `count` may exceed the ids
 *  given; the ids are bounded by GOLDEN_RULES_NOT_SHOWN_IDS_MAX_BYTES. */
function wsRulesNotShownLine(ids, count, how = `expand:${WS_RULES_EXPAND_TOOL}`) {
    const tokens = [];
    for (const id of ids.slice(0, count)) {
        const token = wsEscapeManifestId(id);
        // Room for the marker, so that a capped manifest stays inside the cap.
        const suffix = tokens.length < count - 1 ? ',...' : '';
        if (Buffer.byteLength([...tokens, token].join(',') + suffix) >
            GOLDEN_RULES_NOT_SHOWN_IDS_MAX_BYTES)
            break;
        tokens.push(token);
    }
    if (tokens.length < count)
        tokens.push('...');
    return `${WS_RULES_NOT_SHOWN_TAG} count=${count} | ids:${tokens.join(',')} | ${how}\n`;
}
/** Tier 2: volatile task/roots/young/edges/stubs; never invalidates tier 0.
 *  The Golden Rules are a block of their own, outside this budget. */
export function renderWorkingSetDeltaFrame(state, activeSession, 
/** `omitImmortalRules` is deprecated and without effect. */
options) {
    const parent = wsRecord(activeSession) ?? {};
    const close = `${WORKING_SET_FRAME_CLOSE}\n`;
    const header = `${WORKING_SET_FRAME_OPEN} Namespace: ${wsHeaderValue(parent.namespace ?? state.namespace, 128)} | Active Task: ${wsHeaderValue(parent.task_id ?? parent.active_task_id, 128)} [${wsHeaderValue(parent.status, 32)}] | Epoch: ${state.epoch} | Turn: ${state.turn_seq}\n`;
    const handoff = wsHandoffLine(parent);
    const budget = Math.min(wsU32(options?.maxBytes)
        ? options.maxBytes
        : WORKING_SET_MAX_FRAME_BYTES, WORKING_SET_MAX_FRAME_BYTES);
    const workingHeading = WORKING_SET_HEADING;
    const candidates = [
        ...state.roots
            .filter((node) => !IMMORTAL_KINDS.has(node.kind))
            .map((node) => wsRenderNodeLine(node, 'roots')),
        ...state.young_gen.map((node) => wsRenderNodeLine(node, 'young_gen')),
        ...[...state.edges]
            .sort(wsEdgeCompare)
            .map((edge) => `[Edge] ${wsEscapeFrameToken(edge.from)} -${edge.kind}-> ${wsEscapeFrameToken(edge.to)}\n`),
        ...[...state.evicted_stubs]
            .sort(wsStubCompare)
            .map((stub) => `[Stub] ${stub.pointer}\n`),
        ...[...state.tool_output_stubs]
            .sort((a, b) => wsToolCompare(a, b))
            .map((stub) => `[ToolStub] ${stub.pointer}\n`)
    ];
    // The base already carries the frame close: charging it again per
    // candidate would defer a line that exactly fits the budget.
    let used = Buffer.byteLength(header + handoff + workingHeading + close);
    const workingLines = [];
    for (const line of candidates) {
        if (used + Buffer.byteLength(line) > budget)
            continue;
        workingLines.push(line);
        used += Buffer.byteLength(line);
    }
    let text = header + handoff + workingHeading + workingLines.join('') + close;
    if (Buffer.byteLength(text) > budget) {
        // Oversize fallback: the working lines are what get dropped. The task
        // header and the handoff keep their documented share:
        // keep as much of the handoff as the budget leaves instead of dropping
        // it whole.
        const fixed = header + workingHeading + close;
        const handoffPrefix = '[NeuroStrata Handoff] ';
        const room = budget - Buffer.byteLength(fixed) - Buffer.byteLength(handoffPrefix) - 1;
        const keptHandoff = room > 0 ? wsHandoffLine(parent, room) : '';
        text = header + keptHandoff + workingHeading + close;
        if (Buffer.byteLength(text) > budget)
            text = wsTruncateUtf8(fixed, budget);
    }
    return { text, usedBytes: Buffer.byteLength(text), fingerprint: wsSha(text) };
}
/** Deterministic compaction checkpoint; replaces a lossy host LLM summary. It
 *  carries no Golden Rules: a copy here would outlive a correction, and the
 *  next model call brings the current list. */
// prettier-ignore
export function renderWorkingSetCompactionSummary(state, activeSession) {
    const parent = wsRecord(activeSession) ?? {};
    const lines = [
        `[Task] ${asString(parent.task_id ?? parent.active_task_id) ?? '-'} ${asString(parent.status) ?? '-'}`,
        `[Roots] ${state.roots.filter((node) => !IMMORTAL_KINDS.has(node.kind)).map((node) => node.id).join(',')}`,
        `[Edges] ${state.edges.map((edge) => `${edge.from} -${edge.kind}-> ${edge.to}`).join(',')}`,
        `[Restore] stubs=${state.evicted_stubs.length + state.tool_output_stubs.length} heap=LadybugDB`
    ];
    return ['[NeuroStrata Compaction Summary]', wsTruncateUtf8(lines.join('\n'), WORKING_SET_SUMMARY_MAX_BYTES), WORKING_SET_FRAME_CLOSE].join('\n');
}
function wsPartText(value) {
    if (typeof value === 'string')
        return value;
    const rec = wsRecord(value);
    return typeof rec?.text === 'string' ? rec.text : '';
}
function wsMessageText(value) {
    const direct = wsPartText(value);
    if (direct !== '')
        return direct;
    const rec = wsRecord(value);
    const content = rec?.content;
    if (typeof content === 'string')
        return content;
    if (Array.isArray(content))
        return content.map((part) => wsPartText(part)).join('\n');
    return '';
}
/**
 * A user message in the host's own shape. OpenCode v2 hands the context hook
 * message objects whose class has a static `user(text)` factory and whose
 * content is a list of parts; it maps over that list, so a bare string or a
 * `{ role, content: string }` record crashes the session. Hosts whose
 * messages carry string content get a string-content message.
 */
function wsUserMessage(messages, text) {
    for (const message of messages) {
        const ctor = message?.constructor;
        if (ctor && ctor !== Object && typeof ctor.user === 'function')
            return ctor.user(text);
    }
    return typeof wsRecord(messages[0])?.content === 'string'
        ? { role: 'user', content: text }
        : { role: 'user', content: [{ type: 'text', text }] };
}
function wsMessageIsProtected(value) {
    const rec = wsRecord(value);
    if (rec?.role === 'system' || rec?.role === 'developer')
        return true;
    const text = wsMessageText(value);
    return (text.includes(WORKING_SET_TIER0_OPEN) ||
        text.includes(WORKING_SET_TIER0_CLOSE) ||
        text.includes(WORKING_SET_FRAME_OPEN));
}
/** Tier 1: fold pre-frontier history into stride-stable deterministic stubs. */
export function projectWorkingSetMessages(messages, state, options) {
    if (!Array.isArray(messages))
        return { messages, quantizedFrontier: 0, foldedCount: 0 };
    const hotTailCount = wsU32(options?.hotTailCount)
        ? options.hotTailCount
        : WORKING_SET_HOT_TAIL_MESSAGES;
    const stride = wsU32(options?.stride)
        ? options.stride
        : WORKING_SET_STRIDE_MESSAGES;
    const frontier = computeWorkingSetQuantizedFrontier(messages.length, hotTailCount, stride);
    if (frontier === 0)
        return { messages: [...messages], quantizedFrontier: 0, foldedCount: 0 };
    const roots = state.roots.length;
    const stubs = state.evicted_stubs.length + state.tool_output_stubs.length;
    const projected = [];
    for (let start = 0; start < frontier; start += stride) {
        const end = Math.min(start + stride, frontier);
        let folded = 0;
        const retained = [];
        for (let index = start; index < end; index++) {
            if (wsMessageIsProtected(messages[index]))
                retained.push(messages[index]);
            else
                folded++;
        }
        if (folded > 0)
            projected.push(wsUserMessage(messages, `${WORKING_SET_STRIDE_MARKER}${start}..${end}] folded_messages=${folded} | heap=LadybugDB | working_set_roots=${roots} | stubs=${stubs}`));
        projected.push(...retained);
    }
    return {
        messages: [...projected, ...messages.slice(frontier)],
        quantizedFrontier: frontier,
        foldedCount: frontier
    };
}
/**
 * The plugin replaces only the blocks it added. It knows them by a tag
 * outside their text: `metadata.neurostrata` on the system part and the id
 * `neurostrata-frame` on the message. The tag stays when a host copies or
 * reloads its lists with these fields, so a new block replaces the old one
 * instead of adding another. Text that only looks like a block has no tag
 * and is never changed.
 */
const WS_OWN_PART_KEY = 'neurostrata';
const WS_OWN_MESSAGE_ID = 'neurostrata-frame';
function wsIsOwnPart(value) {
    return wsRecord(wsRecord(value)?.metadata)?.[WS_OWN_PART_KEY] === true;
}
function wsIsOwnMessage(value) {
    return (wsRecord(value)?.id === WS_OWN_MESSAGE_ID &&
        wsMessageText(value).startsWith(WORKING_SET_FRAME_OPEN));
}
function wsOwnPart(text) {
    return { type: 'text', text, metadata: { [WS_OWN_PART_KEY]: true } };
}
/** Append a system part of the plugin's own, or replace the one added before.
 *  `marker` starts its text; without it the text is a Golden Rules block. */
export function upsertWorkingSetSystemPrefix(system, text, marker = WORKING_SET_TIER0_OPEN) {
    if (!Array.isArray(system))
        return false;
    if (marker === WORKING_SET_TIER0_OPEN)
        return upsertRulesPart(system, text);
    const own = system.findIndex((value) => wsIsOwnPart(value) && wsPartText(value).startsWith(marker));
    if (own === -1)
        system.push(wsOwnPart(text));
    else if (wsPartText(system[own]) === text)
        return false;
    else
        system[own] = wsOwnPart(text);
    return true;
}
/** The rules block in a host's system list. A part the plugin did not tag is
 *  its own only when it is nothing but complete blocks (an older plugin added
 *  it so); a block quoted inside host text is the host's. */
function upsertRulesPart(system, block) {
    let placed = false;
    let changed = false;
    for (let i = 0; i < system.length; i++) {
        const old = wsPartText(system[i]);
        const rest = wsReplaceRulesBlock(old, '');
        const tagged = wsIsOwnPart(system[i]);
        if (!rest.found || (!tagged && rest.text.trim() !== ''))
            continue;
        const text = placed ? rest.text : wsReplaceRulesBlock(old, block).text;
        placed = true;
        if (tagged && text === old)
            continue;
        changed = true;
        if (text.trim() === '')
            system.splice(i--, 1);
        else
            system[i] = wsOwnPart(text);
    }
    if (placed || block === '')
        return changed;
    system.push(wsOwnPart(block));
    return true;
}
/** Put the one volatile delta last, without touching the host's messages. */
export function upsertWorkingSetMessageTailDelta(messages, deltaText) {
    if (!Array.isArray(messages))
        return false;
    const taggedIndex = messages.findIndex(wsIsOwnMessage);
    if (taggedIndex !== -1 &&
        taggedIndex === messages.length - 1 &&
        wsMessageText(messages[taggedIndex]) === deltaText)
        return false;
    const message = Object.assign(wsUserMessage(messages, deltaText), {
        id: WS_OWN_MESSAGE_ID
    });
    // Replace only the tagged own frame; untagged frame-shaped text could be user input.
    if (taggedIndex !== -1)
        messages.splice(taggedIndex, 1);
    messages.push(message);
    return true;
}
/** Puts `block` in place of the first complete block between `open` and
 *  `close` and removes any further one. Only whole marker lines bound a block
 *  (a frame's first line goes on after its marker), and it starts at the last
 *  opening one before its end, so host text after a stray opening marker is
 *  never taken with it. */
function wsReplaceOwnBlocks(text, open, close, block) {
    let out = '';
    let copied = 0;
    let found = false;
    let from = 0;
    for (;;) {
        const closeAt = text.indexOf(close, from);
        if (closeAt === -1)
            break;
        const openIn = text.slice(from, closeAt).lastIndexOf(open);
        const openAt = from + openIn;
        from = closeAt + close.length;
        const lineEnd = /^(?:\r?\n|$)/u.exec(text.slice(from, from + 2));
        if (openIn === -1 || !lineEnd || text[closeAt - 1] !== '\n')
            continue;
        if (openAt > 0 && text[openAt - 1] !== '\n')
            continue;
        if (open === WORKING_SET_TIER0_OPEN &&
            !/^\r?\n/u.test(text.slice(openAt + open.length, closeAt)))
            continue;
        out += text.slice(copied, openAt);
        // The block ends as the one before it did, so an unchanged one is
        // recognized after a host trimmed it.
        if (!found && block !== '')
            out += block.replace(/\n$/u, '') + lineEnd[0];
        found = true;
        from += lineEnd[0].length;
        copied = from;
    }
    return { text: out + text.slice(copied), found };
}
function wsReplaceRulesBlock(text, block) {
    return wsReplaceOwnBlocks(text, WORKING_SET_TIER0_OPEN, WORKING_SET_TIER0_CLOSE, block);
}
/** Upserts one block using context[], content, then additionalContext; an
 *  empty block removes the one that is there. */
function wsUpsertOwnBlock(sink, open, close, block) {
    const rec = wsRecord(sink);
    if (!rec)
        return false;
    if (Array.isArray(rec.context)) {
        const before = rec.context;
        const kept = [];
        let placed = false;
        for (const value of before) {
            if (typeof value !== 'string') {
                kept.push(value);
                continue;
            }
            const next = wsReplaceOwnBlocks(value, open, close, placed ? '' : block);
            if (next.found)
                placed = true;
            if (!next.found || next.text !== '')
                kept.push(next.text);
        }
        if (!placed && block !== '')
            kept.unshift(block);
        if (kept.length === before.length &&
            kept.every((value, i) => value === before[i]))
            return false;
        rec.context = kept;
        return true;
    }
    for (const key of ['content', 'additionalContext']) {
        const old = rec[key];
        if (typeof old !== 'string')
            continue;
        const replaced = wsReplaceOwnBlocks(old, open, close, block);
        const next = replaced.found ? replaced.text : `${block}${old}`;
        if (next === old)
            return false;
        rec[key] = next;
        return true;
    }
    return false;
}
/** Upsert one mutable frame using context[], content, then additionalContext. */
export function upsertWorkingSetFrame(sink, frame) {
    return wsUpsertOwnBlock(sink, WORKING_SET_FRAME_OPEN, WORKING_SET_FRAME_CLOSE, frame);
}
/** Puts the Golden Rules block into a sink: a system list, or an object with
 *  one, or with context[], content or additionalContext. Replaces only a
 *  complete block between our own rules markers; an empty block removes it. */
export function upsertRulesBlock(sink, block) {
    const system = Array.isArray(sink) ? sink : wsRecord(sink)?.system;
    if (Array.isArray(system))
        return upsertRulesPart(system, block);
    return wsUpsertOwnBlock(sink, WORKING_SET_TIER0_OPEN, WORKING_SET_TIER0_CLOSE, block);
}
/** Whether a rendered frame without rules says anything besides its header:
 *  an active task there, or any line of its own. */
export function workingSetFrameHasContent(frame) {
    const [header, ...lines] = frame.trimEnd().split('\n');
    // The header escapes brackets in its values, so none can pass for this.
    if (header.includes('| Active Task: ') &&
        !header.includes('| Active Task: - ['))
        return true;
    return lines.some((line) => line !== WORKING_SET_HEADING.trimEnd() && line !== WORKING_SET_FRAME_CLOSE);
}
/** Brings the frame in a sink up to date: a changed frame goes in, an earlier
 *  one of ours is replaced, or removed when there is nothing to show, so that
 *  no finished task stays. An unchanged frame is not added to a sink without
 *  one. */
export function deliverWorkingSetFrame(sink, frame, changed) {
    if (!workingSetFrameHasContent(frame))
        return upsertWorkingSetFrame(sink, '');
    if (!changed) {
        const rec = wsRecord(sink);
        const texts = Array.isArray(rec?.context)
            ? rec.context
            : [rec?.content, rec?.additionalContext];
        const holdsFrame = texts.some((text) => typeof text === 'string' &&
            wsReplaceOwnBlocks(text, WORKING_SET_FRAME_OPEN, WORKING_SET_FRAME_CLOSE, '').found);
        if (!holdsFrame)
            return false;
    }
    return upsertWorkingSetFrame(sink, frame);
}
function wsActiveParent(scope) {
    const loaded = wsReadParent(scope);
    return loaded.status === 'valid' && loaded.parent
        ? sessionOwnParent(loaded.parent, scope.sessionId)
        : {};
}
/**
 * active_session.json is one file per project folder, and its top-level task
 * fields name the latest claim there, whichever session made it. The daemon
 * also keeps each session's own claim under `sessions` (keyed by the claim's
 * session id). A session with its own entry sees that task; a session without
 * one fails closed when the file carries the per-session map, because the
 * top-level task may belong to another session (#517). A file without the map
 * (an older daemon) keeps the top-level task, as before the map existed.
 */
export function sessionOwnParent(parent, sessionId) {
    const own = sessionOwnClaim(parent, sessionId);
    if (own) {
        const view = {
            ...parent,
            task_id: own.taskId,
            status: own.status ?? 'in_progress',
            session_id: sessionId
        };
        delete view.active_task_id;
        // The saved task block and handoff note belong to the top-level task.
        if (asString(parent.task_id ?? parent.active_task_id) !== own.taskId) {
            delete view.subagent_prompt_injection;
            delete view.handoff_note;
        }
        return view;
    }
    // No own entry. The per-session map is authoritative: another session's
    // top-level task must not surface (fail closed). A file without the map
    // (an older daemon) keeps the top-level task.
    if (hasSessionsMap(parent)) {
        const view = { ...parent };
        delete view.task_id;
        delete view.active_task_id;
        delete view.status;
        delete view.subagent_prompt_injection;
        delete view.handoff_note;
        delete view.session_id;
        return view;
    }
    return parent;
}
/** Whether the file carries the daemon's per-session `sessions` map. */
function hasSessionsMap(parent) {
    const sessions = parent?.sessions;
    return (typeof sessions === 'object' &&
        sessions !== null &&
        !Array.isArray(sessions));
}
/** This session's own entry in the session file's `sessions` map, if any. */
function sessionOwnClaim(parent, sessionId) {
    if (!sessionId)
        return undefined;
    const sessions = asRecord(parent?.sessions);
    if (Array.isArray(sessions) || !Object.hasOwn(sessions, sessionId))
        return undefined;
    const entry = asRecord(sessions[sessionId]);
    const taskId = asString(entry.task_id);
    return taskId ? { taskId, status: asString(entry.status) } : undefined;
}
function isSyntheticFallbackEventId(eventId) {
    // The producer template is `<harness>:<event>:fallback:<16-hex sha256>`
    // (plugins/opencode/cli-hook.mjs). Anchor the marker to that segment AND
    // validate the whole shape: an id that merely resembles the template is a
    // host id, and must be recorded like any other.
    if (typeof eventId !== 'string')
        return false;
    const parts = eventId.split(':');
    return (parts.length === 4 &&
        parts[0] !== '' &&
        parts[1] !== '' &&
        parts[2] === 'fallback' &&
        /^[0-9a-f]{16}$/.test(parts[3]));
}
function wsRememberEvent(state, eventId) {
    if (!eventId || !wsText(eventId, 256) || isSyntheticFallbackEventId(eventId))
        return true;
    if (state.recent_event_ids.includes(eventId))
        return false;
    state.recent_event_ids = [eventId, ...state.recent_event_ids].slice(0, WORKING_SET_MAX_EVENT_IDS);
    return true;
}
function wsSeedActive(state, parent) {
    const taskId = asString(parent.task_id ?? parent.active_task_id);
    if (!taskId || !wsText(taskId, 1024))
        return;
    const id = `task:${taskId}`;
    if (state.roots.some((node) => node.id === id))
        return;
    const node = wsTouchNode({ id, kind: 'task_header' }, state.turn_seq, '');
    if (node)
        state.roots.push(node);
}
export function wsSyncBridges(state, parent) {
    if (!Array.isArray(parent.conceptual_bridges))
        return;
    for (const value of parent.conceptual_bridges.slice(0, 4)) {
        const bridge = wsRecord(value);
        const target = typeof value === 'string'
            ? value.trim()
            : asString(bridge?.target_id ?? bridge?.id);
        if (!target)
            continue;
        const id = target.startsWith('bridge:') ? target : `bridge:${target}`;
        if (state.young_gen.some((node) => node.id === id) ||
            state.evicted_stubs.some((stub) => stub.id === id) ||
            state.roots.some((node) => node.id === id))
            continue;
        const summary = typeof value === 'string'
            ? value.trim()
            : (asString(bridge?.target_summary ?? bridge?.content) ?? target);
        const node = wsTouchNode({ id, kind: 'conceptual_bridge', memoryId: target }, state.turn_seq, '');
        if (!node)
            continue;
        node.summary = wsTruncateUtf8(summary, WORKING_SET_SUMMARY_MAX_BYTES);
        node.byte_cost = Buffer.byteLength(wsCanonicalNodeLine(node, 'young_gen'));
        state.young_gen.push(node);
    }
}
async function wsExpansion(request) {
    if (!mcpClient)
        return null;
    try {
        const text = await mcpClient.callTool(request.expandTool, request.input);
        const body = wsRecord(JSON.parse(text));
        const value = wsRecord(body?.memory) ?? wsRecord(body?.node) ?? body;
        if (!value)
            return null;
        const id = asString(value.id);
        const kind = asString(value.kind);
        if (!id || !kind || !NODE_KINDS.has(kind) || kind === 'recall_text')
            return null;
        const summary = asString(value.summary) ?? asString(value.content) ?? id;
        const collection = IMMORTAL_KINDS.has(kind) || PINNED_KINDS.has(kind) ? 'roots' : 'young_gen';
        const expand_tool = kind === 'file' || kind === 'symbol'
            ? 'neurostrata_memories_for_file'
            : kind === 'task_header'
                ? 'neurostrata_get_snapshot'
                : kind === 'ast_summary' || kind === 'conceptual_bridge'
                    ? 'neurostrata_related'
                    : 'neurostrata_get_memory';
        const node = {
            id,
            kind,
            label: wsTruncateUtf8(asString(value.label) ?? id, 128),
            summary: wsTruncateUtf8(summary, WORKING_SET_SUMMARY_MAX_BYTES),
            governing_ids: wsGoverningIds(Array.isArray(value.governing_ids)
                ? value.governing_ids
                : []) ?? [],
            byte_cost: 1,
            last_touched_turn: 0,
            expand_tool,
            ...(typeof value.path === 'string' ? { path: value.path } : {}),
            ...(typeof value.symbol === 'string' ? { symbol: value.symbol } : {}),
            ...(typeof value.memory_type === 'string'
                ? { memory_type: value.memory_type }
                : {})
        };
        node.byte_cost = Buffer.byteLength(wsCanonicalNodeLine(node, collection));
        return wsValidateNode(node, collection);
    }
    catch {
        return null;
    }
}
function wsFinalize(state, parent) {
    wsSeedActive(state, parent);
    wsSyncBridges(state, parent);
    const swept = sweepWorkingSet(state);
    const rendered = renderWorkingSetFrame(swept, parent);
    swept.used_frame_bytes = rendered.usedBytes;
    swept.frame_fingerprint = rendered.fingerprint;
    return { state: swept, frame: rendered.text, ...rendered };
}
/** Observe or advance one native turn, deduplicating native event/turn identity. */
export async function runWorkingSetTurnBoundary(scopeInput, eventId, turnId, preserveFingerprints = false) {
    const scope = wsScope(scopeInput);
    if (!scope)
        return { frame: '', fingerprint: wsEmptyFingerprint(), changed: false };
    const before = await loadWorkingSet(scope);
    const parent = wsActiveParent(scope);
    const state = before;
    // A synthetic fallback id is deliberately not recorded by wsRememberEvent
    // (it is not a stable event identity), so it must not open a turn either:
    // a repeated fallback id would otherwise advance the turn on every call.
    const boundaryEventId = isSyntheticFallbackEventId(eventId)
        ? undefined
        : eventId;
    if (!wsRememberEvent(state, boundaryEventId)) {
        const rendered = renderWorkingSetFrame(state, parent);
        return {
            frame: rendered.text,
            fingerprint: rendered.fingerprint,
            changed: false,
            duplicateEvent: true
        };
    }
    const hasTurnId = !!turnId && wsText(turnId, 128);
    const newTurn = hasTurnId && turnId !== state.active_turn_id;
    if (hasTurnId ? !newTurn : !boundaryEventId) {
        if (boundaryEventId) {
            await persistWorkingSet(scope, state);
        }
        const rendered = renderWorkingSetFrame(state, parent);
        return {
            frame: rendered.text,
            fingerprint: rendered.fingerprint,
            changed: false
        };
    }
    const advanced = await advanceWorkingSetTurn(state, scope.namespace, scope.sessionId, scope.projectRoot, [], wsExpansion);
    advanced.active_turn_id = newTurn ? turnId : advanced.active_turn_id;
    const final = wsFinalize(advanced, parent);
    const changedBeforePreserve = final.fingerprint !== before.frame_fingerprint ||
        final.state.turn_seq !== before.turn_seq;
    if (!preserveFingerprints) {
        if (before.last_injected_fingerprint !== wsEmptyFingerprint() &&
            renderWorkingSetFrame({ ...final.state, turn_seq: before.turn_seq }, parent).fingerprint === before.last_injected_fingerprint) {
            final.state.last_injected_fingerprint = final.fingerprint;
            rememberWorkingSetInjection(scope, final.fingerprint);
        }
    }
    else {
        // #668: a native Stop must leave both fingerprints unchanged so the next
        // tool reply still detects the frame as uninjected. The byte count belongs
        // to the mark, so it is restored with it: the returned identity is the one
        // actually persisted (F0531).
        final.state.frame_fingerprint = before.frame_fingerprint;
        final.state.last_injected_fingerprint = before.last_injected_fingerprint;
        final.state.used_frame_bytes = before.used_frame_bytes;
    }
    // A hook's Stop shows nothing, so with nothing to save it writes nothing.
    if (!preserveFingerprints || !wsLeavesSlotAlone(scope, final.frame))
        await persistWorkingSet(scope, final.state);
    if (preserveFingerprints)
        return {
            // Nothing was delivered: return the persisted identity, not the
            // advanced one, so a caller can never mark as sent what the file
            // does not record.
            frame: '',
            fingerprint: final.state.frame_fingerprint,
            changed: false
        };
    return {
        frame: final.frame,
        fingerprint: final.fingerprint,
        changed: changedBeforePreserve
    };
}
async function runWorkingSetContextCycleInternal(scopeInput, markInjected) {
    const scope = wsScope(scopeInput);
    if (!scope)
        return {
            frame: '',
            fingerprint: wsEmptyFingerprint(),
            changed: false,
            hadOwnState: false
        };
    // Read before loading: the load may adopt an older epoch of this same
    // session, but a record another session left is never folded.
    const hadOwnState = wsHasOwnPersistedState(scope);
    const state = await loadWorkingSet(scope);
    const parent = wsActiveParent(scope);
    const final = wsFinalize(state, parent);
    const remembered = workingSetInjectionFingerprints.get(workingSetInjectionKey(scope));
    const changed = final.fingerprint !== state.frame_fingerprint ||
        (final.fingerprint !== state.last_injected_fingerprint &&
            final.fingerprint !== remembered);
    if (!changed)
        return {
            frame: final.frame,
            fingerprint: final.fingerprint,
            changed: false,
            hadOwnState
        };
    // A call with nothing to show does not take the shared slot: another
    // session's working set may be in it.
    if (!hadOwnState && !workingSetFrameHasContent(final.frame))
        return {
            frame: final.frame,
            fingerprint: final.fingerprint,
            changed: false,
            hadOwnState
        };
    if (markInjected)
        final.state.last_injected_fingerprint = final.fingerprint;
    await persistWorkingSet(scope, final.state);
    return {
        frame: final.frame,
        fingerprint: final.fingerprint,
        changed: true,
        hadOwnState
    };
}
/** Render current state without advancing turns or marking touches. */
export async function runWorkingSetContextCycle(scopeInput, eventId, 
/** False when the frame may not be shown: `workingSetInjection` marks it. */
markShown = true) {
    return runWorkingSetContextCycleInternal(scopeInput, markShown);
}
/** Linear, bounded extraction of explicit prompt anchors (no model parsing). */
function wsPromptAnchors(promptText, projectRoot) {
    if (typeof promptText !== 'string' || promptText.length > 16384)
        return [];
    const tokens = [];
    let token = '';
    for (const char of promptText) {
        const split = /\s/u.test(char) ||
            char === '`' ||
            char === '"' ||
            char === "'" ||
            char === '(' ||
            char === ')' ||
            char === ',' ||
            char === ';';
        if (split) {
            if (token !== '') {
                tokens.push(token);
                token = '';
            }
        }
        else
            token += char;
        if (tokens.length >= 64)
            break;
    }
    if (token !== '' && tokens.length < 64)
        tokens.push(token);
    const touches = new Map();
    const add = (touch) => {
        if (touch && wsText(touch.id, 1024) && !touches.has(touch.id))
            touches.set(touch.id, touch);
    };
    for (const raw of tokens) {
        let value = raw;
        while (value.length > 0 && '.,[]{}<>'.includes(value[0]))
            value = value.slice(1);
        while (value.length > 0 && '.,[]{}<>:'.includes(value[value.length - 1]))
            value = value.slice(0, -1);
        if (value.startsWith('mem:')) {
            add({ id: value, kind: 'memory', memoryId: value.slice(4) });
            continue;
        }
        if (value.startsWith('path:') || value.startsWith('file:')) {
            const rel = wsNormalizeTouchPath(value.slice(value.indexOf(':') + 1), projectRoot);
            if (rel !== null)
                add({ id: `file:${rel}`, kind: 'file', path: rel });
            continue;
        }
        if (value.startsWith('symbol:')) {
            const body = value.slice(7);
            const hash = body.indexOf('#');
            if (hash > 0) {
                const rel = wsNormalizeTouchPath(body.slice(0, hash), projectRoot);
                const symbol = body.slice(hash + 1);
                if (rel !== null && wsText(symbol, 256, true))
                    add({
                        id: `symbol:${rel}#${symbol}`,
                        kind: 'symbol',
                        path: rel,
                        symbol
                    });
            }
            continue;
        }
        if (value.includes('/') && !value.includes('://')) {
            const rel = wsNormalizeTouchPath(value, projectRoot);
            if (rel !== null)
                add({ id: `file:${rel}`, kind: 'file', path: rel });
        }
    }
    return [...touches.values()].slice(0, 32);
}
/** Pre-turn activation: mark anchors, spread edges, and persist L1 state. */
export async function runWorkingSetPromptCycle(input) {
    const empty = {
        frame: '',
        fingerprint: wsEmptyFingerprint(),
        changed: false,
        activatedIds: []
    };
    const scope = wsScope(input.scope);
    if (!scope)
        return empty;
    const before = await loadWorkingSet(scope);
    if (input.eventId && !wsRememberEvent(before, input.eventId))
        return empty;
    const newTurn = !!input.turnId &&
        wsText(input.turnId, 128) &&
        input.turnId !== before.active_turn_id;
    if (input.turnId && !newTurn)
        return empty;
    const touches = wsPromptAnchors(input.promptText, scope.projectRoot);
    const activation = wsSpreadActivationIds(before, touches.map((touch) => touch.id));
    const state = await advanceWorkingSetTurn(before, scope.namespace, scope.sessionId, scope.projectRoot, touches, wsExpansion);
    if (newTurn)
        state.active_turn_id = input.turnId;
    const parent = wsActiveParent(scope);
    const final = wsFinalize(state, parent);
    const changed = final.fingerprint !== before.frame_fingerprint ||
        final.state.turn_seq !== before.turn_seq;
    if (!wsLeavesSlotAlone(scope, final.frame))
        await persistWorkingSet(scope, final.state);
    return {
        frame: final.frame,
        fingerprint: final.fingerprint,
        changed,
        activatedIds: activation.activatedIds
    };
}
/** Mark deterministic file/symbol/memory touches without advancing the turn. */
export async function markWorkingSetTouches(scopeInput, touched, eventId) {
    const scope = wsScope(scopeInput);
    if (!scope)
        return;
    const state = await loadWorkingSet(scope);
    if (!wsRememberEvent(state, eventId))
        return;
    const parent = wsActiveParent(scope);
    for (const touch of touched) {
        const normPath = touch.path === undefined
            ? null
            : wsNormalizeTouchPath(touch.path, scope.projectRoot);
        const existing = state.roots.find((node) => node.id === touch.id ||
            (normPath !== null &&
                node.kind === touch.kind &&
                node.path === normPath &&
                node.symbol === touch.symbol)) ??
            state.young_gen.find((node) => node.id === touch.id ||
                (normPath !== null &&
                    node.kind === touch.kind &&
                    node.path === normPath &&
                    node.symbol === touch.symbol));
        if (existing) {
            if (existing.kind !== touch.kind)
                continue;
            existing.last_touched_turn = state.turn_seq;
            continue;
        }
        const stubIdx = state.evicted_stubs.findIndex((stub) => stub.id === touch.id ||
            (normPath !== null &&
                stub.kind === touch.kind &&
                stub.path === normPath));
        if (stubIdx !== -1) {
            const prior = state.evicted_stubs[stubIdx];
            if (prior.kind !== touch.kind)
                continue;
            const node = wsTouchNode(touch, state.turn_seq, scope.projectRoot);
            if (!node)
                continue;
            node.governing_ids = [...prior.governing_ids];
            if (prior.memory_type)
                node.memory_type = prior.memory_type;
            const collection = IMMORTAL_KINDS.has(node.kind) || PINNED_KINDS.has(node.kind)
                ? 'roots'
                : 'young_gen';
            node.byte_cost = Buffer.byteLength(wsCanonicalNodeLine(node, collection));
            state.evicted_stubs.splice(stubIdx, 1);
            if (collection === 'roots')
                state.roots.push(node);
            else
                state.young_gen.push(node);
            continue;
        }
        const node = wsTouchNode(touch, state.turn_seq, scope.projectRoot);
        if (!node)
            continue;
        if (IMMORTAL_KINDS.has(node.kind) || PINNED_KINDS.has(node.kind))
            state.roots.push(node);
        else
            state.young_gen.push(node);
    }
    const final = wsFinalize(state, parent);
    if (!wsLeavesSlotAlone(scope, final.frame))
        await persistWorkingSet(scope, final.state);
}
/** Shared tool cycle: observe touches, record the read, and return one frame. */
export async function runWorkingSetToolCycle(input) {
    const scope = wsScope(input.scope);
    if (!scope)
        return {
            frame: '',
            fingerprint: wsEmptyFingerprint(),
            changed: false,
            replacementText: null,
            dehydrated: false
        };
    const current = await loadWorkingSet(scope);
    const beforeInjected = current.last_injected_fingerprint;
    if (input.eventId &&
        wsText(input.eventId, 256) &&
        !isSyntheticFallbackEventId(input.eventId) &&
        current.recent_event_ids.includes(input.eventId)) {
        // A replayed event must not defer a frame the first call left pending:
        // finalize and persist here, and report "changed" from the same
        // not-injected rule the live path uses (F0521).
        const parent = wsActiveParent(scope);
        const final = wsFinalize(current, parent);
        const changed = final.fingerprint !== beforeInjected;
        if (changed && !input.advanceTurn && !input.subagent) {
            final.state.last_injected_fingerprint = final.fingerprint;
            rememberWorkingSetInjection(scope, final.fingerprint);
        }
        if (!wsLeavesSlotAlone(scope, final.frame))
            await persistWorkingSet(scope, final.state);
        return {
            frame: final.frame,
            fingerprint: final.fingerprint,
            changed,
            replacementText: null,
            dehydrated: false
        };
    }
    const args = asRecord(input.toolInput) ?? {};
    const filePath = asString(args.file_path ?? args.filePath ?? args.path ?? args.notebook_path);
    const touched = [];
    if (filePath && isFileTouchTool(input.toolName))
        touched.push({
            id: `file:${filePath.replace(/\\/g, '/')}`,
            kind: 'file',
            path: filePath
        });
    if (input.advanceTurn) {
        const boundary = await runWorkingSetTurnBoundary(scope, input.eventId, input.turnId);
        if (!boundary.duplicateEvent) {
            await markWorkingSetTouches(scope, touched);
        }
    }
    else {
        await markWorkingSetTouches(scope, touched, input.eventId);
    }
    if (!input.isError &&
        input.outputIsText &&
        typeof input.rawText === 'string') {
        await recordReadOutput(scope, input.rawText, input.toolName, filePath ?? null, []);
    }
    const state = await loadWorkingSet(scope);
    const parent = wsActiveParent(scope);
    const final = wsFinalize(state, parent);
    // The send decision is "this frame was never injected", nothing else: a
    // stale frame_fingerprint leg must not resend an already-injected frame
    // (F0471), and an unsent frame must go out even when the frame itself is
    // unchanged from the last render (F0474). wsFinalize has already refreshed
    // frame_fingerprint to this frame, so the stale leg self-heals on persist.
    // The full composite invariant (changed, marks, subagent, sessionStart):
    // docs/extend/harness-plugins.md#composite-delivery-invariant.
    const changed = final.fingerprint !== beforeInjected;
    // A subagent shares its parent's session file: recording the mark here
    // would tell the main agent that its still-owed frame was already sent.
    if (changed && !input.advanceTurn && !input.subagent) {
        final.state.last_injected_fingerprint = final.fingerprint;
        rememberWorkingSetInjection(scope, final.fingerprint);
    }
    if (!wsLeavesSlotAlone(scope, final.frame))
        await persistWorkingSet(scope, final.state);
    return {
        frame: final.frame,
        fingerprint: final.fingerprint,
        changed,
        replacementText: null,
        dehydrated: false
    };
}
/**
 * What a hook appends for the working-set frame: the frame without the Golden
 * Rules (`addHookRules` adds those) at a session start and on a changed cycle.
 * A subagent shares its parent's session id, so with `subagent` nothing is
 * recorded as sent. It never throws: a Stop hook that fails blocks the turn
 * end, so any error falls back to the cycle's own frame.
 */
export async function workingSetInjection(scope, cycle, options) {
    const sessionStart = !!options?.sessionStart;
    if (!cycle.changed && !sessionStart)
        return '';
    try {
        const active = wsScope(scope);
        if (!active)
            return '';
        const state = await loadWorkingSet(active);
        const { text: whole, fingerprint } = renderWorkingSetFrame(state, wsActiveParent(active));
        const { text, owed } = options?.fits
            ? fittingFrame(whole, options.fits, sessionStart)
            : { text: whole, owed: false };
        if (owed) {
            // What an earlier context was shown does not count after a start.
            if (sessionStart && !options?.subagent)
                await persistFrameMarks(active, wsSha(text));
            return text;
        }
        if (!options?.subagent && !wsLeavesSlotAlone(active, text))
            await persistFrameMarks(active, sessionStart || options?.fits ? fingerprint : null, fingerprint);
        return text;
    }
    catch (error) {
        let text = typeof cycle.frame === 'string' ? cycle.frame : '';
        if (options?.fits)
            text = fittingFrame(text, options.fits, sessionStart).text;
        const detail = String(error?.message ?? error ?? 'unknown error')
            .replace(/[\r\n]+/gu, ' ')
            .slice(0, 200);
        console.error(`[NeuroStrata] warning: working-set injection failed (${detail}); ${text ? 'sending the cycle frame' : 'no frame to send'}`);
        return text;
    }
}
/** `frame` without the last lines that `fits` has no room for; empty when none
 *  of its working lines fits. */
function cutFrame(frame, fits) {
    if (fits(frame))
        return frame;
    const lines = frame.trimEnd().split('\n');
    const close = lines.pop();
    const heading = lines.indexOf(WORKING_SET_HEADING.trimEnd());
    while (heading >= 0 && lines.length > heading + 2) {
        lines.pop();
        const text = `${lines.join('\n')}\n${close}\n`;
        if (fits(text))
            return text;
    }
    return '';
}
/** What a hook shows of `frame`: at most what fits a whole hook. When there is
 *  no room for that now, it waits for a hook that has (`owed`), and a session
 *  start or compaction shows the lines that fit meanwhile. */
function fittingFrame(frame, fits, sessionStart) {
    const most = cutFrame(frame, (text) => fits(text, true));
    if (fits(most))
        return { text: most, owed: false };
    return { text: sessionStart ? cutFrame(frame, fits) : '', owed: true };
}
/**
 * Write only the injection fingerprints inside the session file lock, so a
 * parallel hook's roots and touches survive.
 */
export async function persistFrameMarks(scope, last, delivered) {
    const active = wsScope(scope);
    if (active === null)
        return;
    if (isHomeWithoutGit(active.projectRoot)) {
        // `~/.NeuroStrata` belongs to SynapticMesh: nothing is written there, so
        // the mark is lost and the frame may be sent again. Say so instead of
        // letting the frame go out as if it had been recorded (#670 P2-1).
        warnSessionFile(`persistInjectionMarks:home:${active.projectRoot}`, `${active.projectRoot} is the home folder without a project marker; working-set injection marks were not persisted and the frame may be sent again.`);
        return;
    }
    // Synchronous: the write is done before this returns. A false result
    // (lock not acquired, state dir refused, or an invalid state) leaves a
    // sent frame unmarked, so it is named instead of silently retried: the
    // failure mode is a duplicate resend, never a lost frame (#706 F2).
    let ran = false;
    let validated = false;
    let refused = false;
    const sessionPath = join(active.projectRoot, '.NeuroStrata', 'active_session.json');
    if (sessionParentLookupNeeded(active.sessionId, active.projectRoot))
        await resolveSessionParent(active.sessionId, active.projectRoot);
    if (wsRefusesStaleScope(sessionPath, active))
        return;
    const childSlot = wsUsesOwnWorkingSetSlot(active.sessionId);
    const persisted = mutateSessionFileLocked(active.projectRoot, sessionPath, (current) => {
        ran = true;
        const parent = current ?? {};
        let base;
        const raw = childSlot
            ? wsChildWorkingSetRaw(parent, active.sessionId)
            : Object.hasOwn(parent, 'working_set')
                ? parent.working_set
                : undefined;
        if (raw !== undefined) {
            const held = childSlot
                ? wsWritableChildWorkingSet(sessionPath, active, raw)
                : wsWritableWorkingSet(sessionPath, active, raw);
            if (held === null) {
                refused = true;
                return undefined;
            }
            base = held;
        }
        else {
            // Absent at lock time: another writer removed or replaced the record
            // since this call loaded its snapshot. Write only the fields this mark
            // owns onto a fresh state -- never the stale snapshot wholesale, or a
            // deleted record is resurrected (F0594).
            base = wsBlankState(active);
        }
        const next = wsValidateState(wsMergeDeliveredMarks({
            ...base,
            ...(last === null ? {} : { last_injected_fingerprint: last }),
            ...(delivered === undefined
                ? {}
                : { last_delivered_fingerprint: delivered })
        }, base), active);
        if (next === null)
            return parent;
        validated = true;
        if (childSlot)
            wsSetChildWorkingSet(parent, active.sessionId, next);
        else
            parent.working_set = next;
        return parent;
    }, WORKING_SET_MAX_ACTIVE_SESSION_BYTES);
    if (!ran)
        warnSessionFile(`persistInjectionMarks:unavailable:${active.projectRoot}`, 'Working-set injection marks could not be persisted because the session state could not be locked/read; the frame may be sent again.');
    else if (!validated && !refused)
        warnSessionFile(`persistInjectionMarks:invalid:${active.projectRoot}`, 'Working-set injection marks were rejected by working-set validation; the frame may be sent again.');
    else if (!persisted)
        warnSessionFile(`persistInjectionMarks:${active.projectRoot}`, 'Working-set injection marks were not persisted; the frame may be sent again.');
}
// Tool output (stdout / file contents) is not user or assistant speech: intent
// markers such as TODO:/defer found there are code or log noise, not a task
// obligation. Never post intake candidates from read-only inspection tools.
const READ_ONLY_INSPECTION_TOOLS = new Set([
    'read',
    'read_file',
    'shell',
    'bash',
    'local_shell',
    'exec_command',
    'run_shell_command',
    'run_command',
    'execute_command',
    'terminal',
    'gh_exec',
    'grep',
    'glob',
    'view',
    'cat'
]);
export function isReadOnlyInspectionTool(name) {
    const lower = String(name).toLowerCase();
    // Code Mode's execute pair is also tool output, never user/assistant speech.
    return READ_ONLY_INSPECTION_TOOLS.has(lower) || CODE_EXEC_TOOLS.has(lower);
}
export function isSubagentTool(name) {
    return SUBAGENT_TOOLS.has(name);
}
/**
 * Whether a hook event comes from a subagent. A subagent shares its parent's
 * session id, so a missed signal lets it use up what the main agent is owed: a
 * changed frame, or a rule. Every field the hosts are known to send is
 * consulted.
 */
export function isSubagentEvent(event) {
    if (!event || typeof event !== 'object')
        return false;
    if (asString(event.agent_id) ?? asString(event.agentId))
        return true;
    // Muse Code.
    if (asString(event.subagent_id) ?? asString(event.subagentId))
        return true;
    if (event.subagent === true || event.is_subagent === true)
        return true;
    if (asString(event.parent_tool_use_id) ?? asString(event.parentToolUseId))
        return true;
    return !!(asString(event.subagent_type) ?? asString(event.subagentType));
}
/** The id a subagent's record goes under: its own, or else that of the call
 *  that launched it. */
function hookAgentId(event) {
    return [
        event.agent_id,
        event.agentId,
        event.subagent_id,
        event.subagentId,
        event.parent_tool_use_id,
        event.parentToolUseId
    ]
        .map(asString)
        .find(Boolean);
}
export function isCodeExecTool(name) {
    return CODE_EXEC_TOOLS.has(name);
}
function extractBalancedCallArgs(code, startAfterOpenParen) {
    let depth = 1;
    let quote = null;
    let i = startAfterOpenParen;
    while (i < code.length && depth > 0) {
        const ch = code[i];
        if (quote) {
            if (ch === '\\') {
                i += 2;
                continue;
            }
            if (ch === quote)
                quote = null;
            i++;
            continue;
        }
        if (ch === '"' || ch === "'" || ch === '`') {
            quote = ch;
        }
        else if (ch === '(') {
            depth++;
        }
        else if (ch === ')') {
            depth--;
            if (depth === 0)
                break;
        }
        i++;
    }
    return code.slice(startAfterOpenParen, i);
}
/**
 * Inspect JS code strings passed to OpenCode V2 `execute` (Code Mode).
 * Detects neurostrata_task_claim / _update / _complete / _memories_for_file
 * calls in order and extracts id / session_id / note / path arguments from
 * each matched call's own argument slice.
 */
export function inspectCodeModeExecution(code) {
    const result = { queriedFiles: [], completedIds: [] };
    const callRe = /\b(neurostrata_(?:task_claim|task_update|task_complete|memories_for_file|locate|archive_memory|add_memory|supersede_memory|update_memory))\b(?:\s*["']\s*\])?\s*\(/g;
    let match;
    while ((match = callRe.exec(code)) !== null) {
        const tool = match[1];
        const argSlice = extractBalancedCallArgs(code, match.index + match[0].length);
        // Keys may be bare identifiers (`id: "t1"`) or JSON-style quoted
        // (`{"id":"t1"}`); the quoted form puts a quote between the key and the
        // colon, so the key itself has to accept optional quotes.
        const idMatch = argSlice.match(/(?:^|[^\w$])["']?id["']?\s*:\s*["']([^"']+)["']/);
        const sessionMatch = argSlice.match(/(?:^|[^\w$])["']?session_id["']?\s*:\s*["']([^"']+)["']/);
        const noteMatch = argSlice.match(/(?:^|[^\w$])["']?note["']?\s*:\s*["']([^"']*)["']/);
        const pathMatch = argSlice.match(/(?:^|[^\w$])["']?(?:path|path_prefix|query)["']?\s*:\s*["']([^"']+)["']/);
        // A claim/update can pass variables or template literals instead of string
        // literals. Those values are not extractable, but the key itself still
        // proves the call's intent — detect it without mistaking explicit
        // undefined/null for a real value.
        const hasIdKey = /(?:^|[^\w$])["']?id["']?\s*:\s*(?!undefined\b|null\b)\S/.test(argSlice);
        const hasSessionKey = /(?:^|[^\w$])["']?session_id["']?\s*:\s*(?!undefined\b|null\b)\S/.test(argSlice);
        const hasNoteKey = /(?:^|[^\w$])["']?note["']?\s*:\s*(?!undefined\b|null\b)\S/.test(argSlice);
        if (tool === 'neurostrata_task_claim') {
            if (idMatch)
                result.id = idMatch[1];
            else if (hasIdKey)
                result.id = undefined;
            if (sessionMatch)
                result.sessionId = sessionMatch[1];
            if ((idMatch || hasIdKey) && (sessionMatch || hasSessionKey)) {
                result.taskClaimed = true;
                result.taskCompleted = false;
            }
        }
        else if (tool === 'neurostrata_task_update') {
            result.taskUpdated = true;
            if (idMatch)
                result.id = idMatch[1];
            if (sessionMatch)
                result.sessionId = sessionMatch[1];
            if (noteMatch)
                result.note = noteMatch[1];
            else if (hasNoteKey)
                result.note = '';
        }
        else if (tool === 'neurostrata_task_complete') {
            result.taskCompleted = true;
            if (idMatch) {
                result.id = idMatch[1];
                result.completedId = idMatch[1];
                result.completedIds.push(idMatch[1]);
            }
            if (sessionMatch)
                result.sessionId = sessionMatch[1];
        }
        else if (tool === 'neurostrata_memories_for_file' ||
            tool === 'neurostrata_locate') {
            if (pathMatch)
                result.queriedFiles.push(pathMatch[1]);
        }
    }
    return result;
}
// ──────────────────────────────────────────────────────────────────────
// File-touch recall (the daemon sends each memory once per session epoch)
// ──────────────────────────────────────────────────────────────────────
/**
 * The max_chars sent with a file-touch lookup: the daemon returns memories
 * whole, and pointers for the rest, within this size; nothing is cut. Claude
 * Code replaces a hook string over 10,000 characters with a 2,000-character
 * preview. 6,500 leaves room for the heading and the AST line, which reached
 * 2,770 characters in the recall baseline.
 */
export const PREFETCH_MAX_CHARS = 6500;
/**
 * The daemon answers at most 6 files per file_touch (FILE_TOUCH_MAX_FILES).
 * An older daemon's per-file fallback keeps the same cap and names the rest,
 * so no file disappears silently.
 */
export const LEGACY_FILE_TOUCH_MAX_FILES = 6;
/** One file's governing memories as a plain memories_for_file lookup. */
function memoriesForFileText(namespace, path, maxChars = PREFETCH_MAX_CHARS, projectRoot) {
    if (!mcpClient)
        return Promise.reject(new Error('no MCP client'));
    return mcpClient.callTool('neurostrata_memories_for_file', {
        namespace,
        path,
        limit: 5,
        max_chars: maxChars,
        ...(projectRoot ? { project_root: projectRoot } : {})
    });
}
/** Whether OpenCode's event stream reports this plugin's session
 *  lifecycle (compaction included). */
let openCodeSessionStream = false;
/**
 * The file touches that recorded something as sent and have not been
 * delivered yet, by `namespace:request:path`: per call, so an overlapping
 * touch of the same path is given back on its own. A denied edit never
 * delivers its recall block, so its request is given back: the allowed
 * retry gets the rules.
 */
const pendingPrefetchDeliveries = new Map();
/** A sessionless touch groups under a symbol, so a real session named
 *  `__default__` can never share (and evict) its entries. */
const SESSIONLESS_PENDING_KEY = Symbol('sessionless');
/** Insertion order of each session's pending keys: per-insert cost is
 *  O(evicted), never a rescan of the whole pool. */
const pendingPrefetchKeysBySession = new Map();
/** Bound like its neighbours: a dropped confirm must not grow it forever. */
const PENDING_PREFETCH_MAX = 64;
/** Aggregate ceiling: a process that lives through many session IDs must
 *  not grow the pool forever when touches go unconfirmed. Eviction takes
 *  from the session holding the most entries, so a quiet session's single
 *  undelivered recall survives a busy session's flood. */
const PENDING_PREFETCH_TOTAL_MAX = 512;
/** New touches refused because every session held only its last entry. */
let pendingPrefetchRefusals = 0;
/** The session a pending touch belongs to; a sessionless touch is its own. */
function pendingSessionId(session) {
    return session.session_id ?? SESSIONLESS_PENDING_KEY;
}
/** Indexes one already-stored pending key under its session. */
function indexPendingKey(key, sid) {
    let keys = pendingPrefetchKeysBySession.get(sid);
    if (keys === undefined) {
        keys = new Set();
        pendingPrefetchKeysBySession.set(sid, keys);
    }
    keys.add(key);
}
/** Drops one pending touch, keeping the per-session index exact. */
function deletePendingPrefetch(key) {
    const entry = pendingPrefetchDeliveries.get(key);
    if (entry === undefined)
        return;
    pendingPrefetchDeliveries.delete(key);
    const keys = pendingPrefetchKeysBySession.get(pendingSessionId(entry.session));
    if (keys === undefined)
        return;
    keys.delete(key);
    if (keys.size === 0)
        pendingPrefetchKeysBySession.delete(pendingSessionId(entry.session));
}
function clearPendingPrefetch() {
    pendingPrefetchDeliveries.clear();
    pendingPrefetchKeysBySession.clear();
}
/** Drops the pending touches recorded by one session; another session's
 *  entries belong to its own context and must survive this reset. */
function clearPendingPrefetchForSession(sessionId) {
    const keys = pendingPrefetchKeysBySession.get(sessionId ?? SESSIONLESS_PENDING_KEY);
    if (keys === undefined)
        return;
    for (const key of [...keys])
        deletePendingPrefetch(key);
}
function setPendingPrefetch(key, entry) {
    // Re-insert so the entry is the newest. The per-session index keeps both
    // bounds O(evicted): nothing here rescans the pool.
    deletePendingPrefetch(key);
    pendingPrefetchDeliveries.set(key, entry);
    const sid = pendingSessionId(entry.session);
    indexPendingKey(key, sid);
    // Per-session bound: evict this session's oldest until the invariant
    // holds; a single pass would leave an oversize prestate oversize.
    const own = pendingPrefetchKeysBySession.get(sid);
    while (own !== undefined && own.size > PENDING_PREFETCH_MAX) {
        const oldest = own.values().next().value;
        if (oldest === undefined || oldest === key)
            break;
        deletePendingPrefetch(oldest);
    }
    // Aggregate ceiling: evict from the session holding the most entries so a
    // quiet session's single undelivered recall survives a busy session's
    // flood. Never evict any session's last remaining entry; if every other
    // session is already at its last entry, refuse the incoming insert.
    while (pendingPrefetchDeliveries.size > PENDING_PREFETCH_TOTAL_MAX) {
        let victimSid;
        let victimCount = 1;
        for (const [entrySid, keys] of pendingPrefetchKeysBySession) {
            if (keys.size <= 1)
                continue;
            if (keys.size > victimCount) {
                victimSid = entrySid;
                victimCount = keys.size;
            }
        }
        const victimKey = victimSid === undefined
            ? undefined
            : pendingPrefetchKeysBySession.get(victimSid)?.values().next().value;
        if (victimKey === undefined) {
            // No session holds a spare entry: drop the just-inserted key so the
            // aggregate bound holds without evicting any session's last recall.
            deletePendingPrefetch(key);
            pendingPrefetchRefusals++;
            break;
        }
        deletePendingPrefetch(victimKey);
    }
}
/**
 * Pending touches whose settle call failed, by giveBackKey: sent as
 * `settled` with the session's next file touch, so what they showed counts
 * as delivered from then on. Bounded; when a hook process exits first, the
 * daemon drops the unsettled record after its settle window and the memory
 * is sent again.
 */
const settledPending = new Map();
/**
 * Give-backs (forget_request) the daemon did not take, by
 * `namespace\u0000session json`: resent with that session's next file touch,
 * so a brief outage does not leave a rule marked as sent. Bounded.
 */
const failedGiveBacks = new Map();
/** Per-key budget for a give-back/settle queue, in characters of request
 *  ids. A request id is a short UUID, so a count cap of 64 dropped healthy
 *  retries after a brief daemon outage (F0382/V24); a byte budget keeps
 *  thousands of them while still bounding a pathological payload. */
const FAILED_GIVE_BACKS_MAX_BYTES = 64 * 1024;
/** Hard entry cap per key: a second bound for ids shorter than budget math
 *  assumes, so the queue stays bounded whatever the payload shape. */
const FAILED_GIVE_BACKS_MAX_ENTRIES = 4096;
/** The most keys the settled-pending queue keeps: one per live session,
 *  oldest evicted; the daemon's settle window releases its keys. Failed
 *  give-backs keep the same key bound: an eviction is remembered per key so
 *  only that session sends a wildcard `forget_request: "*"` on its next
 *  touch, and it still forgets what it delivered instead of keeping memories
 *  suppressed. */
const FAILED_GIVE_BACKS_MAX_KEYS = 1024;
/** How long an eviction record stays fresh: matches the daemon's request
 *  retention (one hour). */
const FAILED_GIVE_BACKS_RECOVERY_WINDOW_MS = 60 * 60 * 1000;
/** Recovery marker for a failed give-back queue that overflowed its per-key
 *  bound: the daemon forgets everything it recorded for that session. */
const FORGET_ALL_MARKER = '*';
/** Keys whose failed give-back queue was evicted at the key bound, with the
 *  eviction time: that key's next touch sends one wildcard, so the daemon
 *  forgets what the evicted queue would have given back. Bounded like the
 *  failed queue and expired lazily; a record is consumed by a successful
 *  wildcard, so a later eviction of the same key recovers again. */
const evictedGiveBackKeys = new Map();
function boundedSessionKey(session) {
    // Bounded deterministic key (F0377/V15): never embed raw session strings.
    // SHA-256 of the tuple, truncated to 64 bits: collisions are far below the
    // number of live sessions, and the map key stays short.
    const raw = JSON.stringify([
        session.session_id ?? null,
        session.agent_id ?? null
    ]);
    return createHash('sha256').update(raw, 'utf8').digest('hex').slice(0, 16);
}
function giveBackKey(namespace, session) {
    return `${namespace}\u0000${boundedSessionKey(session)}`;
}
/** Adds `requests` to `map`'s list for `key`, once each, newest kept, and
 *  bounds the list by bytes rather than by a small entry count: an outage
 *  that fails 65 give-backs must not lose the oldest one silently (F0382).
 *  `collapseOnOverflow` replaces an overflowing queue with a recovery marker
 *  instead of dropping ids that may have no other way to be forgotten, and
 *  `evictKeys: false` keeps every session key. */
function appendBounded(map, key, requests, options = {}) {
    const { collapseOnOverflow, evictKeys = true, onKeyEvict } = options;
    // Merge and dedupe before the cap: a retried request moves to its newest
    // position instead of appearing twice or aging in place.
    let kept = [...(map.get(key) ?? [])];
    if (collapseOnOverflow !== undefined &&
        (kept.includes(collapseOnOverflow) || requests.includes(collapseOnOverflow))) {
        // A queued wildcard already covers every request that failed after it.
        kept = [collapseOnOverflow];
    }
    else {
        for (const request of requests) {
            const at = kept.indexOf(request);
            if (at >= 0)
                kept.splice(at, 1);
            kept.push(request);
        }
    }
    let bytes = kept.reduce((n, request) => n + request.length + 1, 0);
    let drop = 0;
    while (drop < kept.length &&
        (bytes > FAILED_GIVE_BACKS_MAX_BYTES ||
            kept.length - drop > FAILED_GIVE_BACKS_MAX_ENTRIES)) {
        bytes -= kept[drop].length + 1;
        drop += 1;
    }
    if (drop > 0) {
        if (collapseOnOverflow !== undefined) {
            kept = [collapseOnOverflow];
            warnSessionFile(`giveBackOverflow:${key}`, `give-back queue for one session exceeded ${FAILED_GIVE_BACKS_MAX_BYTES} bytes; queued a wildcard forget so the next touch forgets all memories delivered to this session.`);
        }
        else {
            kept = kept.slice(drop);
            warnSessionFile(`giveBackOverflow:${key}`, `give-back queue for one session exceeded ${FAILED_GIVE_BACKS_MAX_BYTES} bytes; ${drop} oldest request(s) were dropped. The daemon's settle window releases their keys.`);
        }
    }
    // Move a re-used key to the newest position so key eviction is LRU.
    map.delete(key);
    map.set(key, kept);
    if (evictKeys) {
        while (map.size > FAILED_GIVE_BACKS_MAX_KEYS) {
            const oldest = map.keys().next().value;
            if (oldest === undefined)
                break;
            map.delete(oldest);
            onKeyEvict?.(oldest);
        }
    }
}
// Strictly increasing, so two evictions in one millisecond are told apart
// by a wildcard recovery that saw only the first.
let lastEvictionStamp = 0;
/** Remembers that `key`'s failed give-back queue was evicted at the session
 *  key bound, bounded by key count, so its next touch sends one wildcard. */
function noteGiveBackEvicted(key, now = Date.now()) {
    const stamp = now > lastEvictionStamp ? now : lastEvictionStamp + 1;
    lastEvictionStamp = stamp;
    evictedGiveBackKeys.delete(key);
    evictedGiveBackKeys.set(key, stamp);
    while (evictedGiveBackKeys.size > FAILED_GIVE_BACKS_MAX_KEYS) {
        const oldest = evictedGiveBackKeys.keys().next().value;
        if (oldest === undefined)
            break;
        evictedGiveBackKeys.delete(oldest);
    }
}
/** Whether `key` should send an eviction wildcard on this touch: its queue
 *  was evicted and the record is still fresh, expired lazily. A queued
 *  give-back does not suppress it: the wildcard covers those requests too,
 *  so a new failed request queued before the next touch is not lost. */
function giveBackOverflowRecovery(key, now = Date.now()) {
    const evictedAt = evictedGiveBackKeys.get(key);
    if (evictedAt === undefined)
        return false;
    if (now - evictedAt > FAILED_GIVE_BACKS_RECOVERY_WINDOW_MS) {
        evictedGiveBackKeys.delete(key);
        return false;
    }
    return true;
}
/** Consumes `key`'s eviction record once its wildcard was accepted, so the
 *  recovery wildcard is sent once per eviction. */
function forgetGiveBackEvicted(key, seenAt) {
    // An eviction recorded while the wildcard was in flight is newer than the
    // one it covered, and stays for the next touch.
    if (evictedGiveBackKeys.get(key) === seenAt)
        evictedGiveBackKeys.delete(key);
}
/** Test handle for the bounded give-back bookkeeping (F0377/F0382). */
export const __giveBackTest = {
    sessionKey: boundedSessionKey,
    giveBackKey,
    appendBounded,
    failed: () => failedGiveBacks,
    maxBytes: FAILED_GIVE_BACKS_MAX_BYTES,
    maxEntries: FAILED_GIVE_BACKS_MAX_ENTRIES,
    maxKeys: FAILED_GIVE_BACKS_MAX_KEYS,
    forgetAllMarker: FORGET_ALL_MARKER,
    evicted: () => evictedGiveBackKeys,
    noteEvicted: noteGiveBackEvicted,
    recovery: giveBackOverflowRecovery,
    resetEvicted: () => {
        evictedGiveBackKeys.clear();
        lastEvictionStamp = 0;
    },
    recoveryWindowMs: FAILED_GIVE_BACKS_RECOVERY_WINDOW_MS
};
/** Removes from `map[key]` only the entries a call carried: another touch
 *  may have queued more while that call was in flight. */
function dropSent(map, key, sent) {
    const rest = (map.get(key) ?? []).filter((r) => !sent.includes(r));
    if (rest.length > 0)
        map.set(key, rest);
    else
        map.delete(key);
}
/** Keeps `requests` to be given back with the session's next call. */
function queueGiveBacks(key, requests) {
    appendBounded(failedGiveBacks, key, requests, {
        collapseOnOverflow: FORGET_ALL_MARKER,
        onKeyEvict: noteGiveBackEvicted
    });
}
/** Gives `requests` back; on failure they are kept for the next call. */
async function giveBackRequests(namespace, session, requests, timeoutMs) {
    if (!mcpClient || requests.length === 0 || !session.session_id)
        return;
    const evictedAt = evictedGiveBackKeys.get(giveBackKey(namespace, session));
    try {
        await mcpClient.callTool('neurostrata_context_plan', {
            namespace,
            trigger: 'file_touch',
            files: [],
            ...session,
            forget_request: requests
        }, timeoutMs);
        if (requests.includes(FORGET_ALL_MARKER))
            forgetGiveBackEvicted(giveBackKey(namespace, session), evictedAt);
    }
    catch {
        queueGiveBacks(giveBackKey(namespace, session), requests);
    }
}
/** Settles `requests` on daemon; on failure queues for next touch. */
async function settleRequests(namespace, session, requests) {
    if (!mcpClient || requests.length === 0 || !session.session_id)
        return;
    try {
        await mcpClient.callTool('neurostrata_context_plan', {
            namespace,
            trigger: 'file_touch',
            files: [],
            ...session,
            settled: requests
        });
    }
    catch {
        appendBounded(settledPending, giveBackKey(namespace, session), requests);
    }
}
function touchSession(sessionId, agentId) {
    return { session_id: sessionId, ...(agentId ? { agent_id: agentId } : {}) };
}
/** Decides whether a call can be tracked and collects what it carries for its
 *  session: queued give-backs, or one wildcard that covers them, and queued
 *  settlements. `maxIds` caps each list; the rest waits for the next call. */
async function preparePlanCall(client, namespace, opts) {
    // While the daemon may not have the context reset yet, or without a
    // session no lifecycle report can reset, the call is stateless:
    // everything is sent, nothing is recorded. A call that is stateless anyway
    // does not wait to find out.
    const stateless = opts.stateless ||
        (await client
            .recallEpochUnsure?.(opts.sessionId, opts.agentId, opts.timeoutMs)
            .catch(() => true));
    const sessionId = stateless ? undefined : opts.sessionId || undefined;
    const session = sessionId
        ? touchSession(sessionId, opts.agentId)
        : {};
    const key = giveBackKey(namespace, session);
    // Another touch may add to the queue while this call is in flight; every
    // change replaces the list, so the reference tells whether one did.
    const queuedBefore = sessionId ? failedGiveBacks.get(key) : undefined;
    const forgetAll = Boolean(sessionId && (opts.forgetAll || giveBackOverflowRecovery(key)));
    const evictedAt = evictedGiveBackKeys.get(key);
    const forget = forgetAll
        ? [FORGET_ALL_MARKER]
        : (queuedBefore ?? []).slice(0, opts.maxIds);
    const settled = sessionId
        ? (settledPending.get(key) ?? []).slice(0, opts.maxIds)
        : [];
    return {
        session,
        key,
        requestId: randomUUID(),
        forget,
        controls: {
            ...(forget.length > 0 ? { forget_request: forget } : {}),
            ...(settled.length > 0 ? { settled } : {})
        },
        taken() {
            if (forget.length > 0) {
                // Drop only what this call sent. A give-back that failed meanwhile and
                // was folded into a queued wildcard keeps that wildcard for next time.
                const queuedNow = failedGiveBacks.get(key);
                const sent = forgetAll ? [...(queuedBefore ?? []), ...forget] : forget;
                dropSent(failedGiveBacks, key, queuedNow !== queuedBefore && queuedNow?.includes(FORGET_ALL_MARKER)
                    ? sent.filter((r) => r !== FORGET_ALL_MARKER)
                    : sent);
                if (forget.includes(FORGET_ALL_MARKER))
                    forgetGiveBackEvicted(key, evictedAt);
            }
            if (settled.length > 0)
                dropSent(settledPending, key, settled);
        }
    };
}
/** This bundle takes its Golden Rules from the daemon. The daemon looks for
 *  this export before it stops writing rules to the session file. */
export const RULES_FROM_DAEMON = true;
/** The daemon refuses a golden_rules call with more ids than this in
 *  `forget_request` or in `settled`. */
const GOLDEN_RULES_MAX_CONTROL_IDS = 64;
const GOLDEN_RULES_FAILED = 'Golden Rules could not be loaded';
const GOLDEN_RULES_FAILED_LINE = `${GOLDEN_RULES_FAILED}; they will be sent when NeuroStrata answers.`;
const GOLDEN_RULES_STALE_LINE = 'NeuroStrata is not answering; these rules may be out of date.';
/** The largest `max_bytes` the daemon takes; the smallest is 1. */
const GOLDEN_RULES_MAX_BYTES = 6500;
/** Reads a golden_rules reply, without `request`. One bad entry fails the
 *  whole reply: a skipped rule would look like a rule that does not exist. */
function parseGoldenRules(body) {
    if (body.trigger !== 'golden_rules')
        return { status: 'failed', reason: 'unsupported' };
    if (body.ok === false)
        return { status: 'failed', reason: 'read_failed' };
    const malformed = { status: 'failed', reason: 'malformed' };
    if (body.ok !== true ||
        !Array.isArray(body.golden_rules) ||
        !Array.isArray(body.not_shown))
        return malformed;
    const rules = [];
    for (const entry of body.golden_rules) {
        const { id, text } = asRecord(entry);
        if (typeof id !== 'string' || !id || typeof text !== 'string')
            return malformed;
        rules.push({ id, text });
    }
    const notShown = [];
    for (const entry of body.not_shown) {
        const { id } = asRecord(entry);
        if (typeof id !== 'string' || !id)
            return malformed;
        notShown.push(id);
    }
    return { status: 'ok', rules, notShown };
}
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
export async function fetchGoldenRules(opts) {
    const client = mcpClient;
    const { namespace, sessionId, deadlineMs } = opts;
    const whole = opts.mode === 'whole';
    const list = whole || opts.wholeList;
    const keepWildcard = () => {
        if (!whole && sessionId && opts.contextEmptied)
            queueGiveBacks(giveBackKey(namespace, touchSession(sessionId, opts.agentId)), [FORGET_ALL_MARKER]);
    };
    if (!client) {
        keepWildcard();
        return { status: 'failed', reason: 'no_answer' };
    }
    const started = performance.now();
    const left = () => deadlineMs === undefined
        ? undefined
        : Math.max(0, deadlineMs - (performance.now() - started));
    const plan = await preparePlanCall(client, namespace, {
        sessionId,
        agentId: opts.agentId,
        stateless: whole,
        forgetAll: opts.contextEmptied,
        maxIds: GOLDEN_RULES_MAX_CONTROL_IDS,
        // A queued report that hangs leaves time for an untracked ask.
        timeoutMs: deadlineMs === undefined ? undefined : deadlineMs / 2
    });
    const tracked = plan.session.session_id !== undefined;
    // A stateless call cannot carry the wildcard: the next tracked one does.
    if (!tracked)
        keepWildcard();
    let reply;
    let body = {};
    try {
        body = asRecord(JSON.parse(await client.callTool('neurostrata_context_plan', {
            namespace,
            trigger: 'golden_rules',
            ...plan.session,
            ...(tracked
                ? { request_id: plan.requestId, pending: true, ...plan.controls }
                : { stateless: true }),
            ...(whole ? {} : { reports_resets: true }),
            ...(list ? { whole_list: true } : {}),
            // The daemon refuses this combination.
            ...(opts.skip?.length && (tracked || !list)
                ? { skip: [...opts.skip] }
                : {}),
            ...(!list && opts.maxBytes !== undefined
                ? {
                    // NaN is no room either.
                    max_bytes: Math.max(1, Math.min(GOLDEN_RULES_MAX_BYTES, Math.floor(opts.maxBytes) || 1))
                }
                : {})
        }, left(), 
        // Nothing is recorded for it, so no reset has to come first.
        !tracked, opts.controller)));
        reply = parseGoldenRules(body);
        // A daemon that does not know `whole_list` answers with a first batch.
        if (whole &&
            reply.status === 'ok' &&
            (body.whole_list !== true || reply.notShown.length > 0))
            reply.partial = true;
    }
    catch (err) {
        const kind = mcpErrorKind(err) ?? 'malformed';
        // It still says whether the give-backs were applied.
        if (kind === 'tool_failed')
            body = failedReplyBody(err);
        reply = {
            status: 'failed',
            reason: kind === 'tool_failed' ? 'read_failed' : kind
        };
    }
    if (!tracked)
        return reply;
    // An error reply can have applied them too, and an untracked one has not.
    const applied = body.trigger === 'golden_rules' && body.give_backs_applied === true;
    if (applied)
        plan.taken();
    if (reply.status === 'failed') {
        // The daemon may still finish the call and record rules never shown.
        const owed = [...(applied ? [] : plan.forget), plan.requestId];
        // One that hangs is not waited for again: the session's next call carries
        // it. When this process ends first, the queued start report has the reset
        // and the daemon drops the unsettled request after 60 seconds.
        if (client.hangs)
            queueGiveBacks(plan.key, owed);
        else
            await giveBackRequests(namespace, plan.session, owed, left());
        return reply;
    }
    // An older daemon does not track every session and then forgets nothing.
    if (!applied)
        keepWildcard();
    // An older daemon sends no `tracked`; its give-backs tell the same.
    const recorded = reply.rules.length > 0 &&
        (typeof body.tracked === 'boolean'
            ? body.tracked
            : body.give_backs_applied !== false);
    return recorded ? { ...reply, request: plan.requestId } : reply;
}
/** The Golden Rules block of `reply`: each rule whole on one line, then the
 *  left-out line, or the line that says the read failed. Empty when no rule is
 *  owed. Null when the block's `size` is over `room`, for a failed reply too: on
 *  null, check `reply.status` to tell a failed read from rules that do not
 *  fit. `stale` puts the may-be-out-of-date line above the rules. */
export function renderGoldenRules(reply, room, stale = false, size = Buffer.byteLength) {
    let lines;
    if (reply.status === 'failed')
        lines = `${GOLDEN_RULES_FAILED_LINE}\n`;
    else {
        const { rules, notShown, leftOut = notShown.length } = reply;
        lines = rules.map((rule) => wsGoldenProjection(rule, rule.text)).join('');
        if (leftOut > 0)
            lines += wsRulesNotShownLine(notShown, leftOut);
    }
    if (lines === '')
        return '';
    if (stale)
        lines = `${GOLDEN_RULES_STALE_LINE}\n${lines}`;
    const block = goldenRulesBlock(lines);
    return size(block) > room ? null : block;
}
/** The rules that the daemon last wrote into this project's session file, for a
 *  start that it gives no answer: marked as possibly out of date, in the file's
 *  order, those over `room` by id. Null without any. The reply's request is
 *  absent, so nothing counts as shown. */
function savedRulesBlock(projectRoot, namespace, room = Infinity, size) {
    const file = readSavedState(projectRoot);
    if (!Array.isArray(file?.golden_rules) || file.namespace !== namespace)
        return null;
    const rules = [];
    const more = [];
    let moreCount = 0;
    for (const line of file.golden_rules) {
        // Up to the first ": " after an id that has spaces.
        const [, id, text] = /^\[[^]*?\] (\S+|[^]+?): ([^]+)$/.exec(String(line)) ?? [];
        if (id && text)
            rules.push({ id, text });
        // The daemon's line for the rules it left out: it names some or, in 1.20.0,
        // none.
        const [, left, ids] = /^\(\+(\d+) more Golden Rules: (?:ids (.+?)(?:, \.\.\.)?; )?call /.exec(String(line)) ?? [];
        moreCount += Number(left ?? 0);
        if (ids)
            more.push(...ids.split(', '));
    }
    const block = (shown) => {
        const rest = rules.filter((rule) => !shown.includes(rule));
        const notShown = [...rest.map(({ id }) => id), ...more];
        const leftOut = rest.length + moreCount;
        const reply = { status: 'ok', rules: shown, notShown, leftOut };
        const text = renderGoldenRules(reply, room, true, size);
        // As with the daemon's list: a whole rule goes before the line that names the rest.
        return text === null && shown.length > 0
            ? renderGoldenRules({ ...reply, notShown: [], leftOut: 0 }, room, true, size)
            : text;
    };
    let shown = [];
    for (const rule of rules)
        if (block([...shown, rule]) !== null)
            shown = [...shown, rule];
    return block(shown) || null;
}
function readSavedState(projectRoot) {
    try {
        return asRecord(JSON.parse(readFileSync(sessionStatePath(projectRoot), 'utf8')));
    }
    catch {
        return null;
    }
}
function goldenRulesBlock(lines) {
    return `${WORKING_SET_TIER0_OPEN}\n${lines}${WORKING_SET_TIER0_CLOSE}\n`;
}
/** Copilot CLI joins the texts of all `postToolUse` hooks of a tool call and
 *  cuts the end without a word: 10,240 characters, measured on 1.0.129. Ours
 *  goes first. The text of Claude Code's `PreToolUse` arrives separately. */
const COPILOT_TOOL_HOOK_LIMIT = 10_240;
/** Where a host is known to cut a longer hook text: Claude Code takes 10,000
 *  characters, Codex about 2,500 tokens (3 bytes each here). Hermes 0.19.0
 *  cuts over 10,000 characters to 1,000 (its code, and a run with 12,000).
 *  Muse Code 1.5.5 drops the text without a message when the hook writes more
 *  than 16,384 bytes (runs of its three hooks with text). Kiro saves the output to a file when the hook
 *  writes more than 3,000 characters, and gives the agent its first part (its
 *  docs, no run). */
function hookHardLimit(harness, event) {
    if (harness === 'claude')
        return 10_000;
    if (harness === 'codex')
        return 7500;
    if (harness === 'hermes')
        return 10_000;
    if (harness === 'muse')
        return 16_384;
    if (harness === 'kiro')
        return 3000;
    if (harness === 'github-cli' && /^posttooluse$/i.test(event))
        return COPILOT_TOOL_HOOK_LIMIT;
    return undefined;
}
/** The size of `text` in the unit of `harness`'s limit: bytes for Codex and
 *  Muse Code, characters (UTF-16 units) for the others. */
const hookTextSize = (harness, text) => harness === 'codex' || harness === 'muse'
    ? Buffer.byteLength(text)
    : text.length;
/** How much text one reply to `event` normally carries to the model, as
 *  `hookTextSize` counts it; 0 when the host shows the model none. Infinity at
 *  Copilot CLI's session start. Without a `hookHardLimit` (OpenCode's hook
 *  runner, Cursor and Antigravity among others) one longer rule may go over
 *  it. */
export function hookRoom(harness, event) {
    // Copilot's own preToolUse reply carries a decision only.
    if (!HOOKS_WITH_TEXT.test(event) ||
        (harness === 'github-cli' && event === 'preToolUse'))
        return 0;
    return (hookHardLimit(harness, event) ??
        // 200,000 characters arrived whole there on 1.0.129.
        (harness === 'github-cli' && /^sessionstart$/i.test(event)
            ? Infinity
            : PREFETCH_MAX_CHARS));
}
/** The room of a hook and how much of it a text takes. With `written`, what the
 *  hook writes for a text, both count that: JSON around it and its escapes. */
function hookMeasure(harness, name, written) {
    const limit = hookRoom(harness, name);
    if (!written || limit === 0)
        return { limit, size: (text) => hookTextSize(harness, text) };
    const around = hookTextSize(harness, written(''));
    return {
        limit: limit - around,
        size: (text) => hookTextSize(harness, written(text)) - around
    };
}
/** Whose limits hold for `event`: Copilot CLI's for a session start of Claude
 *  Code's hook there, or a rule our Copilot hook showed would stay owed. */
const limitsOf = (harness, name, event) => /^sessionstart$/i.test(name) && isClaudeHookInCopilot(event)
    ? 'github-cli'
    : harness;
const HOOKS_WITH_TEXT = /^(sessionstart|userpromptsubmit|pretooluse|posttooluse|subagentstart)$/i;
/** How long a settle or give-back after the reply may take: a lost one only
 *  costs a second copy. */
const HOOK_AFTER_REPLY_WAIT_MS = 500;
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
export async function rulesForHook(opts) {
    const { namespace, sessionId, agentId, deadlineMs, room, noHardLimit } = opts;
    const hardRoom = Math.max(room, opts.hardRoom ?? 0);
    const size = opts.size ?? Buffer.byteLength;
    const inBrief = rulesInBrief(opts.brief ?? '');
    let { saved } = opts;
    /** Rules the brief holds as they are now, by id. */
    const unchanged = new Set();
    /** The line that names the rest gives way to a whole rule. */
    const render = (reply, max) => {
        if (reply.status === 'failed')
            return ((saved && reply.reason === 'no_answer'
                ? savedRulesBlock(effectiveProjectRoot(config), namespace, opts.start && noHardLimit ? Infinity : max, size)
                : null) ?? renderGoldenRules(reply, max, false, size));
        const rules = reply.rules.filter((rule) => !inBrief(rule));
        const notShown = reply.notShown.filter((id) => !unchanged.has(id));
        const text = renderGoldenRules({ ...reply, rules, notShown }, max, false, size);
        return text === null && rules.length > 0
            ? renderGoldenRules({ ...reply, rules, notShown: [] }, max, false, size)
            : text;
    };
    const later = opts.start && hardRoom >= HOOK_RULES_LATER_LINE.length
        ? HOOK_RULES_LATER_LINE
        : '';
    const free = Math.min(room, GOLDEN_RULES_MAX_BYTES);
    const started = performance.now();
    const session = sessionId
        ? touchSession(sessionId, agentId)
        : {};
    const key = giveBackKey(namespace, session);
    // The next ask carries it; after the last one the reply's confirmation does.
    const giveBack = (reply) => {
        if (reply.status === 'ok' && reply.request)
            queueGiveBacks(key, [reply.request]);
    };
    let contextEmptied = opts.contextEmptied;
    const asked = (reply) => {
        contextEmptied = false;
        if (reply.status === 'ok' || reply.reason !== 'no_answer')
            saved = false;
        return reply;
    };
    /** Settled once the reply is written: its text is what `reply` returned. */
    const settleLater = async (reply) => {
        if (opts.undelivered)
            return giveBack(reply);
        if (reply.status !== 'ok' || !reply.request)
            return;
        const requests = [reply.request];
        await confirmAfterWrite({}, () => settleRequests(namespace, session, requests));
    };
    const timeLeft = () => deadlineMs === undefined
        ? undefined
        : Math.max(0, deadlineMs - (performance.now() - started));
    /** Rules that this hook can't carry or doesn't need. */
    const skip = new Set();
    const ask = async (maxBytes) => {
        const left = timeLeft();
        if ((left !== undefined && left <= 0) || mcpClient?.hangs)
            return { status: 'failed', reason: 'no_answer' };
        const reply = await fetchGoldenRules({
            namespace,
            sessionId,
            agentId,
            mode: 'tracked',
            maxBytes,
            skip: [...skip],
            contextEmptied,
            deadlineMs: left
        });
        return asked(reply);
    };
    const renderLast = (reply) => {
        const one = reply.status === 'ok' && reply.rules.length === 1;
        return render(reply, one && noHardLimit ? Infinity : hardRoom);
    };
    /** Every rule in one reply, recorded in the context that the call began in. */
    const askAll = async (mode, without) => {
        if (mcpClient?.hangs)
            return { status: 'failed', reason: 'no_answer' };
        const reply = await fetchGoldenRules({
            namespace,
            sessionId,
            agentId,
            mode,
            wholeList: true,
            skip: without && [...without],
            contextEmptied,
            deadlineMs: timeLeft()
        });
        return asked(reply);
    };
    const chooseAll = async () => {
        let reply = await askAll('tracked');
        // A daemon that can't record the whole list still sends it.
        if (reply.status === 'failed' && reply.reason === 'read_failed')
            reply = await askAll('whole');
        if (reply.status === 'failed')
            return render(reply, hardRoom) ?? later;
        if (reply.rules.length === 0)
            opts.onNone?.();
        await settleLater(reply);
        return render(reply, Infinity) ?? '';
    };
    /** Records what the brief holds. True when that is every rule. */
    const briefHoldsAll = async () => {
        const all = await askAll('tracked');
        if (all.status === 'failed')
            return false;
        const others = new Set();
        for (const rule of all.rules)
            (inBrief(rule) ? unchanged : others).add(rule.id);
        for (const id of unchanged)
            skip.add(id);
        if (others.size === 0) {
            await settleLater(all);
            return all.notShown.length === 0;
        }
        giveBack(all);
        // Untracked, the second ask could not be recorded either.
        if (unchanged.size === 0 || !all.request)
            return false;
        const held = await askAll('tracked', others);
        if (held.status === 'ok' && held.rules.every(inBrief))
            await settleLater(held);
        else
            giveBack(held);
        return false;
    };
    const choose = async () => {
        if (BRIEF_RULE_LINE.test(opts.brief ?? '') && (await briefHoldsAll())) {
            opts.onNone?.();
            return '';
        }
        if (!(room >= 1))
            return '';
        let reply = await ask(free);
        // What is left out here may fit no later hook.
        if (room === Infinity &&
            reply.status === 'ok' &&
            reply.notShown.length > 0) {
            giveBack(reply);
            return chooseAll();
        }
        let text = render(reply, room);
        if (text === null && reply.status === 'ok' && reply.rules.length > 0) {
            giveBack(reply);
            reply = await ask(Math.max(1, Math.floor(free / 3)));
            text = render(reply, room);
        }
        if (reply.status === 'ok' &&
            (text === null || reply.rules.length === 0) &&
            reply.rules.length + reply.notShown.length > 0) {
            giveBack(reply);
            reply = await ask();
            text = renderLast(reply);
            let ids = [];
            // The first that fits alone; without any, what is behind those here.
            // Each round skips at least one more rule, or it is the last.
            while (text === null && reply.status === 'ok' && reply.rules.length > 0) {
                if (ids.length === 0)
                    ids = [
                        ...reply.rules.filter((rule) => !inBrief(rule)).map(({ id }) => id),
                        ...reply.notShown.filter((id) => !unchanged.has(id))
                    ];
                giveBack(reply);
                const most = noHardLimit ? Infinity : hardRoom;
                const next = reply.rules.find((rule) => !inBrief(rule) &&
                    render({ status: 'ok', rules: [rule], notShown: [] }, most) !== null);
                const before = skip.size;
                for (const rule of reply.rules)
                    if (rule !== next)
                        skip.add(rule.id);
                // An older daemon does not know `skip` and sends the same rules again.
                if (skip.size === before || ids.every((id) => skip.has(id)))
                    break;
                const cost = next && Buffer.byteLength(next.id) + Buffer.byteLength(next.text) + 8;
                reply = await ask(cost && cost <= GOLDEN_RULES_MAX_BYTES ? cost : undefined);
                text =
                    reply.status === 'failed' || reply.rules.length === 0
                        ? null
                        : renderLast(reply);
            }
            if (text === null && ids.length > 0) {
                for (const named of [ids, ids.slice(0, 1)]) {
                    text = goldenRulesBlock(wsRulesNotShownLine(named, ids.length, 'not shown in this hook; read it with neurostrata_get_memory'));
                    if (size(text) <= hardRoom)
                        return text;
                }
                return later;
            }
        }
        if (reply.status === 'failed')
            return render(reply, hardRoom) ?? later;
        if (text === '')
            opts.onNone?.();
        if (text !== null)
            opts.onAnswer?.();
        await settleLater(reply);
        return text ?? '';
    };
    const failed = { status: 'failed', reason: 'malformed' };
    const all = room === Infinity && (contextEmptied || !sessionId);
    const text = !(room >= 1 || opts.brief)
        ? ''
        : await (all ? chooseAll() : choose()).catch(() => render(failed, hardRoom) ?? later);
    if (contextEmptied)
        queueGiveBacks(key, [FORGET_ALL_MARKER]);
    await confirmAfterWrite({}, async () => {
        const owed = failedGiveBacks.get(key);
        if (!owed || mcpClient?.hangs)
            return;
        failedGiveBacks.delete(key);
        await giveBackRequests(namespace, session, owed);
    });
    return text;
}
const BRIEF_RULE_LINE = /^ {2}- \[/m;
/** Whether a launch brief holds a rule whole, as it is now: the daemon writes
 *  each on one line, with line breaks as spaces, and the brief's end arrives
 *  trimmed. */
function rulesInBrief(brief) {
    const lines = brief
        .split(/\r?\n/)
        .filter((line) => BRIEF_RULE_LINE.test(line));
    return ({ id, text }) => lines.some((line) => line
        .trimEnd()
        .endsWith(`] \`${id}\`: ${text.replace(/\n/g, ' ')}`.trimEnd()));
}
const HOOK_RULES_LATER_LINE = 'Golden Rules will be sent on the next hook.\n';
const RULES_FAILED_BLOCK = goldenRulesBlock(`${GOLDEN_RULES_FAILED_LINE}\n`);
/** For a prompt: whether the start showed rules is not known here. */
const PROMPT_RULES_FAILED_BLOCK = goldenRulesBlock("NeuroStrata can't load the current Golden Rules yet; any already shown still apply, and the current ones come when it answers.\n");
/** Heads the brief of a launch whose rules read failed. That brief can still
 *  hold the rules of a part that was read. */
const LAUNCH_RULES_FAILED_BLOCK = goldenRulesBlock(`Some or all ${GOLDEN_RULES_FAILED_LINE}\n`);
/** How long the rules may hold up a hook. In a Codex session start the report
 *  before them shares it. */
const HOOK_RULES_WAIT_MS = 1500;
/**
 * Puts the owed Golden Rules above the text of a finished hook reply, and below
 * it a handoff note that only this hook's own calls brought: a start report
 * that failed is sent again with the next call, after the frame was built.
 */
export async function addHookRules(harness, name, event, reply, startedAt = performance.now(), written) {
    if (ourCursorHookRuns(event))
        return reply;
    harness = limitsOf(harness, name, event);
    const until = performance.now() + HOOK_RULES_WAIT_MS;
    const session = lifecycleSession(event);
    if (session)
        startHandoffsTaken.delete(session);
    const { limit, size } = hookMeasure(harness, name, written);
    noteWanted = limit > 0 && !!session && !isSubagentEvent(event);
    const launch = reply.hookSpecificOutput ?? reply;
    const launchText = asString(launch.additionalContext) ?? '';
    const fits = (each) => hookHardLimit(harness, name) === undefined || size(each) <= limit;
    const asks = !!session && !!hookAgentId(event);
    const brief = /^subagentstart$/i.test(name) && !fits(launchText)
        ? shortBrief(launchText, fits, asks)
        : null;
    if (brief)
        launch.additionalContext = brief.text;
    const answered = await addOwedRules(harness, name, event, reply, startedAt, written);
    if (brief)
        launch.additionalContext = brief.fill(launch.additionalContext ?? '', answered);
    if (limit > 0 && session)
        await mcpClient
            ?.startAnswered?.(session, Math.max(0, until - performance.now()))
            .catch(() => { });
    const note = limit > 0 ? takeStartHandoffs(session) : undefined;
    if (limit > 0 && session)
        startHandoffsTaken.add(session);
    if (!note)
        return reply;
    const out = reply;
    const target = out.hookSpecificOutput ?? out;
    const shown = asString(target.additionalContext) ?? '';
    const left = limit - size(shown) - size(asString(target.permissionDecisionReason) ?? '');
    const text = [note, namedHandoffs(note)]
        .map((each) => (shown ? `\n${each}` : each))
        .find((each) => size(each) <= left);
    // The host may show only the reason of a denied call.
    if (text && target.permissionDecision === 'deny')
        target.permissionDecisionReason = `${asString(target.permissionDecisionReason) ?? ''}\n${text.trimStart()}`;
    else if (text)
        target.additionalContext = shown + text;
    return reply;
}
/** The line that names the tasks of a handoff note without room. */
function namedHandoffs(note) {
    const tasks = [...note.matchAll(/^- (\S+?)(?=:| \()/gm)].map(([, id]) => id);
    return `${SESSION_HANDOFFS_OPEN} too long for this hook; read them with neurostrata_task_get: ${tasks.join(', ')}`;
}
const BRIEF_ROW_ID = /\] `([^`]+)`/;
const BRIEF_TASK_ID = /Task ID: `([^`]+)`/;
/** So many ids need room before a brief keeps its other lines. */
const BRIEF_MIN_NAMES = 20;
const BRIEF_ALL_RULES = '; neurostrata_get_snapshot shows every Golden Rule';
const noLine = () => '';
/** The number of rows and the ids of `named`, with `hint` when that is not all. */
const namedRows = (named, hint) => (rows) => {
    if (rows.length === 0)
        return '';
    const ids = rows
        .filter((row) => named.has(row))
        .map((row) => BRIEF_ROW_ID.exec(row)?.[1])
        .filter(Boolean);
    const more = rows.length - ids.length;
    const read = ids.length
        ? `; read them with neurostrata_get_memory: ${ids.join(', ')}${more ? `, ${more} more` : ''}`
        : '';
    return `  - (${rows.length} left out for length${read}${more ? hint : ''})`;
};
const BRIEF_RULES_HEADING = '### Golden Rules';
/** The Golden Rules of a launch brief: marked rows in the brief of a task, the
 *  rows under a heading of their own in one without a task. */
function goldenRows(brief) {
    let section = false;
    return new Set(brief.split('\n').filter((line) => {
        if (line.startsWith('### '))
            section = line.startsWith(BRIEF_RULES_HEADING);
        return (line.startsWith('  - [GOLDEN ') ||
            (section && BRIEF_RULE_LINE.test(line)));
    }));
}
/** A launch brief too long for its hook: `text` without its rows, only naming
 *  them, and `fill`, which puts back each row that fits, in order. With
 *  `answered` the Golden Rules came from a recorded call, and what it left out
 *  stays owed to the next hook, so only memory rows go back. Otherwise the
 *  brief is this launch's only source of rules, and a launch that did not ask
 *  has no later hook for them: its own go back first, before the line for the
 *  left-out ones, skipping one that does not fit. */
function shortBrief(brief, fits, asks) {
    // `addOwedRules` takes this header off once the rules are there.
    const failure = LAUNCH_RULES_FAILED_BLOCK.trimEnd();
    const header = brief.includes(failure) ? LAUNCH_RULES_FAILED_BLOCK : '';
    let lines = (header ? brief.replace(failure, '').trimStart() : brief).split('\n');
    const isRow = (line) => BRIEF_RULE_LINE.test(line);
    const rules = goldenRows(brief);
    const golden = lines.filter((line) => rules.has(line));
    const memories = lines.filter((line) => isRow(line) && !rules.has(line));
    let at = lines.findIndex(isRow);
    const none = new Set();
    const bare = (rows, kept, line) => {
        const others = (part) => part.filter((line) => !isRow(line) &&
            (rows.length > 0 || !line.startsWith(BRIEF_RULES_HEADING)));
        const left = rows.filter((row) => !kept.has(row));
        return [
            ...others(lines.slice(0, at)),
            ...rows.filter((row) => kept.has(row)),
            ...[line(left)].filter(Boolean),
            ...others(lines.slice(at))
        ].join('\n');
    };
    /** The line that says most of what there is room for. */
    const lineFor = (above, rows, kept) => {
        const fit = (named, hint) => fits(above + bare(rows, kept, namedRows(named, hint)));
        const every = new Set(rows);
        if (fit(every, ''))
            return namedRows(every, '');
        const hints = [BRIEF_ALL_RULES, ''];
        for (const hint of hints) {
            const named = new Set();
            for (const row of rows)
                if (!kept.has(row) && !fit(named.add(row), hint))
                    named.delete(row);
            if (named.size > 0)
                return namedRows(named, hint);
        }
        const hint = hints.find((each) => fit(none, each));
        return hint === undefined ? noLine : namedRows(none, hint);
    };
    const all = [...golden, ...memories];
    const some = new Set(all.slice(0, BRIEF_MIN_NAMES));
    const least = namedRows(some, BRIEF_ALL_RULES);
    if (at < 0 || !fits(header + bare(all, none, least))) {
        const task = BRIEF_TASK_ID.exec(brief)?.[1] ?? 'the active task';
        lines = [
            `NeuroStrata: the task context is too long for this hook. Read it with neurostrata_task_get (${task}) first.`,
            ''
        ];
        at = 1;
    }
    const first = asks ? memories : all;
    const text = bare(first, none, lineFor(header, first, none));
    const fill = (shown, answered) => {
        const rows = answered ? memories : all;
        // Its own rules replace what a call without an answer put above: the saved
        // copy, a failure line or names.
        const above = answered || golden.length === 0
            ? shown.slice(0, shown.length - text.length)
            : header;
        const kept = new Set();
        const putBack = (group, line) => {
            for (const row of group)
                if (!fits(above + bare(rows, kept.add(row), line)))
                    kept.delete(row);
        };
        if (!answered)
            putBack(golden, noLine);
        const line = lineFor(above, rows, kept);
        putBack(memories, line);
        return above + bare(rows, kept, line);
    };
    return { text: header + text, fill };
}
/** The handoff note that a start sent from the queue brought, for a hook that
 *  shows it; given once. */
export async function lateStartHandoffs(sessionId) {
    if (!sessionId || !mcpClient)
        return '';
    if (!mcpClient.hangs)
        await besideSlowCall(mcpClient.flushOwnSessionEvents(sessionId)).catch(() => { });
    return takeStartHandoffs(sessionId) ?? '';
}
/** `addHookRules` for a host with a reply format of its own: takes the text the
 *  hook would show and returns it with the rules. Only for hooks whose text
 *  the host shows; `name` is Claude Code's name for the event. Within the
 *  host's limit the rules go first, then `note`, the handoffs (named by task
 *  when they don't fit), then what `frame` returns for the room left.
 *  `written`: what the hook writes for a text, where the limit counts that. */
export async function withHookRules(harness, name, event, text, startedAt, more = {}) {
    const { limit, size } = hookMeasure(harness, name, more.written);
    const cuts = hookHardLimit(harness, name) !== undefined;
    const fits = (each) => !cuts || size(each) <= limit;
    const session = lifecycleSession(event);
    noteWanted = limit > 0 && !!session && !isSubagentEvent(event);
    const late = noteWanted ? await lateStartHandoffs(session) : '';
    const note = [more.note, late].filter(Boolean).join('\n');
    // The rules leave room for the names of the tasks at least.
    const names = note && namedHandoffs(note);
    const held = names.length < note.length ? names : note;
    const joined = [text, held].filter(Boolean).join('\n\n');
    const reply = joined
        ? { additionalContext: joined }
        : {};
    await addHookRules(harness, name, event, reply, startedAt, more.written);
    let shown = reply.additionalContext ?? '';
    if (held !== note) {
        const at = shown.lastIndexOf(held);
        const whole = shown.slice(0, at) + note + shown.slice(at + held.length);
        if (at >= 0 && fits(whole))
            shown = whole;
    }
    const above = shown ? `${shown}\n\n` : '';
    const frame = await more.frame?.((each, alone) => fits(alone ? each : above + each));
    return frame ? above + frame : shown;
}
/**
 * Asks once the reply is finished, so that the room left is known. File memory
 * gives way to a rule that fits only without it. `startedAt`
 * (`performance.now()`) is when a session start began: its report and its rules
 * share one deadline. Changes `reply`; true when the daemon's answer is in it.
 */
async function addOwedRules(harness, name, event, reply, startedAt, written) {
    const { limit, size } = hookMeasure(harness, name, written);
    const kind = name.toLowerCase();
    const named = asString(event.session_id ?? event.sessionId ?? event.sessionID);
    // A placeholder is no session: two of them would share one record.
    const sessionId = named === 'unknown' ? undefined : named;
    const agentId = hookAgentId(event);
    // Without a session nothing records what was sent, so only a start asks. A
    // subagent that nothing names would use up its parent's rules; the brief it
    // was launched with has them. Copilot CLI may cut what Claude Code's tool
    // hook adds, so there our own hook brings the rules.
    if (limit === 0 ||
        (!sessionId && kind !== 'sessionstart') ||
        (!agentId && (kind === 'subagentstart' || isSubagentEvent(event))) ||
        (kind === 'posttooluse' && ourCopilotHookRan('postToolUse', event)))
        return false;
    const out = reply;
    const target = out.hookSpecificOutput ?? out;
    const shown = asString(target.additionalContext) ?? '';
    // Out of the way of the rules a launch asks for; it stays when that fails.
    const ownFailure = LAUNCH_RULES_FAILED_BLOCK.trimEnd();
    const context = kind === 'subagentstart' && shown.includes(ownFailure)
        ? shown.replace(ownFailure, '').trimStart()
        : shown;
    const memory = replyConfirmations.find((entry) => entry.memory && context.startsWith(entry.memory.text));
    const room = limit -
        size(context) -
        size(asString(target.permissionDecisionReason) ?? '');
    const hardRoom = room + (memory?.memory ? size(memory.memory.text) : 0);
    const start = kind === 'sessionstart';
    const noHardLimit = hookHardLimit(harness, name) === undefined;
    // Too little for any rules block.
    const noRoom = hardRoom < size(goldenRulesBlock(''));
    const caller = sessionId ? callerSession(sessionId, agentId) : undefined;
    const budget = start && harness !== 'codex' ? 2 * HOOK_RULES_WAIT_MS : HOOK_RULES_WAIT_MS;
    let none = false;
    let answered = false;
    const text = await rulesForHook({
        namespace: config.namespace,
        sessionId: caller?.sessionId,
        agentId: caller?.agentId,
        room: noRoom ? 0 : Math.max(1, room),
        hardRoom,
        size,
        noHardLimit,
        contextEmptied: start && startsEmpty(event),
        // A report that hangs can use up the budget although the daemon answers.
        deadlineMs: Math.max(mcpClient?.answeredBeside ? HOOK_AFTER_REPLY_WAIT_MS : 0, budget - (start ? performance.now() - startedAt : 0)),
        undelivered: target.permissionDecision === 'deny',
        start,
        // The rules of a launch brief are newer than the saved copy.
        saved: start || (kind === 'subagentstart' && goldenRows(shown).size === 0),
        // A brief that the host cuts holds no rule for sure.
        brief: kind === 'subagentstart' && room >= 0 ? context : undefined,
        onNone: () => (none = true),
        onAnswer: () => (answered = true)
    });
    if (noRoom && start && (noHardLimit || room >= HOOK_RULES_LATER_LINE.length))
        target.additionalContext = HOOK_RULES_LATER_LINE + context;
    if (none && context !== shown) {
        if (context)
            target.additionalContext = context;
        else
            delete target.additionalContext;
    }
    // A failed read says nothing new to a launch whose brief says it already,
    // or in a tool hook: those run many times in an outage, with the rules
    // still in the conversation.
    if (text === '' ||
        (text === RULES_FAILED_BLOCK &&
            (context !== shown || kind === 'pretooluse' || kind === 'posttooluse')))
        return answered;
    // A block without a rule line only names rules, so the brief's line stays if
    // there is room for both.
    const noRule = !text.includes('\n  - ');
    let rest = noRule && size(text + shown) <= limit ? shown : context;
    if (memory?.memory && size(text) > room) {
        // It gives way to a rule, not to the name of one: a later hook names it.
        if (noRule && text !== RULES_FAILED_BLOCK)
            return answered;
        rest = context.slice(memory.memory.text.length).trimStart();
        if (out.systemMessage === memory.memory.text)
            delete out.systemMessage;
        memory.confirm = memory.memory.giveBack;
    }
    const later = text === RULES_FAILED_BLOCK &&
        kind === 'userpromptsubmit' &&
        size(PROMPT_RULES_FAILED_BLOCK + rest) <= limit;
    target.additionalContext = (later ? PROMPT_RULES_FAILED_BLOCK : text) + rest;
    return answered;
}
/** How long a model call waits for its rules. A daemon that takes the
 *  connection and never answers costs every call this much. */
const GOLDEN_RULES_PROMPT_WAIT_MS = 1500;
/** The last whole list per daemon address, token, namespace and project, for
 *  hosts that run as one process; null once the token was refused. In memory
 *  only: it can hold restricted rules this process was already shown. */
const heldRules = new Map();
let rulesCallSeq = 0;
/** The Golden Rules block for a host that rebuilds its prompt on every model
 *  call: the newest whole list held once this call's own read, `onAnswer` and
 *  `work` (which must not reject) have ended. Calls count in the order they
 *  started, so a late reply never replaces a newer one. Empty when the project
 *  has no rules. */
export async function currentRulesBlock(namespace, projectRoot, onAnswer, work) {
    const seq = ++rulesCallSeq;
    const client = mcpClient;
    // Hosts that rebuild their prompt ask here once per model call.
    client?.retryOtherReports?.();
    const { bearerToken, tokenFile, requestTimeoutMs } = config;
    const until = performance.now() + Math.min(GOLDEN_RULES_PROMPT_WAIT_MS, requestTimeoutMs);
    const ask = () => fetchGoldenRules({
        namespace,
        mode: 'whole',
        deadlineMs: Math.max(0, until - performance.now())
    });
    const heldKey = () => createHash('sha256')
        .update(JSON.stringify([client?.authBinding(), namespace, projectRoot]), 'utf8')
        .digest('hex');
    let key = heldKey();
    let reply = await ask();
    if (reply.status === 'failed' &&
        reply.reason === 'refused' &&
        client &&
        client === mcpClient &&
        bearerToken === null) {
        // The daemon may have a new token since setup; one try with it.
        const token = loadDaemonToken(tokenFile);
        if (token)
            client.replaceToken(token);
        const newKey = heldKey();
        if (newKey !== key) {
            heldRules.delete(key);
            key = newKey;
            reply = await ask();
        }
    }
    const refused = reply.status === 'failed' && reply.reason === 'refused';
    let held = heldRules.get(key);
    const heldWhole = held?.rules?.status === 'ok' && !held.rules.partial;
    const read = reply.status === 'ok' && !(reply.partial && heldWhole);
    if ((read || refused) && (!held || held.seq < seq)) {
        held = { seq, rules: refused ? null : reply };
        heldRules.set(key, held);
    }
    await Promise.all([reply.status === 'ok' && onAnswer?.(), work]);
    // Another call can have replaced or dropped the list, or changed the token:
    // this call's list stays until there is an answer with the new one.
    held = heldRules.get(heldKey()) ?? heldRules.get(key) ?? held;
    const failure = renderGoldenRules({ status: 'failed', reason: 'no_answer' }, Infinity) ?? '';
    if (!held && reply.status === 'failed' && reply.reason === 'no_answer')
        return savedRulesBlock(projectRoot, namespace) ?? failure;
    if (!held?.rules)
        return failure;
    const stale = !read && held.seq < seq;
    // An empty list from before a failed read is no answer to that read.
    return (renderGoldenRules(held.rules, Infinity, stale) || (stale ? failure : ''));
}
/** `currentRulesBlock`, asked now, once `work` has ended, well or not: the
 *  rules go above what `work` puts into the host's text. */
export async function rulesBlockAfter(namespace, projectRoot, work, onAnswer) {
    const ended = work.catch(() => { });
    return currentRulesBlock(namespace, projectRoot, onAnswer, ended);
}
/**
 * Files the before-handler looked up for a call it let run, by
 * `namespace\0memory id\0content revision`, with the time it was recorded.
 * The after-handler consumes one entry within [`TOUCH_PAIR_TTL_MS`].
 *
 * Keying by the resolved memory id (not only the path) means two memories
 * behind paths that normalize to one key are separate entries: one call can
 * never consume the other's record (F0372). An entry also carries the
 * session and epoch it was recorded in, so a stale or cross-session entry
 * does not suppress a later call's lookup. The pair belongs to one tool
 * call, and hosts report the session on only one side, so a missing
 * session on either side still pairs. Memory-level dedup is the daemon's
 * delivery-key ledger; this only avoids repeating the lookup.
 */
const beforeHandledTouches = new Map();
let beforeHandledLookupSeq = 0;
/** How long a before-handler record may suppress one after-handler lookup. */
const TOUCH_PAIR_TTL_MS = 60_000;
/** Bound on remembered pairs: stale ones are pruned first. */
const TOUCH_PAIR_MAX_ENTRIES = 256;
/** Key of one remembered memory: namespace, id and content revision. */
function beforeHandledKey(namespace, memoryId, revision = '') {
    return `${namespace}\u0000${memoryId}\u0000${revision}`;
}
/** Key of a path-level pair: the before handler delivered snippets for this
 *  path (pointers only), so the after handler need not look it up again. */
function beforeHandledPathKey(namespace, path) {
    return `${namespace}\u0000\u0001path\u0000${path}`;
}
/** Records the memories a before-handler lookup delivered for `path`. An
 *  entry without `memoryKey` pairs a pointer-only delivery by path. */
function recordBeforeHandled(namespace, entries, session, epoch = 0) {
    const now = Date.now();
    const lookupId = ++beforeHandledLookupSeq;
    for (const [key, entry] of beforeHandledTouches) {
        if (now - entry.at > TOUCH_PAIR_TTL_MS)
            beforeHandledTouches.delete(key);
    }
    for (const entry of entries) {
        // `memoryKey` is `id:valid_from`: the id names the memory, the revision
        // the content version it was shown at.
        let key;
        if (entry.memoryKey) {
            const sep = entry.memoryKey.indexOf(':');
            key = beforeHandledKey(namespace, sep < 0 ? entry.memoryKey : entry.memoryKey.slice(0, sep), sep < 0 ? '' : entry.memoryKey.slice(sep + 1));
        }
        else {
            key = beforeHandledPathKey(namespace, entry.path);
        }
        // Re-record at the newest position so the bound evicts the stalest.
        beforeHandledTouches.delete(key);
        beforeHandledTouches.set(key, {
            at: now,
            path: entry.path,
            session,
            epoch,
            lookupId
        });
    }
    while (beforeHandledTouches.size > TOUCH_PAIR_MAX_ENTRIES) {
        const oldest = beforeHandledTouches.keys().next().value;
        if (oldest === undefined)
            break;
        beforeHandledTouches.delete(oldest);
    }
}
/** Consumes one fresh record for `path` that `session` and `epoch` may pair
 *  with; true when the after handler can skip its duplicate lookup. */
function consumeBeforeHandled(namespace, path, session, epoch = 0) {
    const now = Date.now();
    const prefix = `${namespace}\u0000`;
    let matched;
    for (const [key, entry] of beforeHandledTouches) {
        if (!key.startsWith(prefix) || entry.path !== path)
            continue;
        if (now - entry.at > TOUCH_PAIR_TTL_MS) {
            beforeHandledTouches.delete(key);
            continue;
        }
        if (entry.epoch !== epoch)
            continue;
        if (entry.session !== undefined &&
            session !== undefined &&
            entry.session !== session)
            continue;
        // Keep scanning: a later record is the newer one.
        matched = key;
    }
    if (matched === undefined)
        return false;
    // One before-handler lookup with several memories is one pair: consume
    // every entry that lookup recorded for this path, leaving records from
    // separate lookups alone.
    const matchedLookup = beforeHandledTouches.get(matched)?.lookupId;
    for (const [key, entry] of beforeHandledTouches) {
        if (entry.lookupId === matchedLookup && entry.path === path) {
            beforeHandledTouches.delete(key);
        }
    }
    return true;
}
/** Test handle for the file-touch pair bookkeeping. */
export const __fileTouchDedupTest = {
    key: beforeHandledKey,
    ttlMs: TOUCH_PAIR_TTL_MS,
    maxEntries: TOUCH_PAIR_MAX_ENTRIES,
    record: recordBeforeHandled,
    consume: consumeBeforeHandled,
    size: () => beforeHandledTouches.size,
    reset: () => beforeHandledTouches.clear()
};
export function parseFileMemoryHits(text) {
    const start = text.indexOf('{');
    const end = text.lastIndexOf('}');
    if (start === -1 || end <= start)
        throw new Error(`memories_for_file returned no JSON body: ${text.slice(0, 200)}`);
    let body;
    try {
        body = JSON.parse(text.slice(start, end + 1));
    }
    catch (err) {
        throw new Error(`memories_for_file returned an unreadable body: ${String(err)}`);
    }
    const raw = Array.isArray(body.hits)
        ? body.hits
        : Array.isArray(body.memories)
            ? body.memories
            : [];
    const out = [];
    for (const item of raw) {
        if (typeof item !== 'object' || item === null)
            continue;
        const hit = item;
        const id = asString(hit.id) ?? asString(hit.memory_id);
        const valid_from = asString(hit.valid_from) ?? '';
        if (!id)
            continue;
        out.push({
            id,
            valid_from,
            memory_type: asString(hit.memory_type) ?? asString(hit.type) ?? 'memory',
            content: asString(hit.content) ??
                asString(hit.text) ??
                asString(hit.summary) ??
                ''
        });
    }
    return out;
}
function formatFileMemorySnippet(hit) {
    const where = hit.valid_from ? ` (valid_from ${hit.valid_from})` : '';
    return `[NeuroStrata ${hit.memory_type} ${hit.id}${where}] ${hit.content}`;
}
/**
 * The pointers the daemon sends for memories it left out to stay within
 * max_chars. A pointer carries no text of the memory.
 */
function parseNotShownEntries(body) {
    if (!Array.isArray(body.not_shown))
        return [];
    const out = [];
    for (const item of body.not_shown) {
        const rec = asRecord(item);
        const id = asString(rec.id);
        if (!id)
            continue;
        const type = asString(rec.memory_type) ?? 'memory';
        const note = asString(rec.note) ??
            'Not shown. Fetch it with neurostrata_get_memory before relying on it.';
        out.push({
            dedupKey: `${id}:`,
            snippet: `[NeuroStrata ${type} ${id}] ${note}`,
            pointer: true
        });
    }
    return out;
}
/**
 * Record a session-query ledger entry in <projectRoot>/.NeuroStrata/session_queries.json.
 * Only writes when opts.recordLedgerDir is provided OR <projectRoot>/.NeuroStrata already
 * exists on disk, so unit tests do not dirty random directories unless requested.
 */
function recordLocalSessionQuery(namespace, tool, query, recordLedgerDir) {
    const rootDir = recordLedgerDir
        ? findProjectRoot(recordLedgerDir)
        : findProjectRoot();
    const shouldRecord = recordLedgerDir !== undefined || existsSync(join(rootDir, '.NeuroStrata'));
    if (!shouldRecord)
        return;
    // The governed prefix is the queried path itself. Widening it to the first
    // path component would claim coverage of every sibling file under that
    // directory, so the pre-commit hook would silence warnings for files that
    // were never looked up.
    const entry = {
        ts: Math.floor(Date.now() / 1000),
        tool,
        query,
        governed_prefixes: [query]
    };
    const ledgerPath = join(rootDir, '.NeuroStrata', 'session_queries.json');
    let parsed;
    try {
        parsed = existsSync(ledgerPath)
            ? JSON.parse(readFileSync(ledgerPath, 'utf8'))
            : undefined;
    }
    catch {
        parsed = undefined;
    }
    let out;
    if (Array.isArray(parsed)) {
        // Legacy top-level array: wrap it into the object form.
        out = { namespace, queries: [...parsed, entry] };
    }
    else if (parsed !== null &&
        typeof parsed === 'object' &&
        Array.isArray(parsed.queries)) {
        const obj = parsed;
        out = {
            ...obj,
            namespace: obj.namespace || namespace,
            queries: [...obj.queries, entry]
        };
    }
    else {
        out = { namespace, queries: [entry] };
    }
    try {
        mkdirSync(dirname(ledgerPath), { recursive: true });
        writeFileSync(ledgerPath, JSON.stringify(out, null, 2));
    }
    catch {
        // best-effort; never break a file touch for a ledger write
    }
}
function formatAstEntryList(val, maxItems = 5) {
    if (!Array.isArray(val))
        return '[]';
    const arr = val.map((item) => {
        if (typeof item === 'string')
            return item;
        if (typeof item === 'object' && item !== null) {
            const rec = item;
            const symbol_name = asString(rec.symbol_name);
            const name = asString(rec.name);
            const file_path = asString(rec.file_path) ?? asString(rec.path);
            const id = asString(rec.id);
            if (symbol_name && file_path)
                return `${symbol_name}@${file_path}`;
            return symbol_name ?? name ?? file_path ?? id ?? String(item);
        }
        return String(item);
    });
    const capped = arr.slice(0, maxItems);
    const suffix = arr.length > maxItems ? `,+${arr.length - maxItems}` : '';
    return `[${capped.join(',')}${suffix}]`;
}
function parseRawFileRecallEntries(text, normalized) {
    const entries = [];
    let body = {};
    try {
        body = asRecord(JSON.parse(text));
    }
    catch {
        body = {};
    }
    for (const hit of parseFileMemoryHits(text)) {
        entries.push({
            dedupKey: `${hit.id}:${hit.valid_from}`,
            snippet: formatFileMemorySnippet(hit)
        });
    }
    entries.push(...parseNotShownEntries(body));
    let astDetail = '';
    if (Array.isArray(body.related_memories) &&
        body.related_memories.length > 0) {
        astDetail = `related_memories=${body.related_memories.length}(${formatAstEntryList(body.related_memories, 5)})`;
    }
    if (body.ast_summary && typeof body.ast_summary === 'object') {
        const ast = body.ast_summary;
        const parts = [];
        if (typeof ast.blast_radius_count === 'number') {
            parts.push(`blast_radius_count=${ast.blast_radius_count}`);
        }
        if (ast.blast_radius !== undefined) {
            if (Array.isArray(ast.blast_radius)) {
                parts.push(`blast_radius=${formatAstEntryList(ast.blast_radius, 5)}`);
            }
            else if (typeof ast.blast_radius === 'number' ||
                typeof ast.blast_radius === 'string') {
                parts.push(`blast_radius=${String(ast.blast_radius)}`);
            }
        }
        for (const key of [
            'symbols',
            'callers',
            'callees',
            'imports',
            'importers'
        ]) {
            const val = ast[key];
            if (Array.isArray(val) && val.length > 0) {
                parts.push(`${key}=${formatAstEntryList(val, 5)}`);
            }
            else if (val !== undefined && !Array.isArray(val)) {
                parts.push(`${key}=${String(val)}`);
            }
        }
        if (parts.length > 0) {
            astDetail += astDetail
                ? ` | ast_summary={${parts.join(', ')}}`
                : `ast_summary={${parts.join(', ')}}`;
        }
    }
    if (astDetail) {
        entries.push({ snippet: `[NeuroStrata AST ${normalized}] ${astDetail}` });
    }
    return entries;
}
/**
 * Recall the governing memories of the files one tool call touches: one
 * neurostrata_context_plan file_touch call. The daemon looks each file up as
 * neurostrata_memories_for_file does (no AST line) and leaves out what this
 * session, or `agentId`'s context, already got this epoch. On an error or a
 * timeout nothing is shown and the request is given back (forget_request),
 * because the daemon may still finish it and record memories never shown.
 */
export async function prefetchMemoriesForFiles(namespace, filePaths, opts) {
    const files = [...new Set(filePaths.map((f) => f.trim()))].filter(Boolean);
    if (files.length === 0 || !mcpClient)
        return [];
    const plan = await preparePlanCall(mcpClient, namespace, {
        sessionId: opts?.sessionId,
        agentId: opts?.agentId,
        stateless: opts?.stateless
    });
    const { session, requestId } = plan;
    const sessionId = session.session_id;
    // The epoch this process last saw from the daemon, sent so a clear or
    // compaction from another process cannot hide memories (F0373). An
    // unknown epoch is left out, not sent as 0: a process with no epoch has
    // no old view to correct, and the daemon's own record of the session
    // (which every reported clear and compaction resets) decides. Claude Code
    // and Codex start a new process for every hook, so a 0 here would make
    // every touch look stale and send a file's memories again on each touch.
    // The reply gives the value for the next touch in this process.
    const knownEpoch = sessionId
        ? mcpClient.knownContextEpoch(plan.key)
        : undefined;
    // The caller's worktree, so the daemon reads that checkout's generation
    // and records the lookup in that checkout's session ledger.
    const projectRoot = opts?.projectRoot ?? effectiveProjectRoot(config);
    // A stateless call still names the host session on the lookup's ledger
    // row; the daemon neither reads nor records its delivered ledger.
    const statelessSession = !sessionId && opts?.sessionId
        ? { session_id: opts.sessionId, stateless: true }
        : {};
    const call = {
        namespace,
        trigger: 'file_touch',
        project_root: projectRoot,
        ...session,
        ...statelessSession
    };
    const pending = Boolean(sessionId && opts?.pending);
    let body;
    try {
        body = asRecord(JSON.parse(await mcpClient.callTool('neurostrata_context_plan', {
            ...call,
            files,
            request_id: requestId,
            ...(knownEpoch !== undefined ? { known_epoch: knownEpoch } : {}),
            ...(pending ? { pending: true } : {}),
            ...plan.controls
        })));
        plan.taken();
        // Adopt the daemon's epoch: the next touch compares against it, not
        // against this process's memory of an older one (F0373).
        if (sessionId && mcpClient)
            mcpClient.noteContextEpoch(plan.key, body.context_epoch);
        // A daemon older than file_touch answers as the old planner: each file
        // is looked up as a plain memories_for_file call, as before.
        if (!Array.isArray(body.files)) {
            const entries = [];
            for (const path of files.slice(0, LEGACY_FILE_TOUCH_MAX_FILES)) {
                let entry = { path };
                try {
                    const text = await memoriesForFileText(namespace, path, PREFETCH_MAX_CHARS, projectRoot);
                    entry = { ...asRecord(JSON.parse(text)), path };
                }
                catch {
                    // Shown as a file with nothing found.
                }
                entries.push(entry);
            }
            for (const path of files.slice(LEGACY_FILE_TOUCH_MAX_FILES)) {
                entries.push({
                    path,
                    not_looked_up: `the daemon answers at most ${LEGACY_FILE_TOUCH_MAX_FILES} files per touch`
                });
            }
            body.files = entries;
        }
    }
    catch {
        // A stateless call recorded nothing to give back.
        if (!sessionId || !mcpClient)
            return [];
        // Give back directly (daemon owns pending state). On failure it is
        // queued and resent with this session's next file touch, and so it is at
        // once when the call got no answer: a second one would wait as long.
        const owed = [...plan.forget, requestId];
        if (mcpClient.hangs)
            queueGiveBacks(plan.key, owed);
        else
            await giveBackRequests(namespace, session, owed);
        return [];
    }
    const out = [];
    for (const raw of Array.isArray(body.files) ? body.files : []) {
        const entry = asRecord(raw);
        const path = asString(entry.path);
        if (!path)
            continue;
        const memories = Array.isArray(entry.memories) ? entry.memories : [];
        // Persist conceptual bridges from the hits into active_session.json so
        // sessionContextHandler can inject them as [NeuroStrata Conceptual Bridges].
        const projectRoot = opts?.projectRoot ?? opts?.recordLedgerDir;
        if (projectRoot) {
            try {
                // Bridges arrive both per hit and, from the planner, at the top level
                // of the reply: persist both or an out-of-band bridge set is dropped
                // (F0604).
                const bridges = extractConceptualBridges([
                    ...(Array.isArray(body.conceptual_bridges) ? [body] : []),
                    ...memories
                ]);
                if (bridges.length > 0)
                    persistConceptualBridges(projectRoot, bridges);
            }
            catch {
                // bridge persistence is best-effort
            }
        }
        try {
            recordLocalSessionQuery(namespace, 'neurostrata_memories_for_file', path, opts?.recordLedgerDir);
        }
        catch {
            // ledger is best-effort
        }
        // A stateless call recorded nothing: there is nothing to give back.
        if (sessionId && memories.some((m) => asString(asRecord(m).delivery_key)))
            setPendingPrefetch(`${namespace}:${requestId}:${path}`, {
                session,
                ...(pending ? { pending: true } : {})
            });
        const parsed = parseRawFileRecallEntries(JSON.stringify(entry), path);
        const snippets = parsed.map((e) => e.snippet);
        const hasPointer = parsed.some((e) => e.pointer === true);
        const memoryIds = parsed.flatMap((e) => e.dedupKey && !e.pointer ? [e.dedupKey] : []);
        // A lookup that failed or was skipped is named: it is not a file with
        // nothing found.
        const notLookedUp = asString(entry.not_looked_up);
        const error = asString(entry.error);
        // Bounded (F0380/V19): plugin-appended error lines count against the
        // same reply budget as rows, so a failing path cannot bloat the context.
        const appendBoundedSnippet = (line) => {
            const max = 240;
            snippets.push(line.length > max ? line.slice(0, max) + '...' : line);
        };
        if (notLookedUp)
            appendBoundedSnippet(`[NeuroStrata] Not looked up for ${path}: ${notLookedUp}. Call neurostrata_memories_for_file for it.`);
        else if (error)
            appendBoundedSnippet(`[NeuroStrata] Governing-memory lookup failed for ${path}: ${error.slice(0, 200)}. Call neurostrata_memories_for_file for it.`);
        out.push({
            path,
            request: requestId,
            label: asString(entry.resolved_path) ?? path,
            snippets,
            memoryIds,
            hasPointer
        });
    }
    // What the daemon left out (files past its cap, pointers past the
    // budget), as one line of its own.
    const overflow = asString(body.overflow);
    if (overflow)
        out.push({
            path: '',
            label: '',
            snippets: [overflow],
            memoryIds: [],
            hasPointer: false
        });
    return out;
}
/**
 * [`prefetchMemoriesForFiles`] for one file: its snippets, confirmed as
 * delivered since they go to the caller.
 * `opts.resolved.path` receives the daemon's `resolved_path`, the recall label.
 */
export async function prefetchMemoriesForFile(namespace, filePath, opts) {
    const [recall] = await prefetchMemoriesForFiles(namespace, [filePath], opts);
    if (recall)
        await confirmPrefetchDelivery(namespace, [recall]);
    if (recall && opts?.resolved && recall.label !== recall.path)
        opts.resolved.path = recall.label;
    return recall?.snippets ?? [];
}
/** The recall block of a file touch: one section per file with snippets. */
export function formatFileTouchRecallBlocks(recalls) {
    return recalls
        .filter((r) => r.snippets.length > 0)
        .map((r) => r.label
        ? formatFileTouchRecallBlock(r.label, r.snippets)
        : r.snippets.join('\n'))
        .join('\n');
}
/** Takes the still-pending touches of `recalls` out of the pending map. */
function takePending(namespace, recalls) {
    const taken = [];
    for (const { path, request } of recalls) {
        const key = `${namespace}:${request}:${path.trim()}`;
        const entry = pendingPrefetchDeliveries.get(key);
        if (entry === undefined || request === undefined)
            continue;
        deletePendingPrefetch(key);
        taken.push({ ...entry, request });
    }
    return taken;
}
/** File-memory confirmations held back for a per-hook runner. By default
 *  `handleHookEvent` confirms an allowed call's file memory itself, as
 *  every adapter that calls it expects. A per-hook runner (Claude Code,
 *  Codex, GitHub CLI, OpenCode CLI) handles one event per process: it calls
 *  `deferHookReplyConfirmation` first and `hookReplyWritten` once its stdout
 *  write succeeded, so a hook that dies before the agent got the reply never
 *  confirms it and the next touch sends the memory again. A long-lived host
 *  never defers, so one call cannot confirm another's reply. */
let deferReplyConfirmations = false;
const replyConfirmations = [];
/** Set while the calls made after the reply run. They leave a queued start
 *  report to the next hook, which can still show the handoff note its answer
 *  names. */
let hookReplyIsOut = false;
/** Called by a per-hook runner before it handles its one event; `false`
 *  turns it back off (tests). */
export function deferHookReplyConfirmation(on = true) {
    deferReplyConfirmations = on;
    if (!on)
        replyConfirmations.length = 0;
}
async function confirmAfterWrite(reply, confirm, memory) {
    if (deferReplyConfirmations)
        replyConfirmations.push({ confirm, memory });
    else
        await confirm();
    return reply;
}
/** Runs the confirmations held back for this process, once. The argument
 *  is accepted for callers that pass the reply; it is not needed. */
export async function hookReplyWritten(_reply) {
    const pending = replyConfirmations.splice(0);
    hookReplyIsOut = true;
    try {
        await Promise.all(pending.map(({ confirm }) => confirm()));
    }
    finally {
        hookReplyIsOut = false;
    }
}
/**
 * Mark recalls as delivered: their memories were handed to the caller, so
 * the dedup state stays and a later touch of the same file does not
 * re-inject them. A pending touch (every session touch: the guard may deny an edit, and a
 * reply may not reach the agent) is settled on the daemon (local map only as
 * fallback when the daemon call fails).
 */
export async function confirmPrefetchDelivery(namespace, recalls) {
    const bySession = new Map();
    for (const t of takePending(namespace, recalls)) {
        if (!t.pending)
            continue;
        const k = giveBackKey(namespace, t.session);
        const entry = bySession.get(k) ?? [t.session, []];
        entry[1].push(t.request);
        bySession.set(k, entry);
    }
    await Promise.all([...bySession.values()].map(([session, requests]) => settleRequests(namespace, session, [...new Set(requests)])));
}
/**
 * Give back what recalls recorded as sent when they were never delivered
 * (the guard denied the edit), so the allowed retry still sees the
 * governing rules. By request: another call's record of the same rule
 * stays.
 */
export async function restorePrefetchDelivery(namespace, recalls) {
    const bySession = new Map();
    for (const t of takePending(namespace, recalls)) {
        const k = giveBackKey(namespace, t.session);
        const entry = bySession.get(k) ?? [t.session, []];
        entry[1].push(t.request);
        bySession.set(k, entry);
    }
    await Promise.all([...bySession.values()].map(([session, requests]) => giveBackRequests(namespace, session, [...new Set(requests)])));
}
async function recallMemoriesForSubagentFile(namespace, filePath, seenInPrompt) {
    const normalized = filePath.trim();
    if (normalized === '')
        return [];
    if (!mcpClient)
        return [];
    let entries;
    try {
        const text = await memoriesForFileText(namespace, normalized);
        try {
            recordLocalSessionQuery(namespace, 'neurostrata_memories_for_file', normalized);
        }
        catch {
            // ledger is best-effort
        }
        entries = parseRawFileRecallEntries(text, normalized);
    }
    catch {
        return [];
    }
    const out = [];
    for (const entry of entries) {
        if (entry.dedupKey) {
            if (seenInPrompt.has(entry.dedupKey))
                continue;
            if (!entry.pointer)
                seenInPrompt.add(entry.dedupKey);
        }
        out.push(entry.snippet);
    }
    return out;
}
export function formatFileTouchRecallBlock(filePath, snippets) {
    return `[NeuroStrata Governing Memories for ${filePath}]\n${snippets.join('\n')}`;
}
// ──────────────────────────────────────────────────────────────────────
// Subagent prompt injection (Enhancement 2 & 3)
// ──────────────────────────────────────────────────────────────────────
export const SUBAGENT_CONTEXT_MARKER = '### NeuroStrata Task & Graph Context';
// Read-only subagents (review / check / explore) have no NeuroStrata MCP tools
// available. Telling them to call task_update/memories_for_file produces
// InvalidToolCallsError churn, so their header omits the tool-call directive.
const READ_ONLY_SUBAGENT_AGENTS = new Set([
    'reviewer',
    'checker',
    'checker-free',
    'explore'
]);
export function isReadOnlySubagentAgent(agentId) {
    if (!agentId)
        return false;
    const normalized = String(agentId)
        .trim()
        .toLowerCase()
        .replace(/^.*[/:]/, '');
    return READ_ONLY_SUBAGENT_AGENTS.has(normalized);
}
/** Resolve the subagent agent id from the fields harnesses use to name it. */
export function resolveSubagentAgentId(target) {
    const nested = asRecord(target.input);
    const raw = target.agent ??
        target.subagent_type ??
        target.subagentType ??
        target.subagent ??
        target.agent_type ??
        nested.agent ??
        nested.subagent_type ??
        nested.subagent;
    const id = asString(raw);
    return id && id.trim() ? id.trim() : undefined;
}
/** Code-Mode harnesses (OpenCode V2) expose MCP via `execute` + tools.neurostrata.*. */
export function detectCodeMode(ctx, cfg) {
    if (ctx?.codeMode === true ||
        ctx?.tool?.codeMode === true ||
        cfg?.codeMode === true) {
        return true;
    }
    const harness = (asString(ctx?.harness ??
        ctx?.harnessName ??
        ctx?.adapter?.name ??
        ctx?.tool?.name ??
        activeHarnessName) ?? '').toLowerCase();
    return (harness.includes('opencode') ||
        harness.includes('code-mode') ||
        harness.includes('codemode'));
}
/**
 * Render a value inside a markdown backtick code span without allowing a
 * breakout: backticks close the span and newlines end its line, so both are
 * collapsed to single spaces. The namespace is not privileged input — it can
 * arrive from a committed `.NeuroStrata/session_queries.json`, plugin config,
 * or an environment variable — so every header interpolation goes through
 * here (issue #316).
 */
export function markdownCodeSpanValue(value) {
    return String(value ?? '').replace(/[`\r\n\u2028\u2029]+/g, ' ');
}
function buildSubagentContextHeaderInternal(namespace, taskId, extraContext, options) {
    const taskLabel = taskId ?? 'unclaimed (claim a task first)';
    const extra = extraContext && extraContext.trim() ? `\n${extraContext.trim()}\n` : '';
    let lookupRule;
    if (isReadOnlySubagentAgent(options?.agentId)) {
        lookupRule =
            '- Read-Only Subagent: no NeuroStrata MCP mutation tools are available; skip the graph-lookup and task_update directives (review/edit tools only).\n';
    }
    else if (options?.codeMode === true) {
        lookupRule =
            '- Mandatory Graph-First Lookup Rule: Before editing any file, check whether its path and governing memory IDs (`mem-...`) are already listed in the auto-injected context block in your prompt. For any file you touch that is NOT listed, call `tools.neurostrata.memories_for_file` (and `tools.neurostrata.task_update` after notes) via the `execute` tool, not bare MCP tool names.\n';
    }
    else {
        lookupRule =
            '- Mandatory Graph-First Lookup Rule: Before editing any file, check whether its path and governing memory IDs (`mem-...`) are already listed in the auto-injected context block in your prompt. For any file you touch that is NOT listed in that block, call `neurostrata_memories_for_file` first (or `neurostrata_search_memory` / `neurostrata_related`).\n';
    }
    return (`${SUBAGENT_CONTEXT_MARKER} (AUTO-INJECTED BY NEUROSTRATA PLUGIN)\n` +
        `- Namespace: \`${markdownCodeSpanValue(namespace)}\` | Active Task ID: \`${markdownCodeSpanValue(taskLabel)}\`\n` +
        lookupRule +
        extra +
        `\n`);
}
/**
 * Public header builder: sanitizes the two caller-supplied values before
 * rendering (issue #316).
 */
export function buildSubagentContextHeader(namespace, taskId, extraContext, options) {
    return buildSubagentContextHeaderInternal(namespace, taskId, extraContext, options);
}
export function injectSubagentPrompt(target, namespace, taskId, extraContext, options) {
    const raw = typeof target.prompt === 'string' ? target.prompt : null;
    if (raw === null || raw.includes(SUBAGENT_CONTEXT_MARKER))
        return false;
    target.prompt =
        buildSubagentContextHeader(namespace, taskId, extraContext, options) + raw;
    return true;
}
export function extractRepoFilePaths(promptText) {
    // Linear-time token scanner: match contiguous path-character runs, then
    // validate each candidate. Avoids polynomial backtracking of a nested
    // quantifier regex on adversarial input such as "a/".repeat(N) + "!".
    const tokenPattern = /[A-Za-z0-9._/-]+/g;
    const out = [];
    const seen = new Set();
    let match;
    while ((match = tokenPattern.exec(promptText))) {
        const raw = match[0];
        let start = match.index;
        // Skip runs immediately preceded by "://" (URL bodies).
        if (start >= 3 && promptText.slice(start - 3, start) === '://')
            continue;
        let token = raw;
        // Trim leading "./" or "/".
        for (;;) {
            if (token.startsWith('./')) {
                token = token.slice(2);
                start += 2;
                continue;
            }
            if (token.startsWith('/')) {
                token = token.slice(1);
                start += 1;
                continue;
            }
            break;
        }
        // Trim trailing "." or "/".
        for (;;) {
            if (token.endsWith('.') || token.endsWith('/')) {
                token = token.slice(0, -1);
                continue;
            }
            break;
        }
        // A run such as "//example.com/foo/bar.ts" trimmed past its slashes now
        // begins right after "://", so re-check with the adjusted offset.
        if (start >= 3 && promptText.slice(start - 3, start) === '://')
            continue;
        if (!token.includes('/'))
            continue;
        const segments = token.split('/');
        if (segments.some((seg) => seg.length === 0 || seg === '.' || seg === '..'))
            continue;
        const finalSegment = segments[segments.length - 1];
        const extMatch = /\.[A-Za-z0-9]{1,8}$/.exec(finalSegment);
        if (!extMatch)
            continue;
        // Require at least one ASCII letter in the extension so generic file types
        // (.ttl, .lean, .jsonl, .rs, …) are extracted while numeric version
        // suffixes such as "release/v1.2" are ignored.
        const ext = extMatch[0].slice(1);
        if (!/[A-Za-z]/.test(ext))
            continue;
        if (!seen.has(token)) {
            seen.add(token);
            out.push(token);
        }
    }
    return out;
}
function opaqueSessionToken(sessionId) {
    return `sid:${createHash('sha256').update(`neurostrata:session:v1:${sessionId}`).digest('hex').slice(0, 16)}`;
}
function sessionMatches(recSession, recSessionToken, activeSessionId) {
    if (!activeSessionId)
        return false;
    if (recSession && recSession === activeSessionId)
        return true;
    if (recSessionToken &&
        recSessionToken === opaqueSessionToken(activeSessionId))
        return true;
    return false;
}
/**
 * Resolve the active task from the daemon (fail-soft for task identity).
 * Caches activeTaskId and activeSessionId, never a block: each launch gets the
 * one its own listing carries. The promptInjectionState tells a caller that
 * asked for the block whether it is safe to launch a subagent.
 */
export async function resolveActiveTaskFromDaemon(namespace, preferredTaskId, 
// false: the caller needs the active task id only. The daemon builds each
// row's prompt block with a search per in-progress task, which outlasts the
// request limit when many tasks are in progress; the pre-edit guard does not
// read the block.
// Required, not defaulted: every caller states whether it wants the block,
// so the type checker, not a textual count, enumerates them.
withPromptInjection, 
// The caller's session, when the event names one. Task selection is scoped
// to it: a task owned by another session is never handed to this caller.
sessionId, 
// The caller's worktree, when the event names one; defaults to the plugin
// project root. Scoped guard callers pass it so worktree ranking matches
// the worktree they send to guard_validate.
worktree, 
// The pre-edit guard must not inherit the process-global activeTaskId from
// another session or worktree when the scoped listing has no match (#965).
fallbackToActiveTask = true) {
    const { taskId, sessionId: resolvedSessionId, promptInjection, promptInjectionState } = await resolveActiveTaskFromDaemonInner(namespace, preferredTaskId, withPromptInjection, sessionId, worktree, fallbackToActiveTask, true);
    return {
        taskId,
        sessionId: resolvedSessionId,
        promptInjection,
        promptInjectionState
    };
}
function goldenRulesOnlyQuery() {
    return `__ns_rules_only_${randomUUID()}`;
}
async function resolveActiveTaskFromDaemonInner(namespace, preferredTaskId, withPromptInjection, sessionId, worktree, fallbackToActiveTask, allowStaleRetry, overrideQuery) {
    // Only an explicit false is the lean listing. A caller that omits the flag
    // at runtime (a dynamic or un-upgraded call site TypeScript cannot see)
    // keeps the old default: the block is required, so a daemon that cannot
    // supply it fails the launch closed.
    const requiresBlock = withPromptInjection !== false;
    // The event's session is the identity selection matches on. A task cached
    // for another session must not win it.
    const session = sessionId ?? activeSessionId;
    if (sessionId)
        activeSessionId = sessionId;
    const fallbackTaskId = fallbackToActiveTask ? activeTaskId : null;
    if (!mcpClient) {
        return {
            taskId: fallbackTaskId,
            sessionId: session,
            promptInjection: null,
            promptInjectionState: requiresBlock ? 'unavailable' : 'not_requested',
            listStatus: 'unavailable'
        };
    }
    const projectRoot = worktree
        ? mutationWorktreeRoot(worktree)
        : effectiveProjectRoot(config);
    const scopedTaskId = preferredTaskId ?? (session ? readActiveTaskId(projectRoot, session) : null);
    if (requiresBlock && !scopedTaskId && !overrideQuery && allowStaleRetry) {
        // No task id is known locally (unclaimed session, linked worktree, or
        // fresh per-event hook process). Run a fast lean listing first so we
        // never send an unscoped include_prompt_injection: true call that runs N
        // searches across every in-progress task in the namespace.
        const live = await resolveActiveTaskFromDaemonInner(namespace, null, false, session, worktree, false, false);
        if (live.listStatus === 'unavailable' || live.listStatus === 'malformed') {
            return {
                taskId: fallbackTaskId,
                sessionId: session,
                promptInjection: null,
                promptInjectionState: live.listStatus,
                listStatus: live.listStatus
            };
        }
        if (live.taskId) {
            // Pass live.taskId as overrideQuery (keeping preferredTaskId null) so
            // ownership rules stay identical while scoping the daemon to 1 search.
            return resolveActiveTaskFromDaemonInner(namespace, null, true, session, worktree, fallbackToActiveTask, false, live.taskId);
        }
        // No live task belongs to this session: fetch only golden_rules_prompt
        // with an unmatchable nonce query so the daemon runs zero task searches.
        return resolveActiveTaskFromDaemonInner(namespace, null, true, session, worktree, fallbackToActiveTask, false, goldenRulesOnlyQuery());
    }
    try {
        const listArgs = {
            namespace,
            status: 'in_progress',
            // The daemon builds the block only when asked.
            include_prompt_injection: requiresBlock
        };
        // Always scope prompt-block generation to a single task id (or an
        // unmatchable nonce when only Golden Rules are needed) so the daemon
        // never runs N searches across every in-progress task.
        const queryScope = overrideQuery ?? (requiresBlock ? scopedTaskId : null);
        if (requiresBlock && queryScope) {
            // Send both: new daemons apply exact `id` before block building; older
            // daemons ignore `id` and still narrow via `query`.
            listArgs.id = queryScope;
            listArgs.query = queryScope;
        }
        const text = await mcpClient.callTool('neurostrata_task_list', listArgs);
        let body;
        try {
            body = asRecord(JSON.parse(text));
        }
        catch {
            return {
                taskId: fallbackTaskId,
                sessionId: session,
                promptInjection: null,
                promptInjectionState: requiresBlock ? 'malformed' : 'not_requested',
                listStatus: 'malformed'
            };
        }
        const tasks = Array.isArray(body.tasks)
            ? body.tasks
            : Array.isArray(body.items)
                ? body.items
                : null;
        if (tasks === null) {
            return {
                taskId: fallbackTaskId,
                sessionId: session,
                promptInjection: null,
                promptInjectionState: requiresBlock ? 'malformed' : 'not_requested',
                listStatus: 'malformed'
            };
        }
        // The caller-visible Golden Rules, whole and without a task id or goal.
        // The daemon returns them beside the task rows so a session with no task
        // of its own still starts its subagent with the rules.
        // An older daemon does not send the field; its launches go on as before.
        const rulesUnread = requiresBlock && body.golden_rules_read_failed === true;
        const briefOf = (block) => {
            const brief = asString(block) ?? null;
            return rulesUnread ? LAUNCH_RULES_FAILED_BLOCK + (brief ?? '') : brief;
        };
        const goldenRules = briefOf(body.golden_rules_prompt);
        const queryScopeIsRealId = !!(requiresBlock &&
            queryScope &&
            !String(queryScope).startsWith('__ns_rules_only_'));
        let target = null;
        let targetRank = 0;
        let firstInProgress = null;
        let firstTask = null;
        for (const item of tasks) {
            if (typeof item !== 'object' || item === null || Array.isArray(item)) {
                if (requiresBlock) {
                    return {
                        taskId: fallbackTaskId,
                        sessionId: session,
                        promptInjection: null,
                        promptInjectionState: 'malformed',
                        listStatus: 'malformed'
                    };
                }
                continue;
            }
            const rec = item;
            const recId = asString(rec.id);
            if (queryScopeIsRealId && recId !== queryScope) {
                continue;
            }
            if (rec.corrupt_downgraded === true) {
                continue;
            }
            const claim = asRecord(rec.claim);
            const recSession = asString(rec.session_id) ?? asString(claim.session_id) ?? null;
            const recSessionToken = asString(rec.session_token) ?? asString(claim.session_token) ?? null;
            const recWorktree = asString(rec.worktree) ?? asString(claim.worktree) ?? null;
            const sameSession = sessionMatches(recSession, recSessionToken, session);
            const hasSessionOwner = recSession !== null || recSessionToken !== null;
            // With a known session, another session's task is never this caller's,
            // not even as an explicit preference: it would hand this agent (or one
            // subagent) a sibling's task. Without one, a task that names a session
            // is another session's too: only an explicit preference may name it,
            // never a fallback.
            if (hasSessionOwner &&
                !sameSession &&
                (session !== null || recId !== preferredTaskId)) {
                continue;
            }
            if (session && hasSessionOwner && !sameSession) {
                continue;
            }
            if (!session && !hasSessionOwner) {
                if (!firstTask)
                    firstTask = rec;
                if (asString(rec.status) === 'in_progress' && !firstInProgress)
                    firstInProgress = rec;
            }
            if (asString(rec.status) !== 'in_progress')
                continue;
            // Strict specificity. With a session: its own preferred task, then its
            // worktree task, then any of its tasks. An unowned task is taken only as
            // the explicit preference (persisted claim state), never as a guess.
            // Without one: an explicit preference, then the worktree match.
            let rank = 0;
            if (preferredTaskId && recId === preferredTaskId) {
                rank = session && !sameSession ? 0 : 5;
            }
            else if (session &&
                sameSession &&
                recWorktree &&
                recWorktree === projectRoot) {
                rank = 4;
            }
            else if (session && sameSession) {
                rank = 3;
            }
            else if (!session && recWorktree && recWorktree === projectRoot) {
                rank = 2;
            }
            if (rank > targetRank) {
                target = rec;
                targetRank = rank;
            }
        }
        // Without a known session, the first in-progress (then first) task without
        // a session id is the only context available. A task that names a session
        // belongs to that session: injecting it would hand this agent the wrong
        // task.
        if (!target && !session)
            target = firstInProgress;
        if (!target && !session)
            target = firstTask;
        if (target) {
            const taskId = asString(target.id);
            const claim = asRecord(target.claim);
            const targetSession = asString(target.session_id) ?? asString(claim.session_id) ?? null;
            const promptInjection = briefOf(target.subagent_prompt_injection);
            if (taskId) {
                activeTaskId = taskId;
                // Never store an opaque token as the active session id; keep the real
                // session id for MCP calls. Adopt a raw id only when present
                // (non-redacted).
                if (targetSession &&
                    (!activeSessionId || targetSession === activeSessionId)) {
                    activeSessionId = targetSession;
                }
                // When server redacts session_id (null) but provides a matching
                // session_token, keep existing activeSessionId unchanged.
            }
            return {
                taskId: taskId ?? null,
                sessionId: targetSession ?? activeSessionId,
                promptInjection,
                // A whitespace-only block is not available: the launch guard
                // requires a non-empty trimmed block, so the state must agree.
                promptInjectionState: rulesUnread
                    ? 'rules_unread'
                    : requiresBlock
                        ? promptInjection?.trim()
                            ? 'available'
                            : 'missing'
                        : 'not_requested',
                listStatus: 'ok'
            };
        }
        if (requiresBlock && scopedTaskId && allowStaleRetry) {
            // The preferred/persisted task id may be stale (completed or reassigned
            // while this session holds a different live task). Do a fast lean lookup
            // to discover the live task id, then fetch only that task's block (O(1)).
            const live = await resolveActiveTaskFromDaemonInner(namespace, null, false, session, worktree, false, false);
            if (live.taskId && live.taskId !== scopedTaskId) {
                return resolveActiveTaskFromDaemonInner(namespace, live.taskId, true, session, worktree, fallbackToActiveTask, false);
            }
        }
        // No task belongs to this session. The daemon's Golden Rules are still
        // mandatory context: return them with no task id so the launch is allowed.
        if (requiresBlock && goldenRules && goldenRules.trim()) {
            activeTaskId = null;
            return {
                taskId: null,
                sessionId: session,
                promptInjection: goldenRules,
                promptInjectionState: rulesUnread ? 'rules_unread' : 'available',
                listStatus: 'ok'
            };
        }
        return {
            taskId: fallbackTaskId,
            sessionId: session,
            promptInjection: null,
            promptInjectionState: requiresBlock ? 'missing' : 'not_requested',
            listStatus: 'ok'
        };
    }
    catch {
        // fail-soft: daemon unreachable or "Unknown tool"
        return {
            taskId: fallbackTaskId,
            sessionId: session,
            promptInjection: null,
            promptInjectionState: requiresBlock ? 'unavailable' : 'not_requested',
            listStatus: 'unavailable'
        };
    }
}
/**
 * The daemon's Golden Rules block plus the governing memories of repo file
 * paths named in the prompt, for the launch guard.
 */
async function collectSubagentExtraContext(prompt, namespace, injection) {
    const extraLines = [injection];
    const files = extractRepoFilePaths(prompt).slice(0, 5);
    const seenInPrompt = new Set();
    for (const fp of files) {
        try {
            const snippets = await recallMemoriesForSubagentFile(namespace, fp, seenInPrompt);
            extraLines.push(...snippets);
        }
        catch {
            // prefetch failures never block subagent injection
        }
    }
    return extraLines.join('\n');
}
export async function resolveSubagentPromptInjection(namespace, preferredTaskId, sessionId) {
    const resolved = await resolveActiveTaskFromDaemon(namespace, preferredTaskId ?? null, true, sessionId);
    if (resolved.promptInjectionState === 'rules_unread') {
        return {
            ok: false,
            reason: `${GOLDEN_RULES_FAILED}; try the launch again`,
            injection: resolved.promptInjection ?? undefined
        };
    }
    if (resolved.promptInjection && resolved.promptInjection.trim()) {
        return {
            ok: true,
            taskId: resolved.taskId,
            injection: resolved.promptInjection
        };
    }
    const task = resolved.taskId ? ` for task \`${resolved.taskId}\`` : '';
    if (resolved.promptInjectionState === 'malformed') {
        return {
            ok: false,
            reason: `neurostrata_task_list returned a malformed response${task}; refusing to launch a subagent without the Golden Rules`
        };
    }
    if (resolved.promptInjectionState === 'unavailable') {
        return {
            ok: false,
            reason: `neurostrata_task_list was unavailable${task}; refusing to launch a subagent without the Golden Rules`
        };
    }
    return {
        ok: false,
        reason: `no subagent prompt injection (Golden Rules) is available${task}; refresh the task context before launching a subagent`
    };
}
/**
 * Every prompt-carrying object a subagent call may hand us: the call itself
 * plus its nested `input`/`args` payloads, once each by identity. Shared by
 * the PreToolUse reply and the execute.before hook so both paths inject and
 * deny identically.
 */
function collectSubagentPromptTargets(value) {
    const targets = [];
    const seen = new Set();
    const add = (candidate) => {
        if (!candidate ||
            typeof candidate !== 'object' ||
            Array.isArray(candidate) ||
            seen.has(candidate)) {
            return;
        }
        seen.add(candidate);
        targets.push(candidate);
    };
    add(value);
    if (value && typeof value === 'object' && !Array.isArray(value)) {
        const record = value;
        add(record.input);
        add(record.args);
    }
    return targets;
}
/**
 * Inject the Golden Rules into every prompt target or refuse the launch. Used
 * by every subagent launch path (core hooks and the harness shims), so a
 * daemon error, a malformed listing or a missing block can never degrade into
 * "allow with the generic header".
 */
export async function guardSubagentPromptInjection(targets, namespace, taskId, sessionId) {
    const promptTargets = targets.filter((target) => typeof target.prompt === 'string');
    if (promptTargets.length === 0) {
        return {
            ok: false,
            reason: 'the subagent call carries no prompt; the Golden Rules cannot be injected'
        };
    }
    const unmarked = promptTargets.filter((target) => !target.prompt.includes(SUBAGENT_CONTEXT_MARKER));
    // Validate the Golden Rules on every launch, even when every prompt is
    // already marked: a spoofed or carried-over marker must not skip the daemon.
    const resolved = await resolveSubagentPromptInjection(namespace, taskId, sessionId);
    if (!resolved.ok)
        return resolved;
    // A marker alone proves nothing: the current block itself must be in the
    // prompt. A marker-only prompt (stale, carried over, or spoofed) denies
    // the launch instead of passing on the strength of the heading.
    for (const target of promptTargets) {
        const prompt = target.prompt;
        if (prompt.includes(SUBAGENT_CONTEXT_MARKER) &&
            !prompt.includes(resolved.injection)) {
            return {
                ok: false,
                reason: 'the prompt already carries the NeuroStrata subagent marker but not the current Golden Rules block; refresh the prompt before launching a subagent'
            };
        }
    }
    for (const target of unmarked) {
        injectSubagentPrompt(target, namespace, resolved.taskId, await collectSubagentExtraContext(target.prompt, namespace, resolved.injection), {
            agentId: resolveSubagentAgentId(target),
            codeMode: detectCodeMode(pluginCtx, config)
        });
    }
    return { ok: true };
}
// ──────────────────────────────────────────────────────────────────────
// Session / task tracking state
// ──────────────────────────────────────────────────────────────────────
let config = DEFAULT_CONFIG;
// Set by createHarnessPlugin(); lets core phrase subagent directives for the
// hosting harness (OpenCode is a Code-Mode harness: tools.neurostrata.* via execute).
let activeHarnessName = null;
let mcpClient = undefined;
let pluginCtx = null;
const TASK_MUTATION_TOOLS = new Set([
    'neurostrata_task_claim',
    'neurostrata_task_update',
    'neurostrata_task_complete'
]);
const MEMORY_MUTATION_TOOLS = new Set([
    'neurostrata_archive_memory',
    'neurostrata_add_memory',
    'neurostrata_supersede_memory',
    'neurostrata_update_memory'
]);
function trackNativeTaskToolCall(toolName, payloadArgs, outerInput, worktreeHint) {
    if (!TASK_MUTATION_TOOLS.has(toolName) &&
        !MEMORY_MUTATION_TOOLS.has(toolName))
        return;
    const sessionId = asString(payloadArgs.session_id) ??
        asString(outerInput?.session_id) ??
        asString(outerInput?.sessionID);
    if (sessionId)
        activeSessionId = sessionId;
    const taskId = asString(payloadArgs.id);
    const resetSessionId = sessionId ?? activeSessionId;
    const resetTaskId = taskId ?? activeTaskId;
    const resetWorktree = asString(payloadArgs.worktree) ??
        asString(outerInput?.worktree) ??
        asString(payloadArgs.project_root) ??
        asString(outerInput?.project_root) ??
        asString(payloadArgs.cwd) ??
        asString(outerInput?.cwd) ??
        worktreeHint;
    if (toolName === 'neurostrata_task_claim' ||
        toolName === 'neurostrata_task_complete' ||
        payloadArgs.note !== undefined) {
        resetMutationsSinceNote(resetSessionId, resetTaskId, resetWorktree);
    }
    if (MEMORY_MUTATION_TOOLS.has(toolName)) {
        // The memories a pending touch would re-deliver may be gone: start over
        // for the mutating session only. Another session's pending touches belong
        // to its own context and must survive this reset (F0465). Pending touches
        // are keyed by the caller's top-level session (handleHookEvent prefetches
        // under callerSession), so a child session's mutation must clear its
        // parent's entries, not the child-keyed ones none exist under.
        const prefetchSessionId = resetSessionId
            ? callerSession(resetSessionId).sessionId
            : null;
        if (prefetchSessionId)
            clearPendingPrefetchForSession(prefetchSessionId);
        else
            clearPendingPrefetch();
        return;
    }
    if (toolName === 'neurostrata_task_complete') {
        const completedTaskId = taskId ?? activeTaskId;
        forgetScopedActiveTask(resetSessionId, resetWorktree, completedTaskId);
        activeTaskId = null;
    }
    else if (taskId) {
        cacheScopedActiveTask(resetSessionId, resetWorktree, taskId);
        activeTaskId = taskId;
    }
}
export let activeSessionId = null;
export let activeTaskId = null;
export let mutationsSinceNote = 0;
/**
 * Per-(session, task, worktree) Breath mutation counters (#572) so mutations
 * in distinct worktrees or by distinct subagents do not share a scalar counter.
 */
export const mutationsByScope = new Map();
/**
 * Cached active task id per (caller session, worktree) (#965). A long-lived
 * host serves several sessions; one process-global activeTaskId lets session B's
 * claim overwrite session A's resolution and makes A's Breath count restart
 * under B's task. Only resolved task ids are kept; a null answer is re-resolved
 * like the old `if (!activeTaskId)` guard.
 */
const scopedActiveTasks = new Map();
function taskScopeKey(sessionId, worktree) {
    return JSON.stringify([
        (sessionId ?? '').trim() || '__default_session__',
        mutationWorktreeRoot(worktree)
    ]);
}
function cacheScopedActiveTask(sessionId, worktree, taskId) {
    if (!taskId)
        return;
    scopedActiveTasks.set(taskScopeKey(sessionId, worktree), taskId);
}
function forgetScopedActiveTask(sessionId, worktree, taskId) {
    if (sessionId || worktree)
        scopedActiveTasks.delete(taskScopeKey(sessionId, worktree));
    if (!taskId)
        return;
    for (const [key, value] of Array.from(scopedActiveTasks.entries())) {
        if (value === taskId)
            scopedActiveTasks.delete(key);
    }
}
async function resolveScopedActiveTaskId(namespace, sessionId, worktree) {
    const key = taskScopeKey(sessionId, worktree);
    const cached = scopedActiveTasks.get(key);
    if (cached)
        return cached;
    try {
        const resolved = await resolveActiveTaskFromDaemon(namespace, null, false, sessionId ?? null, worktree, false);
        if (resolved.taskId)
            scopedActiveTasks.set(key, resolved.taskId);
        return resolved.taskId;
    }
    catch {
        return null;
    }
}
function mutationWorktreeRoot(worktreeOrFile, fallbackWorktree) {
    const candidate = (worktreeOrFile ?? fallbackWorktree ?? '').trim();
    if (!candidate)
        return effectiveProjectRoot(config);
    const top = checkoutTop(candidate);
    if (top)
        return canonicalPath(top) ?? top;
    return canonicalPath(candidate) ?? candidate;
}
function mutationScopeKey(sessionId, taskId, worktree) {
    return JSON.stringify([
        (sessionId ?? activeSessionId ?? '__default_session__').trim() ||
            '__default_session__',
        (taskId ?? activeTaskId ?? '__default_task__').trim() || '__default_task__',
        mutationWorktreeRoot(worktree)
    ]);
}
export function getMutationsSinceNote(sessionId, taskId, worktree) {
    return (mutationsByScope.get(mutationScopeKey(sessionId, taskId, worktree)) ?? 0);
}
function bumpMutationsSinceNote(sessionId, taskId, worktree) {
    const key = mutationScopeKey(sessionId, taskId, worktree);
    const next = (mutationsByScope.get(key) ?? 0) + 1;
    mutationsByScope.set(key, next);
    mutationsSinceNote = next;
    return next;
}
function resetMutationsSinceNote(sessionId, taskId, worktree) {
    const sid = (sessionId ?? activeSessionId ?? '__default_session__').trim() ||
        '__default_session__';
    const tid = (taskId ?? activeTaskId ?? '__default_task__').trim() || '__default_task__';
    if (worktree && worktree.trim() !== '') {
        mutationsByScope.set(mutationScopeKey(sid, tid, worktree), 0);
    }
    for (const existingKey of Array.from(mutationsByScope.keys())) {
        try {
            const [kSid, kTid] = JSON.parse(existingKey);
            if (kSid === sid && kTid === tid) {
                mutationsByScope.set(existingKey, 0);
            }
        }
        catch {
            // ignore malformed key
        }
    }
    mutationsSinceNote = 0;
}
export function resetState() {
    activeSessionId = null;
    activeTaskId = null;
    mutationsSinceNote = 0;
    mutationsByScope.clear();
    scopedActiveTasks.clear();
    clearPendingPrefetch();
    pendingPrefetchRefusals = 0;
    beforeHandledTouches.clear();
    openCodeSessionStream = false;
    sessionParents.clear();
    resolvedSessionRoots.clear();
    unresolvedSessionLookups.clear();
    sessionParentFolders.clear();
    endedSessions.clear();
    startReportsStarted.clear();
    openCodeReports = Promise.resolve();
    clearAllCompactionReports();
    resetAllSessionEpochs();
}
export function resetClientForTesting() {
    mcpClient = undefined;
    heldRules.clear();
    startHandoffsToShow.clear();
    startHandoffsTaken.clear();
    startsKept.clear();
    noteWanted = false;
    pendingStartReports.clear();
    startReportsStarted.clear();
    openCodeReports = Promise.resolve();
    clearAllCompactionReports();
    openCodeSessionsHere.clear();
    openCodeChildrenElsewhere.clear();
    pluginCtx = null;
    resetState();
}
export function getTrackingState(worktree) {
    return {
        activeTaskId,
        activeSessionId,
        mutationsSinceNote: worktree === undefined
            ? mutationsSinceNote
            : getMutationsSinceNote(activeSessionId, activeTaskId, worktree)
    };
}
// ──────────────────────────────────────────────────────────────────────
// Daemon memory advisory (#140)
// ──────────────────────────────────────────────────────────────────────
/** Structured marker the daemon writes on its error/diagnostic channel when
 *  it reports buffer-pool / RSS pressure. Memory payloads and tool-result
 *  rows never carry it, so matching it can never misfire on user content. */
export const DAEMON_MEMORY_ADVICE_MARKER = 'NEUROSTRATA_ADVICE[daemon_memory]';
/** One advisory per session per window: repeated pressure is one message,
 *  not one per errored request. */
const ADVISORY_THROTTLE_MS = 10 * 60 * 1000;
let advisoryLastShown = 0;
/** Undelivered file-touch entries the plugin still holds. */
export function pendingPrefetchCountForTesting() {
    return pendingPrefetchDeliveries.size;
}
/** Undelivered entries held for one session (symbol bucket for sessionless). */
export function pendingPrefetchCountForSessionForTesting(sessionId) {
    return (pendingPrefetchKeysBySession.get(sessionId ?? SESSIONLESS_PENDING_KEY)
        ?.size ?? 0);
}
/** New touches refused because every session held only its last entry. */
export function pendingPrefetchRefusalCountForTesting() {
    return pendingPrefetchRefusals;
}
/** The pool's bounds, so tests derive from them instead of hardcoding. */
export function pendingPrefetchLimitsForTesting() {
    return { perSession: PENDING_PREFETCH_MAX, total: PENDING_PREFETCH_TOTAL_MAX };
}
/** Test-only: seeds an oversize prestate through the same index the live
 *  pool uses, so the next insert must restore the invariant. */
export function seedOversizePendingPrefetchForTesting(sessionId, count) {
    for (let i = 0; i < count; i++) {
        const key = `seed:${sessionId}:${i}`;
        const entry = { session: { session_id: sessionId } };
        deletePendingPrefetch(key);
        pendingPrefetchDeliveries.set(key, entry);
        indexPendingKey(key, pendingSessionId(entry.session));
    }
}
export function resetAdvisoryStateForTesting() {
    advisoryLastShown = 0;
}
/** Drain the live client's pending advisory (if any). Returns-and-clears. */
export function flushPendingDaemonAdvisory() {
    return mcpClient?.flushPendingAdvisory() ?? null;
}
/** Pull the daemon memory advisory out of the error/diagnostic channel.
 * Only text carrying the marker is inspected — memory payloads and result
 * rows are never matched, so a memory that merely discusses
 * `NEUROSTRATA_BUFFER_POOL_BYTES` cannot synthesize an advisory. Returns the
 * guidance string once per 10-minute window, or `null` when already shown
 * or absent. */
export function extractDaemonMemoryAdvisory(errorChannelText, nowMs = Date.now()) {
    if (!errorChannelText ||
        !errorChannelText.includes(DAEMON_MEMORY_ADVICE_MARKER)) {
        return null;
    }
    if (advisoryLastShown > 0 &&
        nowMs - advisoryLastShown < ADVISORY_THROTTLE_MS) {
        return null;
    }
    advisoryLastShown = nowMs;
    return [
        '[NeuroStrata — DAEMON MEMORY ADVISORY]',
        'The daemon reports buffer-pool or RSS pressure.',
        "Raise NEUROSTRATA_BUFFER_POOL_BYTES (or the daemon's configured store.buffer_pool_bytes) and restart the daemon; repeated advisories are suppressed for 10 minutes."
    ].join(' ');
}
const WS_RECALL_EXCLUDED_HEADINGS = new Set([
    'AST',
    'Governing',
    'File',
    'Active',
    'End',
    'Plugin',
    'Working',
    'GC',
    'Tool'
]);
function isAsciiRecallKind(kind) {
    if (!kind || WS_RECALL_EXCLUDED_HEADINGS.has(kind))
        return false;
    const first = kind.charCodeAt(0);
    const firstAlpha = (first >= 65 && first <= 90) || (first >= 97 && first <= 122);
    if (!firstAlpha)
        return false;
    for (let i = 1; i < kind.length; i++) {
        const code = kind.charCodeAt(i);
        const ok = (code >= 65 && code <= 90) ||
            (code >= 97 && code <= 122) ||
            (code >= 48 && code <= 57) ||
            code === 95 ||
            code === 45;
        if (!ok)
            return false;
    }
    return true;
}
function splitFirstToken(input) {
    const trimmed = input.trim();
    for (let i = 0; i < trimmed.length; i++) {
        const ch = trimmed.charCodeAt(i);
        if (ch === 32 || ch === 9 || ch === 10 || ch === 13) {
            return [trimmed.slice(0, i), trimmed.slice(i + 1).trim()];
        }
    }
    return [trimmed, ''];
}
export function wsRecallMemoryIds(block) {
    const ids = [];
    const prefix = '[NeuroStrata';
    let cursor = 0;
    while (cursor < block.length) {
        const open = block.indexOf(prefix, cursor);
        if (open < 0)
            break;
        const afterPrefix = open + prefix.length;
        const nextChar = block.charCodeAt(afterPrefix);
        if (nextChar !== 32 && nextChar !== 9) {
            cursor = afterPrefix;
            continue;
        }
        const close = block.indexOf(']', afterPrefix + 1);
        if (close < 0)
            break;
        const newline = block.indexOf('\n', afterPrefix + 1);
        if (newline >= 0 && newline < close) {
            cursor = newline + 1;
            continue;
        }
        const inner = block.slice(afterPrefix + 1, close).trim();
        cursor = close + 1;
        if (!inner || inner.includes('—') || inner.includes('|'))
            continue;
        const [firstToken, afterFirst] = splitFirstToken(inner);
        let rest = '';
        if (firstToken === 'Golden') {
            const [secondToken, afterSecond] = splitFirstToken(afterFirst);
            if (secondToken !== 'Rule')
                continue;
            rest = afterSecond;
        }
        else if (isAsciiRecallKind(firstToken)) {
            rest = afterFirst;
        }
        else {
            continue;
        }
        const validFromIdx = rest.indexOf('(valid_from');
        if (validFromIdx >= 0) {
            rest = rest.slice(0, validFromIdx).trim();
        }
        if (!rest || rest === 'Manifest')
            continue;
        const [memId] = splitFirstToken(rest);
        if (memId && !memId.startsWith('('))
            ids.push(memId);
    }
    return [...new Set(ids)].slice(0, 8);
}
async function dehydrateWorkingSetRecall(scope, block) {
    if (!block)
        return block;
    try {
        const state = await loadWorkingSet(scope);
        const result = wsRecallStub(state, block, wsRecallMemoryIds(block));
        if (!result.changed)
            return block;
        await persistWorkingSet(scope, sweepWorkingSet(state));
        return result.text;
    }
    catch {
        return block;
    }
}
function workingSetHookScope(config, sessionId) {
    if (!sessionId)
        return null;
    const projectRoot = effectiveProjectRoot(config);
    const projectId = wsProjectId(projectRoot);
    if (projectId === null)
        return null;
    const scope = {
        projectRoot,
        projectId,
        namespace: config.namespace,
        sessionId,
        epoch: currentSessionEpoch(sessionId)
    };
    return wsScope(scope);
}
const sessionEpochs = new Map();
const workingSetInjectionFingerprints = new Map();
function workingSetInjectionKey(scope) {
    return JSON.stringify([
        scope.projectId,
        scope.namespace,
        scope.sessionId,
        scope.epoch
    ]);
}
function rememberWorkingSetInjection(scope, fingerprint) {
    const key = workingSetInjectionKey(scope);
    workingSetInjectionFingerprints.delete(key);
    workingSetInjectionFingerprints.set(key, fingerprint);
    while (workingSetInjectionFingerprints.size > WORKING_SET_MAX_INJECTION_KEYS) {
        const oldest = workingSetInjectionFingerprints.keys().next().value;
        if (oldest === undefined)
            break;
        workingSetInjectionFingerprints.delete(oldest);
    }
}
function forgetWorkingSetInjections(sessionId) {
    // Injection keys are only ever written for a real session id (the scope
    // rejects an empty one), so a sessionless call has nothing to forget. It
    // must not match a real session literally named '__default__' (F0467).
    if (!sessionId)
        return;
    for (const key of workingSetInjectionFingerprints.keys()) {
        const scope = JSON.parse(key);
        if (scope[2] === sessionId)
            workingSetInjectionFingerprints.delete(key);
    }
}
function sessionEpochState(sessionId) {
    // One key type for "no session": a unique symbol can never collide with a
    // real session id, not even one literally named '__default__' (F0467).
    const sid = sessionId ?? SESSIONLESS_PENDING_KEY;
    let state = sessionEpochs.get(sid);
    if (!state) {
        state = { epoch: 0, baselineInjectedEpoch: -1, seenFiles: new Set() };
        sessionEpochs.set(sid, state);
    }
    return state;
}
/** Current epoch for a session (starts at 0, incremented by compaction). */
export function currentSessionEpoch(sessionId) {
    return sessionEpochState(sessionId).epoch;
}
/** Increment the epoch and clear seen files so the next context hook re-injects. */
export function incrementSessionEpoch(sessionId) {
    const st = sessionEpochState(sessionId);
    st.epoch += 1;
    st.seenFiles.clear();
    st.baselineInjectedEpoch = -1;
    forgetWorkingSetInjections(sessionId);
    // A new epoch is a new context: nothing pending from the old one can be
    // delivered or given back usefully.
    clearPendingPrefetchForSession(sessionId);
}
export function sessionSeenFiles(sessionId) {
    return sessionEpochState(sessionId).seenFiles;
}
export function resetSessionEpoch(sessionId) {
    sessionEpochs.delete(sessionId ?? SESSIONLESS_PENDING_KEY);
    forgetWorkingSetInjections(sessionId);
    clearPendingPrefetchForSession(sessionId);
}
export function resetAllSessionEpochs() {
    sessionEpochs.clear();
    workingSetInjectionFingerprints.clear();
}
/** One wait per project: OpenCode starts the daemon, through its MCP server,
 *  once per project, beside the first model call. A daemon that stops later is
 *  not waited for. */
const startWaits = new Map();
/** `waitForStart`, then the token again: on its first start ever the daemon
 *  makes the token file during the wait. */
async function waitForDaemon(client, background = false) {
    // Another project can be set up during the wait.
    const own = config;
    const waited = await client.waitForStart(background);
    rereadToken(client, own);
    return waited;
}
function rereadToken(client, { bearerToken, tokenFile } = config) {
    const token = bearerToken ?? loadDaemonToken(tokenFile);
    if (token)
        client.replaceToken(token);
}
/** Whether a start can show a whole rule without the daemon, and so needs no
 *  wait. A block that only names rules has no rule line. */
const hasSavedRules = () => !!savedRulesBlock(effectiveProjectRoot(config), config.namespace)?.includes('\n  - ');
/** Sends the queued reports in the order of the others, or two calls could
 *  send the same one. A start reported before the daemon was up is among them;
 *  its answer names the handoffs. */
const sendQueuedStarts = (client) => finishedWithin(queueOpenCodeReport(async () => {
    await client.flushWatchedSessionEvents();
}), SESSION_EVENT_TIMEOUT_MS);
/** The wait to share, or nothing once it is over. With saved rules to show it
 *  goes on beside the calls; one that finds it running sends the queued start
 *  itself, so the first call with the daemon has the handoffs. */
function waitForProjectDaemon(projectRoot) {
    const client = mcpClient;
    if (!client)
        return null;
    let wait = startWaits.get(projectRoot);
    const running = wait !== undefined;
    if (wait === undefined) {
        wait = (async () => {
            if (await waitForDaemon(client, hasSavedRules()))
                await sendQueuedStarts(client);
        })()
            .catch(() => { })
            .finally(() => startWaits.set(projectRoot, null));
        startWaits.set(projectRoot, wait);
    }
    if (!wait || !hasSavedRules())
        return wait;
    if (!running)
        return null;
    rereadToken(client);
    return sendQueuedStarts(client);
}
/**
 * `session.hook("context")` handler. Reads `.NeuroStrata/active_session.json`
 * from the project root. Every event gets the daemon's Golden Rules as a block
 * of their own, whatever state the session file is in. An event with `system`
 * and `messages` lists (OpenCode) also gets the `[NeuroStrata Active Context]`
 * frame on every call, because the host rebuilds both lists for each model
 * call. Any other event gets the frame only when it changed.
 */
export async function sessionContextHandler(event, config) {
    const daemonStart = waitForProjectDaemon(effectiveProjectRoot(config));
    if (daemonStart)
        await daemonStart;
    const sessionId = asString(event?.sessionID ?? event?.session_id);
    if (sessionId) {
        const folder = effectiveProjectRoot(config);
        if (sessionParentLookupNeeded(sessionId, folder))
            await resolveSessionParent(sessionId, folder);
        if (!startReportsStarted.has(sessionId) &&
            !pendingStartReports.has(sessionId) &&
            !sessionParents.has(sessionId) &&
            !endedSessions.has(sessionId) &&
            !openCodeChildrenElsewhere.has(sessionId) &&
            mcpClient &&
            config.namespace) {
            const body = {
                namespace: config.namespace,
                session_id: sessionId,
                folder,
                kind: 'start'
            };
            claimStartReport(sessionId);
            trackPendingStartReport(sessionId, queueOpenCodeReport(mcpClient.queueSessionEvent(body, folder)));
        }
        if (pendingStartReports.has(sessionId)) {
            await awaitPendingStartReport(sessionId);
        }
        if (hasPendingCompactionReport(sessionId)) {
            await awaitCompactionReport(sessionId);
        }
    }
    if (!event || typeof event !== 'object')
        return;
    // Each delivery is on its own: a host list that refuses one never blocks
    // the host's hook or the others.
    try {
        injectStartHandoffs(event, sessionId);
    }
    catch { }
    const block = await rulesBlockAfter(config.namespace, effectiveProjectRoot(config), deliverTaskFrame(event, config, sessionId), 
    // A daemon that came up late has not had this session's start yet.
    async () => sessionId && mcpClient?.flushOwnSessionEvents?.(sessionId));
    try {
        injectStartHandoffs(event, sessionId);
    }
    catch { }
    try {
        if (block !== '' && !Array.isArray(event.system))
            ensureContextSink(event);
        upsertRulesBlock(event, block);
    }
    catch { }
}
/** Gives an event without a place for context an empty `additionalContext`. */
function ensureContextSink(event) {
    if (!Array.isArray(event.context) &&
        typeof event.content !== 'string' &&
        typeof event.additionalContext !== 'string')
        event.additionalContext = '';
}
/** The context hook's task frame, without the Golden Rules. */
async function deliverTaskFrame(event, config, sessionId) {
    const scope = workingSetHookScope(config, sessionId);
    if (!scope)
        return;
    const loaded = wsReadParent(scope);
    if (loaded.status !== 'valid' || !loaded.parent)
        return;
    const active = sessionOwnParent(loaded.parent, scope.sessionId);
    const cycle = await runWorkingSetContextCycleInternal(scope, true);
    if (Array.isArray(event.system) && Array.isArray(event.messages)) {
        // OpenCode builds both lists anew for each model call, so the frame goes
        // into every call. An unchanged call folds no messages.
        const state = await loadWorkingSet(scope);
        // The cycle reloads the parent after loading state; a parent field that
        // changed in between must not leave us rendering from the stale capture.
        const reloaded = wsReadParent(scope);
        const deliveredParent = reloaded.status === 'valid' && reloaded.parent
            ? sessionOwnParent(reloaded.parent, scope.sessionId)
            : active;
        const delta = renderWorkingSetDeltaFrame(state, deliveredParent);
        if (!workingSetFrameHasContent(delta.text)) {
            // A host that stores its lists would go on showing a finished task.
            const own = event.messages.findIndex(wsIsOwnMessage);
            if (own !== -1)
                event.messages.splice(own, 1);
            return;
        }
        // The plugin's own frame is not history, so it does not count there. A
        // subagent saves no frame, so it cannot tell a change: it folds nothing.
        // A call that just took the shared slot over from another session (or
        // wrote the first record) has no own history to fold either: the frame
        // it sends is all this session has.
        if (cycle.changed &&
            cycle.hadOwnState &&
            sessionOwnsRootSlot(scope.sessionId))
            event.messages = projectWorkingSetMessages(event.messages.filter((message) => !wsIsOwnMessage(message)), state).messages;
        upsertWorkingSetMessageTailDelta(event.messages, delta.text);
        if (!cycle.changed)
            return;
        // The in-memory resend mark must name the frame the cycle comparator
        // will re-derive from this same reloaded state, not the pre-reload
        // cycle fingerprint.
        rememberWorkingSetInjection(scope, renderWorkingSetFrame(state, deliveredParent).fingerprint);
    }
    else {
        if (cycle.changed && workingSetFrameHasContent(cycle.frame))
            ensureContextSink(event);
        if (!deliverWorkingSetFrame(event, cycle.frame, cycle.changed) ||
            !cycle.changed)
            return;
        rememberWorkingSetInjection(scope, cycle.fingerprint);
    }
    sessionEpochState(sessionId).baselineInjectedEpoch = scope.epoch;
}
/** `session.hook("prompt")` handler: activate anchors before the model call. */
export async function sessionPromptHandler(event, config) {
    const idle = { changed: false, activatedIds: [] };
    const sessionId = asString(event?.sessionID ?? event?.session_id);
    const scope = workingSetHookScope(config, sessionId);
    if (!scope || !event || typeof event !== 'object')
        return idle;
    try {
        const promptText = wsMessageText(event.prompt ?? event.text ?? event.message ?? event.userPrompt ?? event);
        const cycle = await runWorkingSetPromptCycle({
            scope,
            promptText,
            turnId: asString(event.turnID ?? event.turnId ?? event.turn_id),
            eventId: asString(event.eventID ?? event.eventId ?? event.id)
        });
        return { changed: cycle.changed, activatedIds: cycle.activatedIds };
    }
    catch {
        return idle;
    }
}
/**
 * `session.hook("compaction")` handler. Increments the session epoch and
 * clears seen files, so the very next context hook re-injects the active
 * task / rules baseline.
 */
export async function sessionCompactionHandler(event, config) {
    const sessionId = asString(event?.sessionID ?? event?.session_id);
    incrementSessionEpoch(sessionId);
    if (sessionId &&
        sessionParentLookupNeeded(sessionId, effectiveProjectRoot(config)))
        await resolveSessionParent(sessionId, effectiveProjectRoot(config));
    // The event stream reports the compaction (session.compaction.ended),
    // which starts the daemon's recall epoch over; without a stream this
    // hook reports it instead.
    if (sessionId && openCodeSessionStream) {
        expectCompactionEvent(sessionId);
    }
    if (!openCodeSessionStream && sessionId && mcpClient && config.namespace) {
        const folder = effectiveProjectRoot(config);
        const body = {
            namespace: config.namespace,
            session_id: sessionId,
            folder,
            kind: 'compact',
            ...(sessionParents.has(sessionId) ? { recall_only: true } : {})
        };
        const report = queueOpenCodeReport(mcpClient.queueSessionEvent(body, folder));
        trackCompactionReport(sessionId, report);
        await awaitCompactionReport(sessionId);
    }
    const scope = workingSetHookScope(config, sessionId);
    if (!scope || wsReadParent(scope).status !== 'valid')
        return;
    try {
        await runWorkingSetContextCycleInternal(scope, false);
        if (event && typeof event === 'object') {
            const parent = wsActiveParent(scope);
            event.result = {
                summary: renderWorkingSetCompactionSummary(await loadWorkingSet(scope), parent)
            };
        }
    }
    catch {
        // Compaction remains best-effort; the next context hook can retry.
    }
}
// ──────────────────────────────────────────────────────────────────────
// Bug 5: execute.before / execute.after recall delivery
// ──────────────────────────────────────────────────────────────────────
export const pendingRecallBlocks = [];
export const pendingRecallByCall = new Map();
function extractRecallCallKey(primary, secondary) {
    for (const src of [primary, secondary]) {
        if (!src)
            continue;
        const id = asString(src.callID) ??
            asString(src.call_id) ??
            asString(src.toolCallId) ??
            asString(src.tool_call_id) ??
            asString(src.id);
        if (id)
            return `call:${id}`;
    }
    return undefined;
}
function extractRecallSessionKey(primary, secondary) {
    for (const src of [primary, secondary]) {
        if (!src)
            continue;
        const sid = asString(src.sessionID) ?? asString(src.session_id);
        if (sid)
            return `session:${sid}`;
    }
    return undefined;
}
function enqueuePendingRecall(block, outerInput, innerArgs) {
    if (pendingRecallBlocks.length === 0) {
        pendingRecallByCall.clear();
    }
    pendingRecallBlocks.push(block);
    const key = extractRecallCallKey(outerInput, innerArgs) ??
        extractRecallSessionKey(outerInput, innerArgs);
    if (key) {
        pendingRecallByCall.set(key, block);
    }
}
function consumePendingRecall(meta, target) {
    if (pendingRecallBlocks.length === 0) {
        pendingRecallByCall.clear();
    }
    const afterTool = asString(meta?.tool) ??
        asString(meta?.tool_name) ??
        asString(meta?.name) ??
        asString(target?.tool) ??
        asString(target?.tool_name);
    if (afterTool && !isFileTouchTool(afterTool)) {
        return undefined;
    }
    const removeFromArray = (val) => {
        const idx = pendingRecallBlocks.indexOf(val);
        if (idx !== -1)
            pendingRecallBlocks.splice(idx, 1);
    };
    const callKey = extractRecallCallKey(meta, target);
    if (callKey) {
        const matched = pendingRecallByCall.get(callKey);
        if (matched !== undefined) {
            pendingRecallByCall.delete(callKey);
            removeFromArray(matched);
        }
        return matched;
    }
    const sessionKey = extractRecallSessionKey(meta, target);
    if (sessionKey) {
        const matched = pendingRecallByCall.get(sessionKey);
        if (matched !== undefined) {
            pendingRecallByCall.delete(sessionKey);
            removeFromArray(matched);
            return matched;
        }
        if (pendingRecallByCall.size > 0) {
            return undefined;
        }
    }
    const shifted = pendingRecallBlocks.shift();
    if (shifted !== undefined) {
        for (const [k, v] of pendingRecallByCall.entries()) {
            if (v === shifted) {
                pendingRecallByCall.delete(k);
                break;
            }
        }
    }
    return shifted;
}
/** Strip a git header's quoting and tab-separated timestamp. */
function cleanPatchPath(value) {
    const tab = value.indexOf('\t');
    let path = (tab === -1 ? value : value.slice(0, tab)).trim();
    if (path.length >= 2 && path.startsWith('"') && path.endsWith('"'))
        path = path.slice(1, -1);
    return path;
}
/** Strip a unified-diff header path's `a/`/`b/` prefix. Only `---`/`+++`
 *  header paths carry it: a `*** Update File:` path is literal, so a file
 *  genuinely named `a/src/x.ts` must keep its prefix. */
function stripDiffHeaderPrefix(path) {
    return path.startsWith('a/') || path.startsWith('b/') ? path.slice(2) : path;
}
function isPatchSpace(ch) {
    return ch !== undefined && /\s/u.test(ch);
}
/** Index of the first non-space at or after `start`. A per-character scan,
 *  so adversarial padding costs one step per character, never backtracking. */
function skipPatchSpaces(value, start) {
    let i = start;
    while (i < value.length && isPatchSpace(value[i]))
        i++;
    return i;
}
/** The path of a `*** Update/Add/Delete File:` or `*** Move to:` line, or
 *  null when the line is not one. */
function patchMarkerPath(line) {
    if (!line.startsWith('***'))
        return null;
    let i = skipPatchSpaces(line, 3);
    if (i === 3)
        return null;
    const wordStart = i;
    while (i < line.length && !isPatchSpace(line[i]))
        i++;
    const word = line.slice(wordStart, i);
    if (word !== 'Update' &&
        word !== 'Add' &&
        word !== 'Delete' &&
        word !== 'Move')
        return null;
    const secondStart = skipPatchSpaces(line, i);
    // No separator between the two words (`*** UpdateFile:`) is malformed:
    // the second token must start strictly after the first one ends.
    if (secondStart === i)
        return null;
    i = secondStart;
    while (i < line.length && !isPatchSpace(line[i]) && line[i] !== ':')
        i++;
    const second = line.slice(secondStart, i);
    if (word === 'Move' ? second !== 'to' : second !== 'File')
        return null;
    if (line[i] !== ':')
        return null;
    i = skipPatchSpaces(line, i + 1);
    return i < line.length ? line.slice(i) : null;
}
/** The path of a `--- ` or `+++ ` diff header line, or null. */
function diffHeaderPath(line, marker) {
    if (!line.startsWith(marker))
        return null;
    const i = skipPatchSpaces(line, 3);
    if (i === 3)
        return null;
    return i < line.length ? line.slice(i) : null;
}
function isUnifiedHunkHeader(line) {
    return /^@@ -\d+(?:,\d+)? \+\d+(?:,\d+)? @@(?: .*)?$/.test(line);
}
function isDiffIndexLine(line) {
    return /^index [0-9a-f]{4,}\.\.[0-9a-f]{4,}(?: [0-7]{6})?$/.test(line);
}
function isDiffGitHeader(line) {
    if (!line.startsWith('diff --git '))
        return false;
    const rest = line.slice('diff --git '.length);
    const tokens = [];
    let i = 0;
    while (i < rest.length) {
        if (rest[i] === '"') {
            let j = i + 1;
            while (j < rest.length && rest[j] !== '"')
                j++;
            if (j >= rest.length)
                return false;
            tokens.push(rest.slice(i, j + 1));
            i = j + 1;
            if (i < rest.length && rest[i] !== ' ')
                return false;
        }
        else {
            let j = i;
            while (j < rest.length && rest[j] !== ' ')
                j++;
            if (j === i)
                return false;
            tokens.push(rest.slice(i, j));
            i = j;
        }
        if (i < rest.length) {
            if (rest[i] !== ' ')
                return false;
            i++;
            if (i >= rest.length)
                return false;
        }
    }
    if (tokens.length !== 2)
        return false;
    return tokens.every((t) => {
        const v = t.startsWith('"') && t.endsWith('"') ? t.slice(1, -1) : t;
        return (v.startsWith('a/') || v.startsWith('b/')) && v.length > 2;
    });
}
function isDiffModeLine(line) {
    return /^(?:(?:old|new) mode [0-7]{6,}|(?:new|deleted) file mode [0-7]{6,})$/.test(line);
}
function isDiffSimilarityLine(line) {
    return /^(?:similarity|dissimilarity) index (?:100|[1-9]?\d)%$/.test(line);
}
function isDiffNameStatusLine(line) {
    return /^(?:(?:rename|copy) (?:from|to) \S.*)$/.test(line);
}
function hasPatchStructure(lines) {
    return lines.some((line) => isUnifiedHunkHeader(line) ||
        isDiffGitHeader(line) ||
        isDiffIndexLine(line) ||
        isDiffModeLine(line) ||
        isDiffSimilarityLine(line) ||
        isDiffNameStatusLine(line));
}
/** Lines strictly inside a matched `*** Begin Patch`/`*** End Patch`
 *  envelope. A Begin while one is already open is ignored, so a second
 *  unterminated Begin never re-enters the first envelope. Spans are
 *  disjoint, so marking costs one step per line. */
function matchedEnvelopeLines(lines) {
    const inside = new Array(lines.length).fill(false);
    let open = -1;
    for (let i = 0; i < lines.length; i++) {
        if (lines[i] === '*** Begin Patch') {
            if (open < 0)
                open = i;
        }
        else if (lines[i] === '*** End Patch' && open >= 0) {
            for (let j = open + 1; j < i; j++)
                inside[j] = true;
            open = -1;
        }
    }
    return inside;
}
/** Every file a patch names: each `*** Update/Add/Delete File:` header and
 *  `*** Move to:` target inside a real `*** Begin Patch`/`*** End Patch`
 *  envelope (exact lines), or a raw patch fragment whose first non-empty line
 *  is a patch marker and that contains patch structure; or a unified diff's
 *  paired `--- a/` / `+++ b/` headers anchored by a real `@@` hunk header or
 *  real diff metadata. Decoys/prose are not mistaken for files. */
function extractPatchPaths(raw) {
    if (typeof raw !== 'string')
        return [];
    const lines = raw.split(/\r?\n/u);
    const paths = [];
    const firstNonEmpty = lines.findIndex((l) => l.trim() !== '');
    const begin = lines.indexOf('*** Begin Patch');
    const inPatchEnvelope = matchedEnvelopeLines(lines);
    const rawFragment = begin < 0 &&
        firstNonEmpty >= 0 &&
        patchMarkerPath(lines[firstNonEmpty]) !== null &&
        hasPatchStructure(lines);
    for (let i = 0; i < lines.length; i++) {
        if (lines[i] === '*** Begin Patch' || lines[i] === '*** End Patch')
            continue;
        const marker = patchMarkerPath(lines[i]);
        if (marker !== null) {
            if (inPatchEnvelope[i] || rawFragment) {
                const path = cleanPatchPath(marker);
                if (path)
                    paths.push(path);
            }
            continue;
        }
        const from = diffHeaderPath(lines[i], '---');
        const to = i + 1 < lines.length ? diffHeaderPath(lines[i + 1], '+++') : null;
        if (from === null || to === null)
            continue;
        const prev = i > 0 ? lines[i - 1] : '';
        const next = i + 2 < lines.length ? lines[i + 2] : '';
        const anchored = isUnifiedHunkHeader(next) ||
            isDiffGitHeader(prev) ||
            isDiffIndexLine(prev) ||
            isDiffModeLine(prev) ||
            isDiffSimilarityLine(prev) ||
            isDiffNameStatusLine(prev);
        if (!anchored)
            continue;
        const fromRaw = cleanPatchPath(from);
        const toRaw = cleanPatchPath(to);
        // Paired-prefix law: old side carries a/ (or /dev/null), new side b/ (or /dev/null).
        if (fromRaw.startsWith('b/') || toRaw.startsWith('a/'))
            continue;
        const fromPath = stripDiffHeaderPrefix(fromRaw);
        const toPath = stripDiffHeaderPrefix(toRaw);
        // `/dev/null` is the absence of a side (an add or a delete), not a file.
        if (fromPath && fromPath !== '/dev/null')
            paths.push(fromPath);
        if (toPath && toPath !== '/dev/null')
            paths.push(toPath);
        i++;
    }
    return [...new Set(paths)].filter(Boolean);
}
/** The files a tool call touches: its one path field, else every file its
 *  patch text names. */
export function extractFilePaths(args, altArgs, rawPatch) {
    for (const a of altArgs ? [args, altArgs] : [args]) {
        const one = asString(a.file_path) ??
            asString(a.filePath) ??
            asString(a.path) ??
            asString(a.notebook_path) ??
            asString(a.Path) ??
            asString(a.TargetFile) ??
            asString(a.AbsolutePath);
        if (one)
            return [one];
        for (const raw of [
            a.patchText ?? a.patch ?? a.diff ?? a.input,
            rawPatch,
            // Codex CLI's PreToolUse hook sends apply_patch as {"command": "<patch>"}.
            a.command
        ]) {
            const paths = extractPatchPaths(raw);
            if (paths.length > 0)
                return paths;
        }
    }
    return [];
}
/**
 * Tool-name extraction for execute.after events. OpenCode V2 passes
 * `event.name`; V1 / Claude / Hermes pass `event.tool` / `event.tool_name`.
 * `event.toolName` is checked first.
 */
export function extractToolName(event) {
    return (asString(event?.toolName) ??
        asString(event?.tool) ??
        asString(event?.name) ??
        asString(event?.tool_name) ??
        asString(event?.action) ??
        asString(event?.command) ??
        '');
}
/** Native NeuroStrata control-plane tools: never nudge on these. */
const NEUROSTRATA_NATIVE_TOOLS = new Set([
    'neurostrata_task_claim',
    'neurostrata_task_update',
    'neurostrata_task_complete',
    'neurostrata_add_memory',
    'neurostrata_archive_memory',
    'neurostrata_supersede_memory',
    'neurostrata_update_memory',
    'neurostrata_guard_validate',
    'neurostrata_memories_for_file',
    'neurostrata_locate',
    'neurostrata_task_get'
]);
/**
 * Read this session's active task_id from `.NeuroStrata/active_session.json`
 * so the plugin can forward it as parent_task_id on candidate submission,
 * reaching the server-side auto-commit gate (task_id.is_some()) from the live
 * hook. The session's own entry counts first; without one, a file carrying the
 * per-session map yields nothing (#517), and a file an older daemon wrote
 * without the map keeps the top-level task.
 */
export function readActiveTaskId(projectRoot, sessionId) {
    const sessionPath = join(projectRoot, '.NeuroStrata', 'active_session.json');
    if (!existsSync(sessionPath))
        return null;
    try {
        const active = asRecord(JSON.parse(readFileSync(sessionPath, 'utf8')));
        const own = sessionOwnClaim(active, sessionId ?? undefined)?.taskId;
        if (own)
            return own;
        // The daemon's per-session map is authoritative: with no own entry the
        // top-level task may belong to another session, so it is not surfaced
        // (#517). A file without the map (an older daemon) keeps it.
        if (hasSessionsMap(active))
            return null;
        return asString(active?.task_id ?? active?.active_task_id) || null;
    }
    catch {
        return null;
    }
}
const executeAfterHandler = async (output, secondArg) => {
    // The host may pass (input, output) or a single `output`/`event` argument
    // whose `.output` holds the real output. Resolve metadata and target object.
    const hasSecondObject = secondArg !== undefined &&
        secondArg !== null &&
        typeof secondArg === 'object';
    const meta = asRecord(output);
    let target = hasSecondObject ? secondArg : output;
    if (!hasSecondObject &&
        target &&
        typeof target === 'object' &&
        target.output !== undefined &&
        typeof target.output === 'object') {
        target = target.output;
    }
    const targetRec = asRecord(target);
    const event = target;
    // Resolve the tool name from BOTH arguments (issue #311): in the
    // two-argument (input, output) form Code Mode hosts carry the name on the
    // input argument, while the output argument holds the result text.
    const toolName = canonicalToolName(extractToolName(event) || extractToolName(output));
    // OpenCode V2 envelope: { name, callID, args, status, result: { content, output, metadata } }
    // Read raw tool text in priority order. OpenCode v2.2.6 delivers
    // `event.result.content` as an array of content parts `[{ type: "text", text: ... }]`.
    const rawText = typeof event?.result?.content === 'string'
        ? event.result.content
        : Array.isArray(event?.result?.content)
            ? event.result.content
                .filter((p) => p && p.type === 'text' && typeof p.text === 'string')
                .map((p) => p.text)
                .join('\n')
            : typeof event?.result?.output === 'string'
                ? event.result.output
                : typeof event?.output === 'string'
                    ? event.output
                    : typeof event?.result === 'string'
                        ? event.result
                        : typeof event?.response === 'string'
                            ? event.response
                            : typeof event?.content === 'string'
                                ? event.content
                                : '';
    const sessionId = asString(event?.sessionID ?? event?.session_id ?? meta?.sessionID ?? meta?.session_id);
    if (sessionId &&
        sessionParentLookupNeeded(sessionId, effectiveProjectRoot(config)))
        await resolveSessionParent(sessionId, effectiveProjectRoot(config));
    const epoch = currentSessionEpoch(sessionId);
    const scope = workingSetHookScope(config, sessionId);
    const resultContent = event?.result?.content;
    // J-22: empty content[] and all-empty text parts are not successful text
    // output — a blank tool result must not be reported as text to the model.
    const outputIsText = Array.isArray(resultContent)
        ? resultContent.length > 0 &&
            resultContent.every((part) => part && part.type === 'text' && typeof part.text === 'string') &&
            resultContent.some((part) => part.text !== '')
        : [
            event?.result?.output,
            event?.output,
            event?.result,
            event?.response,
            event?.content
        ].some((value) => typeof value === 'string');
    const nativeEventId = asString(event?.callID ??
        event?.call_id ??
        event?.toolCallId ??
        event?.tool_call_id ??
        event?.tool_use_id ??
        meta?.callID ??
        meta?.call_id ??
        meta?.toolCallId ??
        meta?.tool_call_id ??
        meta?.tool_use_id);
    const workingSetEventId = nativeEventId
        ? `opencode:execute.after:${nativeEventId}`
        : undefined;
    const toolInput = asRecord(event?.args ??
        event?.input ??
        event?.toolInput ??
        meta?.args ??
        meta?.input ??
        meta?.toolInput);
    const isError = event?.status === 'error' ||
        event?.isError === true ||
        targetRec?.isError === true ||
        asRecord(event?.result).isError === true;
    if (scope) {
        try {
            await runWorkingSetToolCycle({
                scope,
                turnId: asString(event?.turnID ?? event?.turn_id ?? meta?.turnID ?? meta?.turn_id),
                eventId: workingSetEventId,
                toolName,
                toolInput,
                rawText: outputIsText ? rawText : null,
                outputIsText,
                isError,
                advanceTurn: true
            });
        }
        catch {
            // Working-set collection is advisory and must not block tool execution.
        }
    }
    const suffixParts = [];
    // 1. Pending recall block delivered by execute.before (legacy V1 / Claude / Hermes).
    let pendingBlock = consumePendingRecall(meta, targetRec) ??
        (targetRec
            ? targetRec.neurostrataContext
            : undefined) ??
        (meta ? meta.neurostrataContext : undefined);
    if (pendingBlock && scope)
        pendingBlock = await dehydrateWorkingSetRecall(scope, pendingBlock);
    if (pendingBlock)
        suffixParts.push(pendingBlock);
    // 2. Task-intent nudge on non-NeuroStrata-native tools. Read-only
    //  inspection output is not user or assistant speech, so it never nudges
    //  either (issue #311): the reminder shares the intake gate.
    if (toolName !== '' &&
        !NEUROSTRATA_NATIVE_TOOLS.has(toolName) &&
        !isReadOnlyInspectionTool(toolName) &&
        config.intentDetection.injectReminder) {
        const signals = detectTaskIntentsLocal(rawText);
        if (signals.length > 0) {
            const markerList = signals.map((s) => s.marker).join(', ');
            suffixParts.push(`[NeuroStrata Plugin — TASK INTENT DETECTED]\nDetected intent markers: ${markerList} — consider creating a task to track this work.`);
        }
    }
    // 3. JIT file-touch recall (deduplicated per sessionId:agentId:epoch:absolutePath).
    if (toolName !== '' && isFileTouchTool(toolName)) {
        const filePath = event?.args?.path ??
            event?.args?.filePath ??
            event?.input?.path ??
            event?.toolInput?.path;
        if (filePath) {
            const fp = absoluteToolPath(String(filePath), agentDirFromCtx(pluginCtx));
            const resolved = {};
            const agentId = asString(event?.agent_id) ??
                asString(event?.agentId) ??
                (sessionId ? callerSession(sessionId).agentId : undefined);
            // The daemon scopes a subagent's context by (top-level session,
            // agent): a parent lifecycle reset must clear its child's ledger, and
            // two subagents of one session must not suppress each other's files
            // (F0388/F0390).
            const dedupKey = `${sessionId ?? '__no_session__'}:${agentId ?? ''}:${epoch}:${fp}`;
            const seen = sessionSeenFiles(sessionId);
            // A before-handler record for one of this path's memories, still
            // fresh and from this session and epoch, means the lookup for this
            // call already happened: consume it once (F0372).
            const pairSession = sessionId
                ? callerSession(sessionId).sessionId
                : undefined;
            if (consumeBeforeHandled(config.namespace, fp, pairSession, currentSessionEpoch(pairSession))) {
                // The before-handler already looked this file up for the call.
            }
            else if (!seen.has(dedupKey)) {
                let snippets = [];
                try {
                    const prefetchSessionId = sessionId
                        ? callerSession(sessionId).sessionId
                        : sessionId;
                    snippets = await prefetchMemoriesForFile(config.namespace, fp, {
                        recordLedgerDir: config.projectRoot,
                        resolved,
                        // A daemon reply lost in transit is not counted. The confirm
                        // comes before event.result is written below.
                        pending: true,
                        sessionId: prefetchSessionId,
                        ...(agentId ? { agentId } : {})
                    });
                    // Only mark the path as seen once the prefetch has actually run;
                    // a failed/empty prefetch leaves the path unmarked so a retry
                    // re-queries the governing memories.
                    seen.add(dedupKey);
                }
                catch {
                    snippets = [];
                }
                if (snippets.length > 0) {
                    let block = `[NeuroStrata File Context — ${resolved.path ?? fp}]\n${snippets.join('\n')}`;
                    if (scope)
                        block = await dehydrateWorkingSetRecall(scope, block);
                    suffixParts.push(block);
                }
            }
        }
    }
    const legacyPrefix = pendingBlock ? `${pendingBlock}\n\n` : '';
    const newSuffix = suffixParts.slice(pendingBlock ? 1 : 0).join('\n\n');
    const combined = rawText
        ? `${legacyPrefix}${rawText}${newSuffix ? '\n\n' + newSuffix : ''}`
        : `${legacyPrefix}${newSuffix}`;
    // Only mutate the event when there is actually something to prepend or
    // append; otherwise leave event.result.content / output / content untouched
    // (preserving the tool's original output, including V2 content arrays).
    const hasAnything = !!pendingBlock || newSuffix !== '';
    if (hasAnything && event && typeof event === 'object') {
        // OpenCode V2: mutate event.result.content in-place (and result.output).
        // Content stays a list of parts unless the host sent a string: OpenCode
        // maps over it, so writing a string there crashes the session.
        if (event.result && typeof event.result === 'object') {
            if (typeof event.result.content === 'string') {
                event.result.content = combined;
            }
            else {
                const nonText = Array.isArray(event.result.content)
                    ? event.result.content.filter((p) => p && p.type !== 'text')
                    : [];
                event.result.content = [...nonText, { type: 'text', text: combined }];
            }
            if (typeof event.result.output === 'string')
                event.result.output = combined;
        }
        if (typeof event.result === 'string')
            event.result = combined;
        if (typeof event.response === 'string')
            event.response = combined;
        // Preserve legacy top-level fields for V1 / Claude / Hermes harnesses.
        if (newSuffix !== '') {
            if (typeof event.additionalContext === 'string') {
                event.additionalContext +=
                    (event.additionalContext.length ? '\n' : '') + newSuffix;
                if (pendingBlock && !event.additionalContext.includes(pendingBlock)) {
                    event.additionalContext = `${pendingBlock}\n\n${event.additionalContext}`;
                }
            }
            else {
                event.additionalContext = suffixParts.join('\n\n');
            }
        }
        else if (pendingBlock && typeof event.additionalContext === 'string') {
            event.additionalContext = pendingBlock;
        }
        if (typeof event.output === 'string')
            event.output = combined;
        if (typeof event.content === 'string')
            event.content = combined;
    }
    // Wave 4: extract task-intent obligations from the tool output text and
    // post them fail-soft to the intake ledger (never blocks the tool output).
    if (config.intentDetection.enabled &&
        rawText &&
        !isReadOnlyInspectionTool(toolName)) {
        const activeTaskId = readActiveTaskId(effectiveProjectRoot(config), sessionId);
        const candidates = extractTurnCandidates({
            role: 'assistant',
            content: rawText,
            turn_id: sessionId ?? undefined,
            source_tool: toolName || undefined,
            parent_task_id: activeTaskId ?? undefined
        });
        if (candidates.length > 0) {
            await postTurnCandidates(candidates, config.namespace);
        }
    }
    return target ?? output;
};
const executeBeforeHandler = async (input) => {
    const toolName = canonicalToolName(input?.tool ??
        input?.tool_name ??
        input?.name ??
        input?.action ??
        input?.command ??
        '');
    const args = firstRecord(input?.input, input?.args, input);
    const altArgs = asRecord(input?.args);
    addSessionWorktree(toolName, args, effectiveProjectRoot(config));
    const hostSessionId = asString(input?.sessionID) ?? asString(input?.session_id);
    for (const target of new Set([args, altArgs]))
        stampHarnessSessionId(toolName, target, hostSessionId);
    // Bug 3: OpenCode V2 Code Mode execution inspection.
    if (isCodeExecTool(toolName)) {
        const code = String(input?.input?.code ?? input?.args?.code ?? input?.code ?? '');
        const inspection = inspectCodeModeExecution(code);
        if (inspection.id)
            activeTaskId = inspection.id;
        if (inspection.sessionId)
            activeSessionId = inspection.sessionId;
        if (inspection.taskClaimed && !inspection.id) {
            // Variable id: the real task id is only known to the daemon. Drop the
            // stale id so the next check re-resolves it via activeSessionId.
            activeTaskId = null;
        }
        const completedTaskIds = inspection.completedIds.length > 0
            ? inspection.completedIds
            : inspection.taskCompleted
                ? [inspection.completedId ?? inspection.id ?? activeTaskId].filter((taskId) => Boolean(taskId))
                : [];
        if (inspection.taskClaimed || inspection.taskCompleted) {
            // Code Mode claims/completions do not pass through the native task tool
            // tracker, so drop any cached scoped task and let the guard re-resolve.
            const scopeSession = hostSessionId
                ? callerSession(hostSessionId).sessionId
                : activeSessionId;
            const scopeCwd = asString(args.cwd) ??
                asString(args.workdir) ??
                asString(input?.cwd) ??
                asString(input?.directory) ??
                asString(input?.worktree) ??
                effectiveProjectRoot(config);
            const scopeWorktree = mutationWorktreeRoot(asString(args.worktree) ?? asString(input?.worktree), scopeCwd);
            forgetScopedActiveTask(scopeSession, scopeWorktree);
            for (const taskId of completedTaskIds)
                forgetScopedActiveTask(scopeSession, scopeWorktree, taskId);
            if (inspection.taskClaimed && !inspection.taskCompleted && inspection.id)
                cacheScopedActiveTask(scopeSession, scopeWorktree, inspection.id);
        }
        if (inspection.taskClaimed ||
            inspection.taskCompleted ||
            inspection.note !== undefined) {
            const resetSession = inspection.sessionId ?? hostSessionId ?? activeSessionId;
            resetMutationsSinceNote(resetSession ? callerSession(resetSession).sessionId : resetSession, inspection.id ?? activeTaskId, asString(args.worktree) ??
                asString(args.cwd) ??
                asString(args.workdir) ??
                asString(input?.args?.worktree) ??
                asString(input?.args?.cwd) ??
                asString(input?.args?.workdir) ??
                asString(input?.worktree) ??
                asString(input?.cwd) ??
                effectiveProjectRoot(config));
        }
        if (inspection.taskCompleted)
            activeTaskId = null;
    }
    // Track native task mutation tools (claim/update/complete) and memory mutations.
    trackNativeTaskToolCall(toolName, firstRecord(args, altArgs), asRecord(input), effectiveProjectRoot(config));
    // Enhancement 2 & 3: subagent tool prompt enrichment, fail closed.
    if (isSubagentTool(toolName)) {
        const injection = await guardSubagentPromptInjection(collectSubagentPromptTargets(input), config.namespace, activeTaskId, hostSessionId ?? activeSessionId);
        if (!injection.ok) {
            throw new Error(`Subagent launch blocked: ${injection.reason}`);
        }
    }
    // Bug 5: file-touch recall, for every file the call touches.
    let recalls = [];
    // The top-level session the recall ran for: the pair key the after
    // handler pairs with (F0372).
    let recallPairSession;
    if (isFileTouchTool(toolName)) {
        const files = extractFilePaths(args, altArgs, input?.input).map((f) => absoluteToolPath(f, agentDirFromCtx(pluginCtx)));
        const sessionId = hostSessionId ?? activeSessionId;
        if (sessionId &&
            sessionParentLookupNeeded(sessionId, effectiveProjectRoot(config)))
            await resolveSessionParent(sessionId, effectiveProjectRoot(config));
        const agentId = sessionId ? callerSession(sessionId).agentId : undefined;
        // The daemon scopes a subagent's context by (top-level session, agent): a
        // parent lifecycle reset must clear its child's ledger.
        const prefetchSessionId = sessionId
            ? callerSession(sessionId).sessionId
            : sessionId;
        recallPairSession = prefetchSessionId ?? undefined;
        recalls = await prefetchMemoriesForFiles(config.namespace, files, {
            recordLedgerDir: config.projectRoot,
            projectRoot: config.projectRoot,
            // Held until confirmed, reads too: the daemon counts the memories only
            // once this hook confirms the agent got them. A reply that never reached
            // the agent (a timeout, a hook killed before its reply was written) is
            // never confirmed, so the next touch sends the memories again: a
            // duplicate rather than a gap. The confirm runs in this same hook, so no state
            // has to outlive the hook process. An in-process host (OpenCode, and
            // the beforeToolExec/beforeToolCall/beforeCommand hooks) confirms in
            // delivered() below, when the block is queued for the after-hook: a call
            // cancelled between the two hooks loses that recall until the next epoch.
            pending: true,
            sessionId: prefetchSessionId,
            ...(agentId ? { agentId } : {})
        });
    }
    const snippets = recalls.flatMap((r) => r.snippets);
    const block = formatFileTouchRecallBlocks(recalls) || undefined;
    // The call runs: its recall is delivered, and the after-handler need not
    // look these files up again.
    const delivered = async () => {
        await confirmPrefetchDelivery(config.namespace, recalls);
        // Keyed by memory id and content revision (F0372): the after event may
        // name a session the before event did not, so a missing session still
        // pairs, but a record from another session or epoch never suppresses.
        recordBeforeHandled(config.namespace, recalls.flatMap((r) => {
            if (!r.path)
                return [];
            // A pointer-only delivery pairs by path; an error or not-looked-up
            // line is a snippet but not a pointer, so the after handler retries
            // that lookup instead of trusting a failed one.
            if (r.memoryIds.length === 0)
                return r.hasPointer ? [{ path: r.path }] : [];
            return r.memoryIds.map((memoryKey) => ({ memoryKey, path: r.path }));
        }), recallPairSession, currentSessionEpoch(recallPairSession));
    };
    if (block) {
        input.additionalContext = block;
        input.neurostrataContext = block;
    }
    // Non-mutating file-touch with recalled snippets -> return the recall block.
    if (block && !isMutatingTool(toolName)) {
        enqueuePendingRecall(block, asRecord(input), args);
        await delivered();
        return { additionalContext: block, neurostrataContext: block, snippets };
    }
    // Mutating tool guard (fail closed). A provably read-only / verification
    // shell segment is NOT a mutation: tell the daemon so it does not apply the
    // Unpreflighted or Breath gates (Lock 2 completes the task before push, so
    // demanding an active task for `git push` would be an unbreakable Catch-22).
    if (isMutatingTool(toolName)) {
        const payload = JSON.stringify(args);
        // Same forwarding rule as the hook path: a raw patch string under
        // `input` is the analysable surface (#333/B2 exec bridge).
        const rawStringInput = typeof input?.input === 'string' && input.input.trim() !== ''
            ? input.input
            : null;
        const guardPayload = rawStringInput ?? payload;
        const shellExempt = isZeroActionExemptShellPayload(toolName, payload);
        const projectRoot = effectiveProjectRoot(config);
        // The host event's cwd/directory/worktree names where the tool actually
        // runs; the configured project root is only the last resort (#572).
        const hostCwd = asString(input?.cwd) ??
            asString(input?.directory) ??
            asString(input?.worktree);
        const cwd = asString(args.cwd) ?? asString(args.workdir) ?? hostCwd ?? projectRoot;
        // A subagent's child session is checked, and counts its edits, as its
        // top session's: the task it works on is the parent's claim.
        const guardSessionId = hostSessionId ?? activeSessionId ?? undefined;
        if (guardSessionId &&
            sessionParentLookupNeeded(guardSessionId, projectRoot))
            await resolveSessionParent(guardSessionId, projectRoot);
        const caller = guardSessionId ? callerSession(guardSessionId) : undefined;
        const session_id = caller?.sessionId;
        const targetFilePath = extractFilePaths(args, altArgs, input?.input)[0];
        const resolvedTargetPath = targetFilePath
            ? absoluteToolPath(targetFilePath, cwd)
            : undefined;
        const worktree = mutationWorktreeRoot(asString(args.worktree) ?? resolvedTargetPath, cwd);
        const scopedTaskId = await resolveScopedActiveTaskId(config.namespace, session_id, worktree);
        const hostNamesSession = !!hostSessionId && hostSessionId !== 'unknown';
        const active_task_id = hostNamesSession
            ? scopedTaskId
            : (asString(args.active_task_id) ?? scopedTaskId ?? activeTaskId);
        const scopedMutations = getMutationsSinceNote(session_id, active_task_id, worktree);
        if (config.strictMode) {
            if (!mcpClient) {
                throw new Error(`Guard validation unavailable (NeuroStrata core degraded): no MCP client`);
            }
            try {
                const text = await mcpClient.callTool('neurostrata_guard_validate', {
                    namespace: config.namespace,
                    session_id,
                    agent_id: caller?.agentId,
                    active_task_id,
                    worktree,
                    action_type: toolName,
                    payload: guardPayload,
                    cwd,
                    is_mutating: !shellExempt,
                    use_sandbox: false,
                    mutations_since_note: scopedMutations
                });
                const result = parseGuardValidate(text);
                if (result.verdict === 'reject') {
                    const reason = result.reasons.join('; ') ||
                        result.constraints.join('; ') ||
                        result.bucket;
                    throw new Error(`Zero-Action Start violation: ${reason}`);
                }
            }
            catch (err) {
                const message = String(err);
                // The recall block never reaches the caller on a rejection, so the
                // prefetch dedup state is rolled back: an allowed retry must still
                // see the governing rules.
                await restorePrefetchDelivery(config.namespace, recalls);
                if (message.includes('Zero-Action Start violation:') ||
                    message.includes('Guard rejected'))
                    throw err;
                throw new Error(`Guard validation unavailable (NeuroStrata core degraded): ${message}`);
            }
        }
        if (!shellExempt)
            bumpMutationsSinceNote(session_id, active_task_id, worktree);
    }
    await delivered();
    if (block) {
        enqueuePendingRecall(block, asRecord(input), args);
        return { additionalContext: block, neurostrataContext: block, snippets };
    }
    return input;
};
// ──────────────────────────────────────────────────────────────────────
// Plugin entry point
// ──────────────────────────────────────────────────────────────────────
let initializeResolveGuard = false;
/** Whether this process handles one hook event and exits (a CLI hook
 *  runner passes `perEventProcess: true`). Its in-memory task and Breath
 *  state then starts empty on every event. */
function perEventProcess() {
    return pluginCtx?.perEventProcess === true;
}
export async function initialize(ctx) {
    pluginCtx = ctx;
    const projectRoot = resolveProjectRoot(ctx);
    const diskConfig = loadPluginConfigFromDisk(projectRoot);
    const inputConfig = asRecord(ctx?.config ?? ctx?.pluginConfig ?? {});
    // Host-supplied ctx.config wins over discovered disk config.
    config = resolveConfig({ ...diskConfig, ...inputConfig }, projectRoot);
    config.projectRoot = projectRoot;
    const token = config.bearerToken ?? loadDaemonToken(config.tokenFile);
    mcpClient = new NeuroStrataMCPClient({
        endpoint: config.endpoint,
        token,
        timeoutMs: config.requestTimeoutMs
    });
    // A lifecycle report an earlier hook could not deliver goes out before
    // this process's first NeuroStrata call.
    mcpClient.watchPendingSessionEvents(projectRoot);
    setStatus({
        state: 'uninitialized',
        endpoint: config.endpoint,
        namespace: config.namespace,
        authenticated: token !== null,
        missingTools: [],
        lastError: undefined
    });
    const registerHook = async (name, handler) => {
        if (ctx?.tool?.hook && typeof ctx.tool.hook === 'function') {
            await ctx.tool.hook(name, handler);
        }
        else if (ctx?.hooks && typeof ctx.hooks[name] === 'function') {
            await ctx.hooks[name](handler);
        }
    };
    // Register execute.after FIRST, execute.before SECOND (tests overwrite registeredHook
    // on each ctx.tool.hook call and expect execute.before as the last registered hook).
    await registerHook('execute.after', executeAfterHandler);
    await registerHook('execute.before', executeBeforeHandler);
    // OpenCode V2 session hooks: context adds the rules and the frame to every
    // model call; compaction starts a new epoch.
    if (typeof ctx?.session?.hook === 'function') {
        ctx.session.hook('context', (event) => sessionContextHandler(event, config));
        ctx.session.hook('compaction', (event) => sessionCompactionHandler(event, config));
        ctx.session.hook('prompt', (event) => sessionPromptHandler(event, config));
    }
    // OpenCode's event stream carries session start, compaction and deletion.
    if (typeof ctx?.event?.subscribe === 'function') {
        try {
            // Only while the stream lasts: once it ends or fails, the compaction
            // hook reports compactions again.
            const stream = ctx.event.subscribe();
            openCodeSessionStream = true;
            const dir = asString(ctx?.location?.directory) ?? projectRoot;
            void watchOpenCodeSessions(stream, projectRoot, dir).finally(() => {
                openCodeSessionStream = false;
            });
        }
        catch {
            // No stream: OpenCode claims age out.
        }
    }
    // Claude Code style hook events.
    if (ctx?.hooks?.PreToolUse && typeof ctx.hooks.PreToolUse === 'function') {
        await ctx.hooks.PreToolUse(async (event) => handleHookEvent(event));
    }
    // Fix 2: Register beforeToolExec, beforeToolCall, beforeCommand, and onTurnEnd hooks
    // (used by Codex / GitHub CLI hosts that route tool calls through these hook names).
    if (ctx?.hooks?.beforeToolExec &&
        typeof ctx.hooks.beforeToolExec === 'function') {
        await ctx.hooks.beforeToolExec(executeBeforeHandler);
    }
    if (ctx?.hooks?.beforeToolCall &&
        typeof ctx.hooks.beforeToolCall === 'function') {
        await ctx.hooks.beforeToolCall(executeBeforeHandler);
    }
    if (ctx?.hooks?.beforeCommand &&
        typeof ctx.hooks.beforeCommand === 'function') {
        await ctx.hooks.beforeCommand(executeBeforeHandler);
    }
    if (ctx?.hooks?.onTurnEnd && typeof ctx.hooks.onTurnEnd === 'function') {
        await ctx.hooks.onTurnEnd(onTurnEnd);
    }
    // A CLI hook runner starts one process per hook event, and only the log
    // line below reads the probe's result, so it skips the tools/list round
    // trip. Long-lived hosts keep it.
    if (perEventProcess()) {
        console.error('[NeuroStrata] plugin initialized', {
            namespace: config.namespace,
            endpoint: config.endpoint,
            authenticated: status.authenticated,
            capabilityProbe: 'skipped (one process per hook event)'
        });
        return;
    }
    await negotiateCapabilities();
    console.error('[NeuroStrata] plugin initialized', {
        namespace: config.namespace,
        endpoint: config.endpoint,
        authenticated: status.authenticated,
        state: status.state,
        missingTools: status.missingTools
    });
}
async function negotiateCapabilities() {
    if (!mcpClient)
        return;
    try {
        const available = new Set(await mcpClient.listToolNames(STARTUP_CAPABILITY_TIMEOUT_MS));
        const missing = REQUIRED_TOOLS.filter((t) => !available.has(t));
        setStatus({
            state: missing.length > 0 ? 'degraded' : 'ready',
            missingTools: missing,
            lastError: undefined
        });
        if (missing.length > 0) {
            console.error('NeuroStrata core does not expose the tools this shim needs', { missing });
        }
    }
    catch (err) {
        setStatus({ state: 'unavailable', lastError: String(err) });
        console.error('NeuroStrata core is unreachable; the shim is degraded', {
            error: String(err)
        });
    }
}
/** Waits for a launch's task lookup or for a session report. When that is slow,
 *  an untracked rules call beside it finds out whether the daemon hangs or only
 *  this call does, so the rules can still be asked for after it timed out. A
 *  daemon that answers nothing costs no more time than the call alone. */
async function besideSlowCall(call, slowAfterMs = 1000) {
    const client = mcpClient;
    const { namespace, requestTimeoutMs } = config;
    const controller = new AbortController();
    let answered = false;
    const timer = setTimeout(() => {
        const deadlineMs = Math.min(HOOK_RULES_WAIT_MS, requestTimeoutMs / 2);
        void fetchGoldenRules({
            namespace,
            mode: 'whole',
            deadlineMs,
            controller
        }).then((reply) => {
            answered = reply.status === 'ok' || reply.reason !== 'no_answer';
        });
    }, Math.min(slowAfterMs, requestTimeoutMs / 4));
    try {
        return await call;
    }
    finally {
        clearTimeout(timer);
        // Left open, it would keep the hook's process running.
        controller.abort(new Error('the slow call has ended'));
        if (client && answered) {
            client.hangs = false;
            client.answeredBeside = true;
        }
    }
}
// ──────────────────────────────────────────────────────────────────────
// Bug 4: handleHookEvent (and alias handleClaudeHookEvent)
// ──────────────────────────────────────────────────────────────────────
export async function handleHookEvent(event) {
    // Stateless CLI invocations (cli-hook.mjs): auto-initialize a default client so
    // handleHookEvent works even if initialize() was never called with a full host context.
    if (!mcpClient) {
        config = resolveConfig({});
        const token = loadDaemonToken(config.tokenFile);
        mcpClient = new NeuroStrataMCPClient({
            endpoint: config.endpoint,
            token,
            timeoutMs: config.requestTimeoutMs
        });
    }
    const hookEventName = asString(event.hook_event_name) ?? asString(event.eventName) ?? 'PreToolUse';
    const toolNameRaw = canonicalToolName(asString(event.tool_name) ?? asString(event.toolName) ?? '');
    const toolInputRaw = event.tool_input ?? event.input ?? event.args ?? {};
    const toolInput = firstRecord(toolInputRaw);
    // Every spelling a runner uses for the host session. A placeholder
    // "unknown" is not a session id (#965).
    const rawEventSessionId = asString(event.session_id) ??
        asString(event.sessionID) ??
        asString(event.sessionId);
    const eventSessionId = rawEventSessionId && rawEventSessionId !== 'unknown'
        ? rawEventSessionId
        : undefined;
    const touchSession = {
        sessionId: eventSessionId,
        agentId: asString(event.agent_id) ?? asString(event.agentId)
    };
    if (eventSessionId &&
        sessionParentLookupNeeded(eventSessionId, effectiveProjectRoot(config)))
        await resolveSessionParent(eventSessionId, effectiveProjectRoot(config));
    if (hookEventName === 'SubagentStart') {
        // A CLI runner starts a fresh process per hook event, so module state is
        // empty here. The event's session is the reliable identity: adopt it (and
        // drop a task cached for another session) before resolving, or the
        // resolver can fall back to the first in-progress task of another session.
        if (eventSessionId && eventSessionId !== activeSessionId) {
            activeSessionId = eventSessionId;
            activeTaskId = null;
        }
        // Persisted session state covers the stateless runner too: the daemon's
        // per-session map names this session's task without a prior hook process.
        const persistedTaskId = readActiveTaskId(effectiveProjectRoot(config), eventSessionId ?? activeSessionId);
        const resolved = await besideSlowCall(resolveSubagentPromptInjection(config.namespace, persistedTaskId ?? activeTaskId, eventSessionId ?? activeSessionId));
        // A failed rules read still brings the brief, headed by the line that says
        // so: this hook cannot refuse the launch.
        const agentContext = resolved.ok
            ? resolved.injection
            : (resolved.injection ??
                // What follows the first part is advice for a launch that is refused.
                `NeuroStrata: task context unavailable for subagent (${resolved.reason.split('; ')[0]}). Refresh task context before relying on this subagent.`);
        return {
            hookSpecificOutput: {
                hookEventName: 'SubagentStart',
                additionalContext: agentContext
            }
        };
    }
    if (hookEventName === 'PreToolUse') {
        // The agent's own NeuroStrata call goes straight to the daemon, so a
        // pending lifecycle report (a handover first of all) is sent before it.
        // A start sent from the queue was answered after its frame went out:
        // this call's reply shows the handoffs it named.
        let startHandoffs;
        if (toolNameRaw.startsWith('neurostrata_')) {
            await besideSlowCall(mcpClient.flushSessionEvents(effectiveProjectRoot(config), eventSessionId));
            // A long-lived host without this text shows the note with its next prompt.
            if (!HOSTS_WITH_SILENT_HOOKS.has(activeHarnessName ?? ''))
                startHandoffs = takeStartHandoffs(eventSessionId);
        }
        // task_claim / get_snapshot get the session's project folder as
        // `worktree`; the allow below carries the changed input.
        addSessionWorktree(toolNameRaw, toolInput, effectiveProjectRoot(config));
        stampHarnessSessionId(toolNameRaw, toolInput, eventSessionId, asString(event.agent_id));
        // Track native task mutation tools (claim/update/complete) for state bookkeeping.
        trackNativeTaskToolCall(toolNameRaw, firstRecord(toolInput), asRecord(event), asString(event.cwd) ?? effectiveProjectRoot(config));
        // Code execution: inspect OpenCode V2 Code Mode to update task/session state.
        if (isCodeExecTool(toolNameRaw)) {
            const code = String(toolInput.code ?? asRecord(toolInput.input)?.code ?? '');
            const inspection = inspectCodeModeExecution(code);
            if (inspection.id)
                activeTaskId = inspection.id;
            if (inspection.sessionId)
                activeSessionId = inspection.sessionId;
            if (inspection.taskClaimed && !inspection.id) {
                // Variable id: let the next check re-resolve from activeSessionId.
                activeTaskId = null;
            }
            const completedTaskIds = inspection.completedIds.length > 0
                ? inspection.completedIds
                : inspection.taskCompleted
                    ? [inspection.completedId ?? inspection.id ?? activeTaskId].filter((taskId) => Boolean(taskId))
                    : [];
            if (inspection.taskClaimed || inspection.taskCompleted) {
                // Code Mode claims/completions do not pass through the native task tool
                // tracker, so drop any cached scoped task and let the guard re-resolve.
                const scopeSession = eventSessionId
                    ? callerSession(eventSessionId).sessionId
                    : activeSessionId;
                const scopeCwd = asString(toolInput.cwd) ??
                    asString(toolInput.workdir) ??
                    asString(event.cwd) ??
                    asString(event.directory) ??
                    asString(event.worktree) ??
                    effectiveProjectRoot(config);
                const scopeWorktree = mutationWorktreeRoot(asString(toolInput.worktree), scopeCwd);
                forgetScopedActiveTask(scopeSession, scopeWorktree);
                for (const taskId of completedTaskIds)
                    forgetScopedActiveTask(scopeSession, scopeWorktree, taskId);
                if (inspection.taskClaimed &&
                    !inspection.taskCompleted &&
                    inspection.id)
                    cacheScopedActiveTask(scopeSession, scopeWorktree, inspection.id);
            }
            if (inspection.taskClaimed ||
                inspection.taskCompleted ||
                inspection.note !== undefined) {
                const resetSession = inspection.sessionId ?? eventSessionId ?? activeSessionId;
                resetMutationsSinceNote(resetSession ? callerSession(resetSession).sessionId : resetSession, inspection.id ?? activeTaskId, asString(toolInput.worktree) ??
                    asString(toolInput.cwd) ??
                    asString(toolInput.workdir) ??
                    asString(event.cwd) ??
                    effectiveProjectRoot(config));
            }
            if (inspection.taskCompleted)
                activeTaskId = null;
        }
        // Subagent tools: inject the Golden Rules or deny the launch. A daemon
        // error, a malformed listing or a missing block never becomes an allow
        // with the generic header.
        if (isSubagentTool(toolNameRaw)) {
            const injection = await guardSubagentPromptInjection(collectSubagentPromptTargets(toolInput), config.namespace, activeTaskId, eventSessionId ?? activeSessionId);
            if (!injection.ok) {
                return {
                    hookSpecificOutput: {
                        hookEventName: 'PreToolUse',
                        permissionDecision: 'deny',
                        permissionDecisionReason: `Subagent launch blocked: ${injection.reason}`
                    }
                };
            }
            // Codex rejects `continue` on PreToolUse replies; the allow decision
            // alone is the contract. `continue` stays on Stop replies below.
            return {
                hookSpecificOutput: {
                    hookEventName: 'PreToolUse',
                    permissionDecision: 'allow',
                    updatedInput: toolInput
                }
            };
        }
        // File-touch tools: the governing memories of every touched file.
        let recalls = [];
        // A harness whose reply drops the recall text (recall_dropped) gets no
        // lookup, so nothing is recorded as sent.
        if (isFileTouchTool(toolNameRaw) && event.recall_dropped !== true) {
            const files = extractFilePaths(toolInput, undefined, toolInputRaw).map((f) => absoluteToolPath(f, asString(event.cwd) ?? process.cwd()));
            // The daemon scopes a subagent's context by (top-level session, agent):
            // a parent lifecycle reset must clear its child's ledger. Canonicalize
            // only the prefetch args; touchSession stays raw for session-event
            // stamping/guard paths that must keep raw ids.
            const canonicalTouch = eventSessionId
                ? callerSession(eventSessionId, touchSession.agentId)
                : { sessionId: undefined, agentId: touchSession.agentId };
            recalls = await prefetchMemoriesForFiles(config.namespace, files, {
                sessionId: canonicalTouch.sessionId,
                ...(canonicalTouch.agentId ? { agentId: canonicalTouch.agentId } : {}),
                // Held until confirmed, reads too: the daemon counts the memories only
                // once this hook confirms the agent got them. A reply that never reached
                // the agent (a timeout, a hook killed before its reply was written) is
                // never confirmed, so the next touch sends the memories again: a
                // duplicate rather than a gap. The confirm runs in this same hook, so no state
                // has to outlive the hook process.
                pending: true
            });
        }
        const recallBlock = formatFileTouchRecallBlocks(recalls) || undefined;
        const agentContext = [recallBlock, startHandoffs].filter(Boolean).join('\n\n') || undefined;
        // A denial never delivers the recall block, so the prefetch dedup state
        // has to be rolled back: an allowed retry must still see the governing
        // rules. The block is attached to the denial as well, so the agent reads
        // the rules that blocked it.
        const denyWithRecall = async (reason) => {
            await restorePrefetchDelivery(config.namespace, recalls);
            return {
                ...(recallBlock ? { systemMessage: recallBlock } : {}),
                hookSpecificOutput: {
                    hookEventName: 'PreToolUse',
                    permissionDecision: 'deny',
                    permissionDecisionReason: reason,
                    ...(agentContext ? { additionalContext: agentContext } : {})
                }
            };
        };
        // Mutating tools: resolve the active task for this caller/worktree, run
        // guard_validate, deny on reject or on guard-unavailable errors.
        if (isMutatingTool(toolNameRaw)) {
            const callArgs = firstRecord(toolInput);
            // The harness event's session is authoritative; the tool's own
            // session_id is a fallback only when the event names none (#965).
            const eventNamesSession = !!eventSessionId;
            const rawGuardSession = eventNamesSession
                ? eventSessionId
                : (asString(callArgs.session_id) ?? activeSessionId ?? undefined);
            // In a process that handles one event, the guard resolves the event's
            // session's task itself, and the Breath count starts at zero whichever
            // task keys it, so the scoped listing would only add a daemon call.
            // "unknown" is no session to the guard. A long-lived host keeps the
            // scoped listing: it recovers the session's task after a completion,
            // and the Breath count is keyed by that task.
            const guardResolvesTask = perEventProcess() &&
                rawGuardSession !== undefined &&
                rawGuardSession.trim() !== '' &&
                rawGuardSession.trim() !== 'unknown';
            if (!activeTaskId && guardResolvesTask) {
                // The listing's call sent a queued handover before the guard's call
                // retried it; keep that first attempt so one failed send does not
                // leave the guard reading the replaced session's claim.
                try {
                    await mcpClient?.flushWatchedSessionEvents();
                }
                catch {
                    // fail-soft: the guard's call tries again
                }
            }
            const payload = JSON.stringify(callArgs);
            // A raw-string tool input (Codex apply_patch) is discarded by
            // firstRecord; forward the text itself so the daemon can scan the
            // patch body instead of receiving "{}" (#333/B2).
            const guardPayload = typeof toolInputRaw === 'string' && toolInputRaw.trim() !== ''
                ? toolInputRaw
                : payload;
            const shellExempt = isZeroActionExemptShellPayload(toolNameRaw, payload);
            const projectRoot = effectiveProjectRoot(config);
            const cwd = asString(callArgs.cwd) ??
                asString(callArgs.workdir) ??
                asString(event.cwd) ??
                asString(event.directory) ??
                asString(event.worktree) ??
                projectRoot;
            if (rawGuardSession &&
                sessionParentLookupNeeded(rawGuardSession, projectRoot))
                await resolveSessionParent(rawGuardSession, projectRoot);
            const caller = rawGuardSession
                ? callerSession(rawGuardSession, eventNamesSession
                    ? (asString(event.agent_id) ?? asString(event.agentId))
                    : undefined)
                : undefined;
            const session_id = caller?.sessionId ?? rawGuardSession;
            const agentId = caller?.agentId;
            const targetFilePath = extractFilePaths(toolInput, undefined, toolInputRaw)[0];
            // A touched file resolves against the hook's cwd, as its recall did.
            const resolvedTargetPath = targetFilePath
                ? absoluteToolPath(targetFilePath, isFileTouchTool(toolNameRaw)
                    ? (asString(event.cwd) ?? process.cwd())
                    : cwd)
                : undefined;
            const worktree = mutationWorktreeRoot(asString(callArgs.worktree) ?? resolvedTargetPath, cwd);
            const scopedTaskId = !activeTaskId && guardResolvesTask
                ? null
                : await resolveScopedActiveTaskId(config.namespace, session_id, worktree);
            const active_task_id = eventNamesSession
                ? scopedTaskId
                : (asString(callArgs.active_task_id) ?? scopedTaskId ?? activeTaskId);
            const scopedMutations = getMutationsSinceNote(session_id, active_task_id, worktree);
            if (config.strictMode) {
                try {
                    if (!mcpClient)
                        throw new Error('no MCP client');
                    const text = await mcpClient.callTool('neurostrata_guard_validate', {
                        namespace: config.namespace,
                        session_id,
                        ...(agentId ? { agent_id: agentId } : {}),
                        // Omitted, not null, when no task is known: the schema declares
                        // an optional string.
                        ...(active_task_id != null ? { active_task_id } : {}),
                        worktree,
                        action_type: toolNameRaw,
                        payload: guardPayload,
                        cwd,
                        is_mutating: !shellExempt,
                        use_sandbox: false,
                        mutations_since_note: scopedMutations
                    });
                    const result = parseGuardValidate(text);
                    if (result.verdict === 'reject') {
                        const reason = result.reasons.join('; ') ||
                            result.constraints.join('; ') ||
                            result.bucket;
                        return denyWithRecall(reason);
                    }
                }
                catch (err) {
                    const message = String(err);
                    if (message.includes('Zero-Action Start violation:') ||
                        message.includes('Guard rejected')) {
                        return denyWithRecall(message);
                    }
                    return denyWithRecall(`Guard unavailable: ${message}`);
                }
            }
            if (!shellExempt)
                bumpMutationsSinceNote(session_id, active_task_id, worktree);
        }
        // Confirmed now, or by a per-hook runner once it wrote this reply.
        return confirmAfterWrite({
            ...(recallBlock ? { systemMessage: recallBlock } : {}),
            hookSpecificOutput: {
                hookEventName: 'PreToolUse',
                permissionDecision: 'allow',
                updatedInput: toolInput,
                ...(agentContext ? { additionalContext: agentContext } : {})
            }
        }, () => confirmPrefetchDelivery(config.namespace, recalls), recallBlock
            ? {
                text: recallBlock,
                giveBack: () => restorePrefetchDelivery(config.namespace, recalls)
            }
            : undefined);
    }
    if (['Stop', 'SubagentStop'].includes(hookEventName)) {
        const transcript = asString(event.transcript) ??
            asString(event.content) ??
            asString(event.last_assistant_message);
        if (hookEventName === 'Stop' && transcript) {
            await onTurnEnd({ role: 'assistant', content: transcript });
        }
        // Stop takes no permission decision. Codex CLI rejects a Stop reply that
        // carries one and reports the hook as failed; `continue: true` is valid
        // for both Claude Code and Codex (and matches the hermes/openclaw shims).
        return { continue: true };
    }
    return { hookSpecificOutput: { hookEventName, permissionDecision: 'allow' } };
}
export const handleClaudeHookEvent = handleHookEvent;
// ──────────────────────────────────────────────────────────────────────
// Turn hook + context plan
// ──────────────────────────────────────────────────────────────────────
export async function onTurnEnd(turn) {
    if (!config.intentDetection.enabled)
        return;
    const text = turn.content;
    if (text.includes('neurostrata_task_create'))
        return;
    const signals = detectTaskIntentsLocal(text);
    if (signals.length === 0)
        return;
    if (!config.intentDetection.injectReminder)
        return;
    const markerList = signals.map((s) => s.marker).join(', ');
    console.error(`[NeuroStrata] Task intent detected (${markerList}) but no neurostrata_task_create in this turn. Consider creating a task to track this work.`);
}
export async function fetchContextPlan(opts) {
    if (!mcpClient)
        throw new Error('NeuroStrata MCP client not initialized');
    return await mcpClient.callTool('neurostrata_context_plan', opts);
}
// ──────────────────────────────────────────────────────────────────────
// Adapter factory
// ──────────────────────────────────────────────────────────────────────
// ──────────────────────────────────────────────────────────────────────
// Session lifecycle: end, compaction and the start that replaces a session
// ──────────────────────────────────────────────────────────────────────
/** The handoff excerpt cap; the daemon caps too. */
export const HANDOFF_EXCERPT_MAX = 600;
/** How long after a Claude `/clear` end its start may claim the pairing. */
export const ENDING_SESSION_MAX_AGE_MS = 30_000;
/** Bounded read of a transcript tail: the last message is near the end. */
const TRANSCRIPT_TAIL_BYTES = 256 * 1024;
function messageText(content) {
    if (typeof content === 'string')
        return content;
    if (!Array.isArray(content))
        return '';
    return content
        .map((part) => {
        const p = asRecord(part);
        const kind = asString(p.type);
        return kind === 'text' || kind === 'output_text'
            ? (asString(p.text) ?? '')
            : '';
    })
        .filter((t) => t !== '')
        .join('\n');
}
/**
 * The last assistant message in a JSONL transcript (Claude Code's
 * `{type: "assistant", message: {content}}` or Codex's
 * `{payload: {role: "assistant", content}}`), whitespace folded and cut to
 * `max` characters. Undefined when there is none or the file is unreadable.
 */
export function lastAssistantExcerpt(transcriptPath, max = HANDOFF_EXCERPT_MAX) {
    if (!transcriptPath)
        return undefined;
    let text;
    try {
        const fd = openSync(transcriptPath, 'r');
        try {
            const size = fstatSync(fd).size;
            const length = Math.min(size, TRANSCRIPT_TAIL_BYTES);
            const buf = Buffer.alloc(length);
            readSync(fd, buf, 0, length, size - length);
            text = buf.toString('utf8');
        }
        finally {
            closeSync(fd);
        }
    }
    catch {
        return undefined;
    }
    const lines = text.split('\n');
    for (let i = lines.length - 1; i >= 0; i--) {
        let row;
        try {
            row = asRecord(JSON.parse(lines[i]));
        }
        catch {
            continue;
        }
        const message = asRecord(row.message ?? row.payload);
        const assistant = asString(row.type) === 'assistant' ||
            asString(message.role) === 'assistant';
        if (!assistant)
            continue;
        const said = messageText(message.content).replace(/\s+/g, ' ').trim();
        if (said && !/^no response requested\.?$/i.test(said))
            return said.slice(0, max);
    }
    return undefined;
}
function lifecycleSession(event) {
    const id = asString(event.session_id ?? event.sessionId ?? event.sessionID);
    return id && id !== 'unknown' ? id : undefined;
}
function lifecycleBody(event, kind, folder) {
    const session = lifecycleSession(event);
    if (!session || !config.namespace)
        return undefined;
    const body = {
        namespace: config.namespace,
        session_id: session,
        folder,
        kind
    };
    const reason = asString(event.reason ?? event.trigger ?? event.source);
    if (reason)
        body.reason = reason;
    // `resume` would keep the daemon's record of what the session holds.
    if (kind === 'start' && reason === 'resume' && startsEmpty(event))
        body.reason = 'startup';
    return body;
}
/** A process id usable as a pairing key (P3-7): a plain decimal PID, not
 *  an arbitrary env string a planter can forge to collide with any key. */
function pidKey(v) {
    const s = asString(v);
    if (!s || !/^\d+$/.test(s))
        return undefined;
    const n = Number(s);
    return Number.isSafeInteger(n) && n > 0 ? String(n) : undefined;
}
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
export function findReplacedSession(event, env, state, folder, now = Date.now()) {
    if (asString(event.source) !== 'clear')
        return undefined;
    const session = lifecycleSession(event);
    const pick = (map, key, maxAge) => {
        if (!key)
            return undefined;
        const entry = asRecord(asRecord(state?.[map])[key]);
        const old = asString(entry.session_id);
        if (!old || old === session)
            return undefined;
        if (typeof entry.folder !== 'string' || !sameFolder(entry.folder, folder))
            return undefined;
        if (maxAge !== undefined &&
            !(typeof entry.at === 'number' &&
                entry.at <= now &&
                now - entry.at <= maxAge))
            return undefined;
        return old;
    };
    const claude = pidKey(env.CLAUDE_PID);
    const fromClaude = pick('ending_sessions', claude, ENDING_SESSION_MAX_AGE_MS);
    if (claude && fromClaude)
        return {
            sessionId: fromClaude,
            replacedEnded: false,
            key: claude,
            map: 'ending_sessions'
        };
    const harness = pidKey(env.NEUROSTRATA_HARNESS_PID);
    const fromCodex = pick('harness_sessions', harness);
    if (harness && fromCodex)
        return {
            sessionId: fromCodex,
            replacedEnded: true,
            key: harness,
            map: 'harness_sessions'
        };
    return undefined;
}
function readLifecycleState(root) {
    let state = null;
    mutateSessionFileLocked(root, sessionStatePath(root), (current) => {
        state = current;
        return undefined;
    });
    return state;
}
/** Conversations whose transcript end is kept. A dropped one is read from its
 *  beginning again, which can only send the rules once more. */
const TRANSCRIPT_ENDS_MAX = 50;
/** How much of a transcript one hook reads at most. */
const CHECKPOINT_READ_MAX_BYTES = 8 * 1024 * 1024;
/**
 * Reports a compaction that no hook is told of: Antigravity only adds a line of
 * the type CHECKPOINT to the file at `transcriptPath`. Reads what was added
 * since the last hook, whose end the session file keeps. True when a new one
 * was found. A transcript that can't be read means none; never throws. While the
 * session file can't be read or written, an old checkpoint counts as new each
 * time: the daemon still records the rules then, so ignoring it could lose them.
 */
export async function reportNewCheckpoint(event) {
    let found = false;
    try {
        const session = lifecycleSession(event);
        const path = asString(event.transcriptPath);
        if (!session || !path || !statSync(path).isFile())
            return false;
        const root = effectiveProjectRoot(config);
        const ends = asRecord(readLifecycleState(root)?.transcript_ends);
        const seen = Number(asRecord(ends[session]).end ?? 0);
        const fd = openSync(path, constants.O_RDONLY | SESSION_LOCK_NO_BLOCK);
        let from;
        let added;
        try {
            const { size } = fstatSync(fd);
            const start = seen <= size ? seen : 0;
            from = Math.max(start, size - CHECKPOINT_READ_MAX_BYTES);
            // What is skipped can hold one: the rules once too often, not too rarely.
            found = from > start;
            added = Buffer.alloc(size - from);
            added = added.subarray(0, readSync(fd, added, 0, added.length, from));
        }
        finally {
            closeSync(fd);
        }
        // A line that is still being written is for the next hook.
        const whole = added.lastIndexOf(10) + 1;
        for (const line of added.toString('utf8', 0, whole).split('\n'))
            if (!found && line.includes('"CHECKPOINT"'))
                try {
                    found = JSON.parse(line).type === 'CHECKPOINT';
                }
                catch { }
        if (found)
            await lifecycleHookStep('PreCompact', event);
        if (from + whole !== seen)
            writeLifecycleEntry(root, 'transcript_ends', session, { end: from + whole, at: Date.now() }, TRANSCRIPT_ENDS_MAX);
    }
    catch { }
    return found;
}
function writeLifecycleEntry(root, map, key, entry, newest) {
    mutateSessionFileLocked(root, sessionStatePath(root), (current) => {
        const state = current ?? {};
        const entries = { ...asRecord(state[map]) };
        if (entry === null)
            delete entries[key];
        else
            entries[key] = entry;
        if (newest !== undefined) {
            const at = (id) => Number(asRecord(entries[id]).at ?? 0);
            const ids = Object.keys(entries).sort((a, b) => at(b) - at(a));
            for (const id of ids.slice(newest))
                delete entries[id];
        }
        return { ...state, [map]: entries };
    });
}
/**
 * SessionEnd (`end`) and PreCompact (`compact`): asks the daemon to write the
 * handoff note on the session's tasks, and on `end` to end its claims. A
 * Claude `/clear` end first records itself under its Claude process, so the
 * start that follows can take its claims over. Never throws.
 */
export async function writeSessionHandoff(event, env = process.env) {
    try {
        if (!mcpClient)
            return undefined;
        const name = asString(event.hook_event_name ?? event.hookEventName) ?? '';
        const kind = /compact/i.test(name) ? 'compact' : 'end';
        const root = effectiveProjectRoot(config);
        const body = lifecycleBody(event, kind, root);
        if (!body)
            return undefined;
        const claudePid = pidKey(env.CLAUDE_PID);
        if (kind === 'end' && body.reason === 'clear' && claudePid)
            writeLifecycleEntry(root, 'ending_sessions', claudePid, {
                session_id: body.session_id,
                folder: root,
                at: Date.now()
            });
        const transcript = asString(event.transcript_path ?? event.transcriptPath);
        const excerpt = lastAssistantExcerpt(transcript);
        if (excerpt)
            body.excerpt = excerpt;
        return await mcpClient.sendSessionEvent(body, root, transcript);
    }
    catch {
        return undefined;
    }
}
/**
 * SessionStart: reports the start, naming the session it replaces when the
 * harness facts show one (see findReplacedSession). Returns the daemon's
 * reply, whose `handoffs` the start frame shows. Never throws.
 */
export async function reportSessionStart(event, env = process.env) {
    try {
        if (!mcpClient)
            return undefined;
        const root = effectiveProjectRoot(config);
        const body = lifecycleBody(event, 'start', root);
        if (!body)
            return undefined;
        const replaced = findReplacedSession(event, env, readLifecycleState(root), root);
        if (replaced) {
            body.replaces = replaced.sessionId;
            if (replaced.replacedEnded)
                body.replaced_ended = true;
        }
        const harnessPid = pidKey(env.NEUROSTRATA_HARNESS_PID);
        if (harnessPid && !pidKey(env.CLAUDE_PID))
            writeLifecycleEntry(root, 'harness_sessions', harnessPid, {
                session_id: body.session_id,
                folder: root,
                at: Date.now()
            });
        const result = await mcpClient.sendSessionEvent(body, root);
        // The Claude pairing is kept until the daemon took the start, so a retry
        // still finds it.
        if (replaced && result.ok && replaced.map === 'ending_sessions')
            writeLifecycleEntry(root, replaced.map, replaced.key, null);
        return result;
    }
    catch {
        return undefined;
    }
}
/**
 * Maps one OpenCode event-stream event in `sessionDir` to a lifecycle report
 * for `folder`, or undefined. Child sessions (`parentID`) are recorded under
 * their parent and not reported. A session resumed after subscription sends
 * no `session.created`; plain exit sends no event, so claims age out.
 */
/** Sessions seen rooted in this folder: location-less events are ours only
 *  for these (#672 PR #631 P2-15). */
const openCodeSessionsHere = new Set();
/** Subagent sessions starting in another folder: never reported here. */
const openCodeChildrenElsewhere = new Set();
export function openCodeSessionReport(event, folder, notOurs, sessionDir = folder) {
    const e = asRecord(event);
    const data = asRecord(e.data);
    const session = asString(data.sessionID);
    if (!session || !config.namespace)
        return undefined;
    const where = asString(asRecord(data.location).directory) ??
        asString(asRecord(e.location).directory);
    const elsewhere = where !== undefined && !sameFolder(where, sessionDir);
    const base = { namespace: config.namespace, session_id: session, folder };
    // Naming this folder clears notOurs, unless a child started elsewhere.
    if (where && !elsewhere && !openCodeChildrenElsewhere.has(session))
        notOurs.delete(session);
    switch (asString(e.type)) {
        case 'session.created': {
            const parent = asString(data.parentID);
            // A created event speaks about the session again: its end no longer holds.
            endedSessions.delete(session);
            resolvedSessionRoots.delete(session);
            unresolvedSessionLookups.delete(session);
            // A child in this folder is a subagent: its calls go as its top
            // session's; the parent is the truth even without a location.
            if (parent && !elsewhere) {
                recordSessionParent(session, parent);
                keepSessionParent(folder, session, parent);
            }
            if (parent && elsewhere)
                openCodeChildrenElsewhere.add(session);
            if (!where || elsewhere || parent) {
                notOurs.add(session);
                openCodeSessionsHere.delete(session);
                return undefined;
            }
            notOurs.delete(session);
            openCodeSessionsHere.add(session);
            return { ...base, kind: 'start' };
        }
        case 'session.compaction.ended': {
            const reason = asString(data.reason);
            const report = reason
                ? { ...base, kind: 'compact', reason }
                : { ...base, kind: 'compact' };
            // Not ours (child, other folder, or unseen location-less): only its recall
            // epoch starts over; its file touches were recorded under its own id.
            if (elsewhere ||
                sessionParents.has(session) ||
                notOurs.has(session) ||
                (!where && !openCodeSessionsHere.has(session))) {
                notOurs.add(session);
                return { ...report, recall_only: true };
            }
            openCodeSessionsHere.add(session);
            return report;
        }
        case 'session.deleted':
            openCodeChildrenElsewhere.delete(session);
            const notReported = notOurs.delete(session) || sessionParents.has(session);
            endedSessions.add(session);
            boundSessionParentCache(endedSessions);
            resolvedSessionRoots.delete(session);
            unresolvedSessionLookups.delete(session);
            if (!elsewhere && sessionParents.delete(session))
                keepSessionParent(folder, session, null);
            startHandoffsToShow.delete(session);
            pendingStartReports.delete(session);
            startReportsStarted.delete(session);
            clearCompactionReports(session);
            if (elsewhere || notReported) {
                openCodeSessionsHere.delete(session);
                return undefined;
            }
            // Location-less and never seen here: not ours to end (P2-15).
            if (!where && !openCodeSessionsHere.has(session)) {
                notOurs.add(session);
                return undefined;
            }
            openCodeSessionsHere.delete(session);
            return { ...base, kind: 'end', reason: 'deleted' };
        default:
            return undefined;
    }
}
/**
 * Reads OpenCode's event stream (`ctx.event.subscribe()` returns an async
 * iterable) for the life of the plugin and reports each mapped event. A
 * stream that ends or fails stops the reports, never the plugin.
 */
export async function watchOpenCodeSessions(stream, folder, sessionDir = folder) {
    const events = stream;
    if (!events || typeof events[Symbol.asyncIterator] !== 'function')
        return;
    loadSessionParents(folder);
    const notOurs = new Set();
    try {
        for await (const event of events) {
            const e = asRecord(event);
            const type = asString(e.type);
            if (type === 'session.compaction.failed') {
                const failed = asString(asRecord(e.data).sessionID);
                if (failed)
                    trackCompactionReport(failed, Promise.resolve());
            }
            const body = openCodeSessionReport(event, folder, notOurs, sessionDir);
            const client = mcpClient;
            if (!body || !client) {
                // A compaction we can't report: end any hook wait so context doesn't stall.
                if (type === 'session.compaction.ended') {
                    const sid = asString(asRecord(e.data).sessionID);
                    if (sid)
                        trackCompactionReport(sid, Promise.resolve());
                }
                continue;
            }
            if (body.kind === 'start' && !claimStartReport(body.session_id))
                continue;
            const report = queueOpenCodeReport(client.queueSessionEvent(body, folder));
            if (body.kind === 'start')
                trackPendingStartReport(body.session_id, report);
            if (body.kind === 'compact')
                trackCompactionReport(body.session_id, report);
        }
    }
    catch {
        // The stream is a convenience: without it OpenCode claims age out.
    }
    finally {
        openCodeSessionStream = false;
        clearAllCompactionReports();
    }
    await openCodeReports;
}
/** Whether Copilot CLI runs our own hook for `event` in this project. */
function hasCopilotHook(event, projectRoot) {
    try {
        const { hooks } = JSON.parse(readFileSync(join(projectRoot, '.github', 'hooks', 'neurostrata.json'), 'utf8'));
        return (existsSync(join(projectRoot, '.NeuroStrata', 'plugins', 'github-cli', 'cli-hook.mjs')) &&
            hooks[event].some((entry) => [entry.bash, entry.powershell].some((command) => /[\\/]github-cli[\\/]cli-hook\.mjs/.test(String(command)))));
    }
    catch {
        return false;
    }
}
/** Whether Cursor runs our own hook in this project, by the one whose text it
 *  shows for sure. */
function hasCursorHook(projectRoot) {
    try {
        const { hooks } = JSON.parse(readFileSync(join(projectRoot, '.cursor', 'hooks.json'), 'utf8'));
        return hooks.postToolUse.some((entry) => {
            const command = String(entry.command);
            // Both shells' way to write a quote inside single quotes.
            const runner = /(['"])(\S.*[\\/]cursor[\\/]cli-hook\.mjs)\1/
                .exec(command)?.[2]
                .replace(/'\\''|''/g, "'") ??
                /\S+[\\/]cursor[\\/]cli-hook\.mjs/.exec(command)?.[0];
            return !!runner && existsSync(resolve(projectRoot, runner));
        });
    }
    catch {
        return false;
    }
}
/** Whether this is Claude Code's hook in Cursor, which runs our own hook beside
 *  it, in no known order, and calls the conversation by the same id. Ours then
 *  brings the rules, the handoff note and the frame. Cursor gives every hook a
 *  `cursor_version` (its hooks page); Claude Code sends no such field. */
export function ourCursorHookRuns(event) {
    return (activeHarnessName === 'Claude Code' &&
        typeof event.cursor_version === 'string' &&
        hasCursorHook(effectiveProjectRoot(config)));
}
/** Whether Copilot CLI sent this input to Claude Code's hook. Claude Code never
 *  calls a start `new` and sends no timestamp. */
export function isClaudeHookInCopilot(event) {
    return (activeHarnessName === 'Claude Code' &&
        (event.source === 'new' || event.timestamp !== undefined));
}
/** Whether this is Claude Code's hook in Copilot CLI, which ran our own hook
 *  for the same event before it. */
function ourCopilotHookRan(name, event) {
    return (isClaudeHookInCopilot(event) &&
        hasCopilotHook(name, effectiveProjectRoot(config)));
}
/** Whether a session start begins without the text of earlier hooks. A resumed
 *  session has it back, but not in Copilot CLI (whose own input says
 *  `sessionId`): there the text of a start hook lasts as long as the process.
 *  Our Copilot hook may have been killed, so on a resume Claude Code's hook
 *  there resets too: the rules may come twice, but none is missing. */
function startsEmpty(event) {
    if (isClaudeHookInCopilot(event) && event.source !== 'resume')
        return !ourCopilotHookRan('sessionStart', event);
    return (event.source !== 'resume' ||
        event.sessionId !== undefined ||
        isClaudeHookInCopilot(event));
}
/**
 * The first step of a session start in every hook runner that can wait: hosts
 * start their MCP server, and with it the daemon, beside this hook and hold
 * the first model call for it. Runs before the start report, so that its
 * answer, the handoffs, is still shown. After a clear or compaction the MCP
 * server runs already and starts no daemon. Copilot CLI runs Claude Code's
 * hooks too, after its own: when our Copilot hook waited, that is enough.
 * With saved rules to show it does not wait; a later hook brings the rest.
 */
export async function waitForStartingDaemon(harness, name, event) {
    const { source } = event;
    if (name.toLowerCase() !== 'sessionstart' ||
        source === 'clear' ||
        source === 'compact' ||
        (harness === 'claude' &&
            (ourCopilotHookRan('sessionStart', event) || ourCursorHookRuns(event))))
        return;
    if (mcpClient && !hasSavedRules())
        await waitForDaemon(mcpClient).catch(() => { });
}
/**
 * A hook runner's lifecycle step, the same on every runner: SessionEnd and
 * PreCompact report the handoff; SessionStart reports the start and returns
 * the handoff text its frame shows. Event names match in any case (Copilot
 * CLI spells them in camelCase). Never throws; '' when there is nothing to
 * show.
 */
export async function lifecycleHookStep(name, event, env = process.env) {
    try {
        const lower = name.toLowerCase();
        const ends = lower === 'sessionend' || lower === 'precompact';
        if (!ends && ourCursorHookRuns(event)) {
            const session = lifecycleSession(event);
            if (session)
                startHandoffsTaken.add(session);
            if (lower === 'sessionstart')
                return '';
        }
        if (ends) {
            // No later hook needs the note of a start that still waits, and the
            // report behind it has to go out.
            noteWanted = true;
            await writeSessionHandoff({ ...event, hook_event_name: name }, env);
            return '';
        }
        if (lower === 'sessionstart') {
            // Cursor can drop the text of its start (a known bug): the note is shown
            // there and stays queued for the first hook after a tool call.
            noteWanted = activeHarnessName !== 'Cursor';
            // Early, so that a slow daemon has time to answer before the report's
            // time is up: some rules fit no later hook.
            const started = await besideSlowCall(reportSessionStart(event, env), 250);
            const text = renderHandoffs(started?.handoffs);
            // Shown with this frame, so not again after the rules.
            if (text)
                takeStartHandoffs(lifecycleSession(event));
            return text;
        }
    }
    catch {
        // A lifecycle report never changes the hook's reply.
    }
    return '';
}
// Kept for one release, so that an adapter built against 1.20.0 still loads.
// The daemon chooses the rules and records them now.
/** @deprecated Nothing in the plugin uses this limit. */
export const WORKING_SET_GOLDEN_SUMMARY_MAX_BYTES = 64 * 1024;
/** @deprecated Nothing in the plugin uses this limit. */
export const WORKING_SET_TIER0_MAX_BYTES = 3072;
/** @deprecated The plugin no longer searches for a rule window. */
export const wsShaCallsForTesting = () => 0;
/** @deprecated Always empty: `golden_rules` calls choose the rules. */
export function wsDecideRuleWindow(_input) {
    return {
        body: '',
        fingerprint: wsSha(''),
        branch: 'none',
        start: 0,
        shown: 0
    };
}
/** @deprecated Always empty, as `wsDecideRuleWindow`. */
export function renderRuleWindowForTesting(..._args) {
    return wsDecideRuleWindow();
}
/** @deprecated Use `currentRulesBlock`. Says that the rules could not be
 *  loaded, because the session state no longer holds them. */
export function renderWorkingSetTier0Prefix(..._args) {
    return {
        text: RULES_FAILED_BLOCK,
        usedBytes: Buffer.byteLength(RULES_FAILED_BLOCK),
        fingerprint: wsSha(RULES_FAILED_BLOCK),
        goldenFingerprint: wsSha(''),
        rulesLeftOut: true
    };
}
/** @deprecated The daemon records what was sent. */
export async function recordWorkingSetFrameDelivered(..._args) { }
/** @deprecated `golden` and `fallback` are not used. */
export async function persistInjectionMarks(scope, _golden, last, _fallback, delivered) {
    await persistFrameMarks(scope, last, delivered);
}
/** @deprecated Always empty: every launch asks the daemon. */
export const cachedTaskInjection = new Map();
/** @deprecated The same empty map as `cachedTaskInjection`. */
export const cachedSubagentPromptByTask = cachedTaskInjection;
/** @deprecated Use `guardSubagentPromptInjection`, which also says why a
 *  launch must be refused. */
export async function enrichAndInjectSubagentPrompt(target, namespace, taskId) {
    const { prompt } = target;
    if (typeof prompt !== 'string' || prompt.includes(SUBAGENT_CONTEXT_MARKER))
        return false;
    return (await guardSubagentPromptInjection([target], namespace, taskId)).ok;
}
export function createHarnessPlugin(pluginId = 'neurostrata', harnessName = 'OpenCode') {
    activeHarnessName = harnessName;
    return {
        id: pluginId,
        name: harnessName,
        setup: initialize,
        initialize,
        handleHookEvent,
        handleClaudeHookEvent,
        onTurnEnd,
        fetchContextPlan,
        adapterStatus
    };
}
import { createHash as openClawCreateHash } from 'node:crypto';
import * as openClawFs from 'node:fs';
import * as openClawPath from 'node:path';
function createOpenClawShim() {
    const createHash = openClawCreateHash;
    const { lstatSync, readFileSync, realpathSync } = openClawFs;
    const { join, relative, resolve } = openClawPath;
    let config = resolveConfig({});
    let mcpClient = null;
    let pluginCtx = null;
    let sessionProjectDir;
    let activeSessionId = null;
    let activeTaskId = null;
    let mutationsSinceNote = 0;
    const mutationsByScope = new Map();
    function mutationScopeKey(sessionId, taskId, worktree) {
        const wt = (worktree ?? sessionProjectDir ?? process.cwd()).trim() || process.cwd();
        return JSON.stringify([
            (sessionId ?? activeSessionId ?? '__default_session__').trim() ||
                '__default_session__',
            (taskId ?? activeTaskId ?? '__default_task__').trim() ||
                '__default_task__',
            canonicalRoot(wt) ?? wt
        ]);
    }
    function getMutationsSinceNote(sessionId, taskId, worktree) {
        return (mutationsByScope.get(mutationScopeKey(sessionId, taskId, worktree)) ?? 0);
    }
    function bumpMutationsSinceNote(sessionId, taskId, worktree) {
        const key = mutationScopeKey(sessionId, taskId, worktree);
        const next = (mutationsByScope.get(key) ?? 0) + 1;
        mutationsByScope.set(key, next);
        mutationsSinceNote = next;
        return next;
    }
    function resetMutationsSinceNote(sessionId, taskId, worktree) {
        const sid = (sessionId ?? activeSessionId ?? '__default_session__').trim() ||
            '__default_session__';
        const tid = (taskId ?? activeTaskId ?? '__default_task__').trim() ||
            '__default_task__';
        if (worktree && worktree.trim() !== '') {
            mutationsByScope.set(mutationScopeKey(sid, tid, worktree), 0);
        }
        for (const existingKey of Array.from(mutationsByScope.keys())) {
            try {
                const [kSid, kTid] = JSON.parse(existingKey);
                if (kSid === sid && kTid === tid) {
                    mutationsByScope.set(existingKey, 0);
                }
            }
            catch {
                // ignore malformed key
            }
        }
        mutationsSinceNote = 0;
    }
    function asString(value) {
        return typeof value === 'string' && value.length > 0 ? value : undefined;
    }
    function asRecord(value) {
        return value !== null && typeof value === 'object' && !Array.isArray(value)
            ? value
            : {};
    }
    function requireCtx() {
        if (!pluginCtx)
            throw new Error('NeuroStrata plugin used before initialize()');
        return pluginCtx;
    }
    function canonicalRoot(root) {
        try {
            const real = realpathSync.native(root).replace(/\\/g, '/');
            return real.length > 1 ? real.replace(/\/+$/u, '') : real;
        }
        catch {
            return null;
        }
    }
    function parentSessionId(root) {
        const canonical = canonicalRoot(root);
        if (!canonical)
            return null;
        try {
            const stateDir = join(canonical, '.NeuroStrata');
            const stateStat = lstatSync(stateDir);
            if (!stateStat.isDirectory() || stateStat.isSymbolicLink())
                return null;
            const realStateDir = canonicalRoot(stateDir);
            if (!realStateDir || realStateDir !== `${canonical}/.NeuroStrata`)
                return null;
            const path = join(realStateDir, 'active_session.json');
            const stat = lstatSync(path);
            if (!stat.isFile() || stat.isSymbolicLink() || stat.size > 1048576)
                return null;
            return (asString(asRecord(JSON.parse(readFileSync(path, 'utf8'))).session_id) ??
                null);
        }
        catch {
            return null;
        }
    }
    function workingSetScope(root, namespace, sessionId) {
        const canonical = canonicalRoot(root);
        if (!canonical)
            return null;
        // Never borrow the top-level file session_id: it may belong to another
        // session that last claimed in this folder. Without a host session id we
        // fail closed (no session-scoped match) rather than spoofing identity.
        const stableSession = asString(sessionId) ?? activeSessionId ?? undefined;
        const ns = usableNamespace(namespace) ?? discoverProjectNamespace(canonical);
        if (!stableSession || !ns)
            return null;
        return {
            projectRoot: canonical,
            projectId: createHash('sha256').update(canonical, 'utf8').digest('hex'),
            namespace: ns,
            sessionId: stableSession,
            epoch: currentSessionEpoch(stableSession)
        };
    }
    function relativePath(root, path) {
        const trimmed = path.trim();
        if (!trimmed)
            return null;
        const rel = relative(resolve(root), resolve(root, trimmed)).replace(/\\/g, '/');
        if (!rel || rel === '..' || rel.startsWith('../'))
            return null;
        return rel;
    }
    function eventId(eventName, nativeId) {
        const id = asString(nativeId);
        return id ? `openclaw:${eventName}:${id}` : undefined;
    }
    async function markFile(path, nativeId) {
        const normalized = relativePath(sessionProjectDir ?? process.cwd(), path);
        const scope = workingSetScope(sessionProjectDir ?? process.cwd(), config.namespace, activeSessionId);
        if (!normalized || !scope)
            return;
        const touch = {
            id: `file:${normalized}`,
            kind: 'file',
            path: normalized
        };
        try {
            await markWorkingSetTouches(scope, [touch], eventId('beforeFileOp', nativeId));
        }
        catch {
            // GC observation never blocks a host file operation.
        }
    }
    function resetOpenClawState() {
        resetState();
        activeSessionId = null;
        activeTaskId = null;
        mutationsSinceNote = 0;
        mutationsByScope.clear();
    }
    async function openClawInitialize(ctx) {
        resetOpenClawState();
        pluginCtx = ctx ?? null;
        sessionProjectDir = resolveProjectRoot(ctx);
        config = resolveConfig(ctx?.config ?? ctx ?? {}, sessionProjectDir);
        const token = config.bearerToken ?? loadDaemonToken(config.tokenFile);
        mcpClient = new NeuroStrataMCPClient({
            endpoint: config.endpoint,
            token,
            timeoutMs: config.requestTimeoutMs
        });
        await initialize({
            ...ctx,
            projectDir: sessionProjectDir,
            config,
            hooks: undefined,
            tool: undefined,
            session: undefined
        });
        await ctx?.hooks?.beforeFileOp?.(wrapFileOp);
        await ctx?.hooks?.onTurnEnd?.(onTurnEnd);
        ctx?.logger?.info?.('NeuroStrata OpenClaw plugin initialized', {
            namespace: config.namespace,
            endpoint: config.endpoint
        });
    }
    async function ensureInitialized(event) {
        if (mcpClient)
            return;
        await openClawInitialize({
            projectDir: resolveHookProjectDir('openclaw', event),
            config: {}
        });
    }
    async function runActionGuard(actionType, payload, opts) {
        const cwd = process.cwd();
        const session_id = opts?.sessionId ?? activeSessionId ?? 'unknown';
        const active_task_id = opts?.taskId ?? activeTaskId;
        const worktree = opts?.worktree ?? sessionProjectDir ?? cwd;
        const scopedMutations = getMutationsSinceNote(session_id, active_task_id, worktree);
        if (!config.strictMode) {
            bumpMutationsSinceNote(session_id, active_task_id, worktree);
            return { verdict: 'pass' };
        }
        try {
            if (!mcpClient)
                throw new Error('NeuroStrata MCP client not initialized');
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
            });
            const result = parseGuardValidate(text);
            if (result.verdict === 'reject') {
                const reason = result.reasons.join('; ') ||
                    result.constraints.join('; ') ||
                    result.bucket;
                return {
                    verdict: 'reject',
                    reason,
                    ruleIds: result.rule_ids,
                    guardVerdict: result
                };
            }
        }
        catch (error) {
            return { verdict: 'unavailable', message: String(error) };
        }
        bumpMutationsSinceNote(session_id, active_task_id, worktree);
        return { verdict: 'pass' };
    }
    const OPENCLAW_FILE_OP_TOOLS = {
        write_file: 'write',
        write: 'write',
        edit: 'edit',
        patch_file: 'edit',
        delete: 'delete',
        mkdir: 'mkdir'
    };
    const OPENCLAW_SHELL_TOOLS = ['terminal', 'bash', 'shell', 'command'];
    // Harness-prefixed spellings of a subagent tool: `functions.Task` (OpenAI
    // function namespace), `mcp__<server>__Task` (MCP) and `openclaw_Task`
    // (runner prefix). Only these namespaces normalize: a plain tool such as
    // `my_task` must not be mistaken for a subagent launch.
    const OPENCLAW_TOOL_NAMESPACES = new Set(['functions', 'mcp', 'openclaw']);
    function normalizeOpenClawToolName(name) {
        if (isSubagentTool(name))
            return name;
        const parts = name.split(/[.:_]+/).filter(Boolean);
        if (parts.length < 2)
            return name;
        const bare = parts[parts.length - 1];
        return OPENCLAW_TOOL_NAMESPACES.has(parts[0]) && isSubagentTool(bare)
            ? bare
            : name;
    }
    function guardToHookResponse(guard) {
        if (guard.verdict === 'reject') {
            return {
                hookSpecificOutput: {
                    hookEventName: 'PreToolUse',
                    permissionDecision: 'deny',
                    permissionDecisionReason: `Zero-Action Start violation: ${guard.reason}`
                }
            };
        }
        if (guard.verdict === 'unavailable') {
            return {
                hookSpecificOutput: {
                    hookEventName: 'PreToolUse',
                    permissionDecision: 'deny',
                    permissionDecisionReason: `Guard validation unavailable (NeuroStrata core degraded): ${guard.message}`
                }
            };
        }
        return {
            hookSpecificOutput: {
                hookEventName: 'PreToolUse',
                permissionDecision: 'allow'
            }
        };
    }
    async function handleHookEvent(event) {
        await ensureInitialized(event);
        const hookEventName = asString(event.hook_event_name) ??
            asString(event.eventName) ??
            'PreToolUse';
        const toolName = normalizeOpenClawToolName(asString(event.tool_name) ?? asString(event.toolName) ?? '');
        const rawInput = event.tool_input ?? event.input ?? event.args ?? {};
        const toolInput = asRecord(rawInput);
        const hostSession = asString(event.session_id) ??
            asString(event.sessionID) ??
            asString(event.sessionId);
        const hostAgentId = asString(event.agent_id) ?? asString(event.agentId);
        if (hookEventName !== 'PreToolUse') {
            if (hookEventName === 'Stop' && typeof event.transcript === 'string') {
                try {
                    await observeTurnEnd({
                        role: 'assistant',
                        content: event.transcript
                    });
                }
                catch {
                    // Turn-end handling is fail-soft for the runner.
                }
            }
            return { continue: true };
        }
        if (isSubagentTool(toolName)) {
            const targets = [toolInput];
            for (const key of ['input', 'args']) {
                const nested = asRecord(toolInput[key]);
                if (Object.keys(nested).length > 0)
                    targets.push(nested);
            }
            const injection = await guardSubagentPromptInjection(targets, config.namespace, activeTaskId, hostSession ?? activeSessionId);
            if (!injection.ok) {
                return {
                    hookSpecificOutput: {
                        hookEventName: 'PreToolUse',
                        permissionDecision: 'deny',
                        permissionDecisionReason: `Subagent launch blocked: ${injection.reason}`
                    }
                };
            }
            return {
                hookSpecificOutput: {
                    hookEventName: 'PreToolUse',
                    permissionDecision: 'allow',
                    updatedInput: toolInput
                }
            };
        }
        const fileOpType = OPENCLAW_FILE_OP_TOOLS[toolName];
        const hookOpts = {
            sessionId: hostSession ?? activeSessionId,
            taskId: asString(toolInput.active_task_id) ?? activeTaskId,
            worktree: asString(toolInput.worktree) ??
                asString(toolInput.cwd) ??
                asString(event.cwd) ??
                sessionProjectDir ??
                process.cwd()
        };
        const scoped = addSessionWorktree(toolName, toolInput, sessionProjectDir ?? asString(event.cwd) ?? process.cwd());
        const stamped = stampHarnessSessionId(toolName, toolInput, hostSession, hostAgentId);
        if (fileOpType) {
            const path = asString(toolInput.path) ?? asString(toolInput.filePath) ?? '';
            await markFile(path, event.tool_use_id ?? event.toolUseId);
            const payload = JSON.stringify({
                path,
                content: asString(toolInput.content),
                oldContent: asString(toolInput.oldContent),
                newContent: asString(toolInput.newContent)
            });
            return guardToHookResponse(await runActionGuard(fileOpType, payload, hookOpts));
        }
        if (OPENCLAW_SHELL_TOOLS.includes(toolName)) {
            return guardToHookResponse(await runActionGuard(toolName, JSON.stringify(toolInput), hookOpts));
        }
        if (toolName.includes('neurostrata_task_claim') ||
            toolName.includes('neurostrata_task_update') ||
            toolName.includes('neurostrata_task_complete')) {
            // Only the host event's session id names this session: the tool's
            // caller-supplied session_id argument must never repoint the
            // working-set scope (#517).
            if (hostSession)
                activeSessionId = hostSession;
            const taskId = asString(toolInput.id) ?? activeTaskId;
            if (toolName.includes('neurostrata_task_claim') ||
                toolName.includes('neurostrata_task_complete') ||
                toolInput.note !== undefined) {
                resetMutationsSinceNote(activeSessionId, taskId, asString(toolInput.worktree) ??
                    sessionProjectDir ??
                    asString(event.cwd) ??
                    process.cwd());
            }
            if (toolName.includes('neurostrata_task_complete'))
                activeTaskId = null;
            else if (taskId)
                activeTaskId = taskId;
        }
        return {
            hookSpecificOutput: {
                hookEventName: 'PreToolUse',
                permissionDecision: 'allow',
                ...(scoped || stamped ? { updatedInput: toolInput } : {})
            }
        };
    }
    async function wrapFileOp(op) {
        await markFile(op.path, asRecord(op).id);
        if (op.path && op.path.trim() !== '') {
            try {
                const recalls = await prefetchMemoriesForFiles(config.namespace, [op.path], 
                // OpenClaw reports no compaction or clear, so the daemon could
                // not tell when a rule left the context: every touch is sent
                // stateless and shows all its rules.
                {
                    projectRoot: sessionProjectDir,
                    stateless: true,
                    // Names the host session on the ledger row and receipt; the receipt can renew its claim.
                    sessionId: activeSessionId
                });
                const snippets = recalls.flatMap((r) => r.snippets);
                const recalled = recalls.filter((r) => r.snippets.length > 0);
                if (snippets.length > 0) {
                    const conversation = requireCtx().conversation;
                    if (typeof conversation?.injectSystemMessage !== 'function') {
                        // The recall happened but cannot reach the agent: say so as the
                        // injection failure it is, with how many recalls were lost, not
                        // as a prefetch error (F0383).
                        requireCtx().logger?.warn?.(`File-touch recall not injected: conversation.injectSystemMessage is unavailable (${recalled.length} recall(s) lost)`, { path: op.path, lost: recalled.length });
                    }
                    else {
                        await conversation.injectSystemMessage(`[NeuroStrata] Governing memories for ${op.path}:\n${snippets.join('\n')}`);
                    }
                }
            }
            catch (error) {
                requireCtx().logger?.warn?.('File-touch prefetch failed', {
                    path: op.path,
                    error: String(error)
                });
            }
        }
        if (!config.strictMode) {
            bumpMutationsSinceNote(activeSessionId, activeTaskId, sessionProjectDir ?? process.cwd());
            return { allowed: true };
        }
        const actionType = op.type;
        const payload = JSON.stringify({
            path: op.path,
            content: op.content,
            oldContent: op.oldContent,
            newContent: op.newContent
        });
        const guard = await runActionGuard(actionType, payload);
        if (guard.verdict === 'reject') {
            requireCtx().logger?.warn?.('Guard rejected file operation', {
                actionType,
                session_id: activeSessionId ?? 'unknown',
                active_task_id: activeTaskId,
                worktree: process.cwd(),
                reason: guard.reason,
                rule_ids: guard.ruleIds
            });
            return {
                allowed: false,
                reason: `Zero-Action Start violation: ${guard.reason}`,
                guardVerdict: guard.guardVerdict,
                degraded: false
            };
        }
        if (guard.verdict === 'unavailable') {
            requireCtx().logger?.error?.('Guard validation failed', {
                error: guard.message
            });
            return {
                allowed: false,
                reason: `Guard validation unavailable (NeuroStrata core degraded): ${guard.message}`,
                degraded: true
            };
        }
        return { allowed: true };
    }
    function trackFromTurn(turn) {
        const lower = turn.content.toLowerCase();
        if (!lower.includes('neurostrata_task_claim') &&
            !lower.includes('neurostrata_task_update') &&
            !lower.includes('neurostrata_task_complete'))
            return;
        const taskId = /(?<![\w-])id["'\s]*[:=]\s*["']([^"']+)[""']/.exec(turn.content)?.[1];
        // Turn content is caller-controlled text: it never names this session
        // (#517). Only the host-provided turn.sessionId may scope the working set.
        if (lower.includes('neurostrata_task_claim') ||
            lower.includes('neurostrata_task_complete') ||
            (lower.includes('neurostrata_task_update') && lower.includes('note'))) {
            resetMutationsSinceNote(turn.sessionId ?? activeSessionId, taskId ?? activeTaskId, sessionProjectDir ?? process.cwd());
        }
        if (lower.includes('neurostrata_task_complete'))
            activeTaskId = null;
        else if (taskId)
            activeTaskId = taskId;
    }
    async function onTurnEnd(turn) {
        const observed = observeTurnEnd(turn);
        // Every turn, whatever the session file or the task frame did: a rule can
        // change while the frame does not. The ask starts here, so another setup
        // during the wait can't change whose rules this turn gets.
        const block = await rulesBlockAfter(config.namespace, sessionProjectDir ?? process.cwd(), observed);
        try {
            upsertRulesBlock(turn, block);
        }
        catch {
            // A turn the host froze stays as it is.
        }
        await observed;
    }
    /** A turn end without the rules: a Stop event's turn goes back to nobody,
     *  so it does not ask the daemon for them. */
    async function observeTurnEnd(turn) {
        trackFromTurn(turn);
        const text = turn.content;
        const scope = workingSetScope(sessionProjectDir ?? process.cwd(), config.namespace, turn.sessionId ?? activeSessionId);
        if (scope) {
            try {
                const result = await runWorkingSetTurnBoundary(scope, eventId('onTurnEnd', turn.turnId), turn.turnId);
                // A turn that changed nothing must not get the frame again (F0595).
                deliverWorkingSetFrame(turn, result.frame, result.changed);
            }
            catch {
                // Turn-boundary GC is fail-soft.
            }
        }
        if (!config.intentDetection.enabled || turn.role === 'system')
            return;
        if (text.includes('neurostrata_task_create'))
            return;
        const signals = detectTaskIntentsLocal(text);
        if (signals.length === 0 || !config.intentDetection.injectReminder)
            return;
        const markers = signals.map((signal) => signal.marker).join(', ');
        await requireCtx().conversation?.injectSystemMessage?.(`[NeuroStrata] Task intent detected (${markers}) but no neurostrata_task_create in this turn. Consider creating a task to track this work.`);
    }
    return {
        id: 'neurostrata-openclaw',
        setup: openClawInitialize,
        initialize: openClawInitialize,
        handleHookEvent,
        onTurnEnd,
        resetState: resetOpenClawState
    };
}
export default createOpenClawShim();
//# sourceMappingURL=index.js.map
