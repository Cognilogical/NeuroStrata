/**
 * @neurostrata/muse-plugin — Thin harness adapter over @neurostrata/plugin-core.
 *
 * Re-exports the shared @neurostrata/plugin-core implementation (bundled into dist/index.js)
 * and builds one Muse Code plugin via `createHarnessPlugin`. All behavior lives in core.
 */

export * from '@neurostrata/plugin-core'
import { createHarnessPlugin } from '@neurostrata/plugin-core'

export const plugin = createHarnessPlugin('neurostrata-muse', 'Muse Code')
export default plugin
