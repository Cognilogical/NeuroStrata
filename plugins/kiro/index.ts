/**
 * @neurostrata/kiro-plugin — Thin harness adapter over @neurostrata/plugin-core.
 *
 * Re-exports the shared @neurostrata/plugin-core implementation (bundled into dist/index.js)
 * and builds one Kiro CLI plugin via `createHarnessPlugin`. All behavior lives in core.
 */

export * from '@neurostrata/plugin-core'
import { createHarnessPlugin } from '@neurostrata/plugin-core'

export const plugin = createHarnessPlugin('neurostrata-kiro', 'Kiro')
export default plugin
