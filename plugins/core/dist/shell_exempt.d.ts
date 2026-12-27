/** find's actions that run commands, delete, or write files. The `-f`
 *  token denylist masks `-fls` and `-fprint*` today; they stay listed so a
 *  change to that denylist cannot open them. Mirrors
 *  `src/formal_kernel.rs::is_find_denied_arg`. */
export declare function isFindDeniedArg(arg: string): boolean;
/**
 * True only for shell tools whose payload is provably read-only/verification.
 * JSON payloads are unwrapped via `command`/`cmd`; substitutions, any
 * redirect, and chains containing any mutating segment fail closed.
 */
export declare function isZeroActionExemptShellPayload(actionType: string, payloadOrCommand: string): boolean;
//# sourceMappingURL=shell_exempt.d.ts.map