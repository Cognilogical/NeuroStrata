export interface BridgeInput {
    v: number;
    op: string;
    hook: string;
    payload: Record<string, unknown>;
    config: Record<string, unknown>;
    projectRoot: string;
    sessionId?: string;
}
export interface BridgeError {
    code: string;
    message: string;
    details?: Record<string, unknown>;
}
export type BridgeOutput = {
    ok: true;
    result: Record<string, unknown>;
} | {
    ok: false;
    error: BridgeError;
};
export declare const BRIDGE_PROTOCOL_VERSION = 1;
export declare function bridgeError(code: string, message: string, details?: Record<string, unknown>): BridgeOutput;
export declare function runBridge(input: BridgeInput): Promise<BridgeOutput>;
//# sourceMappingURL=bridge.d.ts.map