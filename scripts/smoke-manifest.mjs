// The smoke run's manifest, run.json: which scenarios were planned and which
// ran, for scripts/harness-pages.mjs, and the names of the checks that failed.
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'

const KINDS = [
  ['liverule', 'rule'],
  ['newrule', 'rule'],
  ['rule', 'rule'],
  ['fact', 'fact'],
  ['look', 'file'],
  ['note', 'handoff'],
  ['label', 'task'],
  ['edit', 'edit']
]

/** The kind of a marker, from its prefix, or null. */
export function markerKind(value) {
  const found = KINDS.find(([prefix]) =>
    new RegExp(`^${prefix}[0-9a-f]{12}$`).test(value)
  )
  return found ? found[1] : null
}

/** One harness in run.json. `checks` is the prefix of its check lines
 *  (`opencode-code rules`), which the page script reads to name failures.
 *  `notTested` says what this run leaves out for it, and `skippedPrompts` with
 *  what it skips its own trust or permission prompts, for its page. */
export function harnessRecord(agent, notTested = [], skippedPrompts) {
  const at = agent.pkg.lastIndexOf('@')
  return {
    name: (agent.sameInstallAs ?? agent).name,
    package: agent.pkg.slice(0, at),
    version: agent.pkg.slice(at + 1),
    mode: agent.sameInstallAs ? 'code' : 'plain',
    checks: agent.name,
    ...(notTested.length ? { not_tested: notTested } : {}),
    ...(skippedPrompts ? { skipped_prompts: skippedPrompts } : {})
  }
}

/** `${harness}/${mode}/${scenario}`: the scenario is a session label without
 *  its leading dash, or `first` when the label is empty. */
export function scenarioKey(harness, code, label) {
  return `${harness}/${code ? 'code' : 'plain'}/${label.replace(/^-/, '') || 'first'}`
}

const versionOf = (v) =>
  v?.ok && /^neurostrata-mcp (\d+\.\d+\.\d+\S*)\s*$/m.exec(v.text)?.[1]
    ? /^neurostrata-mcp (\d+\.\d+\.\d+\S*)\s*$/m.exec(v.text)[1]
    : 'unavailable'
const sha = (s) => createHash('sha256').update(String(s)).digest('hex')

export class RunManifest {
  constructor(dir) {
    this.file = path.join(dir, 'run.json')
    this.data = null
  }
  start({ newVersion, oldVersion, harnesses, planned, privateNames, options }) {
    const names = [...new Set(privateNames.filter(Boolean))]
    this.data = {
      log_schema: 1,
      started_at: new Date().toISOString(),
      versions: { new: versionOf(newVersion), old: versionOf(oldVersion) },
      harnesses,
      planned,
      options: options ?? { skip: [] },
      outcomes: {},
      markers: [],
      private_names_sha256: names.map(sha),
      // Lets the pages check hash only text as long as a name.
      private_name_lengths: [...new Set(names.map((n) => n.length))].sort(
        (a, b) => a - b
      ),
      capture_incomplete: false,
      state: 'running'
    }
    this.save()
  }
  ran(key, outcome) {
    if (!this.data) return
    this.data.outcomes[key] = outcome
    this.save()
  }
  /** The version an installer that takes the newest one really brought. */
  installed(name, version) {
    for (const h of this.data?.harnesses ?? [])
      if (h.name === name) h.version = version
    this.save()
  }
  marker(kind, value) {
    if (!this.data) return
    this.data.markers.push({ kind, value })
    this.save()
  }
  end(state, { captureIncomplete = false, captureLines, failedChecks } = {}) {
    if (!this.data) return
    // An interruption stands even if the normal finish runs after it.
    if (this.data.state !== 'interrupted') this.data.state = state
    this.data.capture_incomplete ||= captureIncomplete
    if (captureLines !== undefined) this.data.capture_lines = captureLines
    if (failedChecks) this.data.failed_checks = failedChecks
    this.save()
  }
  /** Through a temporary file and a rename, so a reader never sees half. */
  save() {
    try {
      const tmp = `${this.file}.tmp-${process.pid}`
      fs.writeFileSync(tmp, JSON.stringify(this.data, null, 2) + '\n')
      fs.renameSync(tmp, this.file)
    } catch {
      // The manifest never stops a run; a missing one makes pages refuse it.
    }
  }
}
