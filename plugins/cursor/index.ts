/**
 * @neurostrata/cursor-plugin — Thin harness adapter over @neurostrata/plugin-core.
 *
 * Covers Cursor CLI / Agent and Grok Build (both read `.cursor/hooks.json`).
 * Re-exports the shared @neurostrata/plugin-core implementation (bundled into dist/index.js)
 * and builds one plugin via `createHarnessPlugin`. All behavior lives in core.
 */

export * from '@neurostrata/plugin-core'
import { createHarnessPlugin } from '@neurostrata/plugin-core'

export const plugin = createHarnessPlugin('neurostrata-cursor', 'Cursor')
export default plugin
