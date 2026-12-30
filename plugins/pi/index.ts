/**
 * @neurostrata/pi-plugin — Thin harness adapter over @neurostrata/plugin-core.
 *
 * Re-exports the shared @neurostrata/plugin-core implementation (bundled into dist/index.js)
 * and builds one Pi plugin via `createHarnessPlugin`. Pi loads `.pi/extensions/neurostrata.js`
 * which re-exports `./pi-extension.mjs`.
 */

export * from '@neurostrata/plugin-core'
import { createHarnessPlugin } from '@neurostrata/plugin-core'

export const plugin = createHarnessPlugin('neurostrata-pi', 'Pi')
export default plugin
