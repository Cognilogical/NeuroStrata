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
//# sourceMappingURL=shell_exempt.js.map