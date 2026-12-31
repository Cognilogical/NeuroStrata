// Pi, Hermes, Antigravity and Muse Code: how each is installed, started and
// scripted. The fields are those of agents.mjs.
import { randomUUID } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { createInterface } from 'node:readline'
import {
  MINUTE,
  child,
  lastLines,
  need,
  options,
  poll,
  root,
  run,
  state,
  within
} from './context.mjs'

const home = (...parts) => {
  const file = path.join(state.HOME, ...parts)
  fs.mkdirSync(path.dirname(file), { recursive: true })
  return file
}
const writeJson = (file, value) =>
  fs.writeFileSync(file, JSON.stringify(value, null, 2))
const prefix = (name, ...parts) => path.join(root, 'agents', name, ...parts)
const server = () => ({ command: state.agentBin, args: [] })

/** What NeuroStrata's installer wrote in the project, which must be there
 *  before the test puts it anywhere else. */
function installedFile(p, file) {
  const at = path.join(p.dir, file)
  need(fs.existsSync(at), `NeuroStrata's installer wrote no ${file}`)
  return at
}

// `withoutTrust` says what a run without --skip-trust-prompts leaves out for
// an agent: `cases` are the sessions it cannot run, with the reason, and
// `notTested` is what its page and run.json say. `skippedBy` is what they say
// of a run with that option.
const ASKS = 'its NeuroStrata calls need a permission: --skip-trust-prompts'
const UNKNOWN =
  'NeuroStrata calls are not known to run in it without --skip-trust-prompts'

/** Prompts until the scripted turns are used up. A prompt that uses none
 *  would go on for ever, so it ends the session. */
async function prompts(model, say) {
  await say('Please start.')
  while (model.turns.length > 0) {
    const left = model.turns.length
    await say('Please go on.')
    need(model.turns.length < left, 'a prompt did not reach the model')
  }
}

/** Starts a program that is asked over its standard input, one JSON object
 *  per line. `on` sees every object it answers, and returns the question when
 *  the program asks a person something: nobody is there, so the session fails. */
function lines(p, log, bin, args, env, on) {
  const c = child(bin, args, { home: state.HOME, cwd: p.dir, log, env })
  c.done.then(() => (c.ended = true))
  createInterface({ input: c.stdout }).on('line', (line) => {
    try {
      c.asks ||= on(JSON.parse(line))
    } catch {
      // Not an event.
    }
  })
  c.send = (value) => c.stdin.write(JSON.stringify(value) + '\n')
  c.wait = async (probe, what) => {
    const ok = await poll(() => c.asks || c.ended || probe(), 2 * MINUTE)
    need(!c.asks, `it asks a person, and nobody is there to answer: ${c.asks}`)
    need(ok && !c.ended, `${what}: ${lastLines(c.tail)}`)
  }
  return c
}

/** Ends such a program the way a closed terminal does. */
async function end(c) {
  c.stdin.end()
  const code = await within(c.done, 30_000, 'it did not end with its input')
  need(code === 0, `it exited ${code}: ${lastLines(c.tail)}`)
}

/** NeuroStrata's Pi plugin adds the rules only at a prompt, where it puts the
 *  whole current list into the system prompt. A rule corrected during a run
 *  comes with the next prompt. Pi itself would also take text from a hook
 *  after a tool call, which this plugin does not use. */
export const pi = {
  name: 'pi',
  title: 'Pi',
  reportsEnd: true,
  pkg: '@earendil-works/pi-coding-agent@1.12.0',
  wholeList: true,
  workPerPrompt: true,
  noHandoff: true,
  bringsNote: true,
  // A resume keeps the conversation with the first copy and brings one more.
  noteAgainAtResume: true,
  withoutTrust: {
    skippedBy: '--approve trusts the project folder',
    notTested: [
      'the plugin file in the project folder, where NeuroStrata installs it; Pi loads it only from a folder a person trusted, so the test loaded the plugin from the user folder'
    ]
  },
  look: (p, file) => ({ tool: 'read', args: { path: file } }),
  touch(p) {
    return this.look(p, p.linked)
  },
  // Its default for a server's tools: a script calls them.
  memory: (tool, args) => ({
    tool: 'codemode',
    memoryCall: true,
    args: {
      code: `return await tools.mcp__neurostrata__neurostrata_${tool}(${JSON.stringify(args)})`
    }
  }),
  setup(p, url) {
    writeJson(home('.pi/agent/models.json'), {
      providers: {
        smoke: {
          baseUrl: `${url}/v1`,
          api: 'openai-completions',
          apiKey: 'smoke',
          models: [{ id: 'smoke-model', contextWindow: 200_000 }]
        }
      }
    })
    // A short session compacts too: by default it keeps the last 20,000 tokens.
    writeJson(home('.pi/agent/settings.json'), {
      compaction: { keepRecentTokens: 1 }
    })
    writeJson(home('.pi/agent/mcp.json'), {
      mcpServers: { neurostrata: server() }
    })
    if (options.skipTrustPrompts) return
    // The user's own extensions need no trust: the installed plugin is loaded
    // from there.
    installedFile(p, '.pi/extensions/neurostrata.js')
    const plugin = installedFile(p, '.NeuroStrata/plugins/pi/pi-extension.mjs')
    fs.writeFileSync(
      home('.pi/agent/extensions/neurostrata.js'),
      `export { default } from ${JSON.stringify(plugin)}\n`
    )
  },
  async drive(p, model, session) {
    let settled = 0
    const c = lines(
      p,
      'pi.log',
      prefix('pi', 'node_modules/.bin/pi'),
      [
        ...['--mode', 'rpc', '--provider', 'smoke', '--model', 'smoke-model'],
        // It trusts the project folder, whose extension is not loaded else.
        ...(options.skipTrustPrompts ? ['--approve'] : []),
        ...(session.resume ? ['--session', session.resume.id] : [])
      ],
      { PI_OFFLINE: '1' },
      (e) => {
        if (e.type === 'agent_settled') settled++
        if (e.command === 'get_state') session.id = e.data?.sessionId
        // Its other requests of this type only show something.
        return (
          e.type === 'extension_ui_request' &&
          /^(select|confirm|input|editor)$/.test(e.method) &&
          JSON.stringify(e).slice(0, 300)
        )
      }
    )
    session.process = c
    c.send({ type: 'get_state' })
    await c.wait(() => session.id, 'it told no session id')
    await prompts(model, async (message) => {
      const before = settled
      model.note('prompt', 'requested')
      c.send({ type: 'prompt', message })
      await c.wait(() => settled > before, `no answer to "${message}"`)
    })
    await end(c)
  }
}

/** Hermes shows the model only what a hook says at a prompt; that text stays
 *  in the conversation. */
export const hermes = {
  name: 'hermes',
  title: 'Hermes',
  pkg: 'hermes-agent@1.1.2',
  harness: 'nous-hermes',
  keepsModelAddress: true,
  workPerPrompt: true,
  hookOnList: true,
  noHandoff: true,
  bringsNote: true,
  // As in Pi.
  noteAgainAtResume: true,
  // Its review of a session for its skills runs beside the conversation.
  helperWords: /You can only call (memory|skill)/,
  startStays: true,
  // Its installer and the program, both at the commit of the release v1.1.2.
  installer: `commit=d8778557d325ba4ad5c7da02ec9717c7e7b72e66
curl -fsSL "https://raw.githubusercontent.com/NousResearch/hermes-agent/\
$commit/scripts/install.sh" | bash -s -- --commit "$commit" --non-interactive \
--skip-browser --skip-computer-use --no-gateway-service`,
  look: (p, file) => ({
    tool: 'read_file',
    args: { path: path.join(p.dir, file) }
  }),
  touch(p) {
    return this.look(p, p.linked)
  },
  memory: (tool, args) => ({
    tool: `mcp__neurostrata__neurostrata_${tool}`,
    args
  }),
  spawn: (p) => ({
    spawns: true,
    tool: 'delegate_task',
    args: { goal: `Please look at ${p.plain}.` }
  }),
  config: () => home('.hermes/config.yaml'),
  /** NeuroStrata's installer looks for the profile, so it stands before. */
  prepare() {
    if (fs.existsSync(this.config())) return
    fs.writeFileSync(
      this.config(),
      `model:
  provider: custom
  default: smoke-model
  base_url: http://127.0.0.1:1/v1
  api_key: smoke
  context_length: 200000
mcp_servers:
  neurostrata:
    command: ${JSON.stringify(state.agentBin)}
    args: []
`
    )
  },
  setup(p, url) {
    this.prepare()
    const text = fs.readFileSync(this.config(), 'utf8')
    fs.writeFileSync(
      this.config(),
      text.replace(/base_url: .*/, `base_url: ${url}/v1`)
    )
  },
  /** The background programs that run its sessions now. They stay for a while
   *  after a session. */
  programs: () =>
    fs.readdirSync('/proc').filter((pid) => {
      if (!/^\d+$/.test(pid)) return false
      try {
        const args = fs.readFileSync(`/proc/${pid}/cmdline`, 'utf8')
        return /\0gateway\0run(\0|$)/.test(args)
      } catch {
        return false
      }
    }),
  async quit(p) {
    const ran = this.programs().length > 0
    const { code, tail } = await run(
      prefix('hermes', '.local/bin/hermes'),
      ['gateway', 'stop'],
      { home: state.HOME, cwd: p.dir, log: 'hermes-stop.log' }
    )
    const gone = await poll(() => this.programs().length === 0, 10_000)
    // With none running the command may well report a failure.
    need(
      gone && (code === 0 || !ran),
      `its gateway did not stop: ${lastLines(tail)}`
    )
  },
  async drive(p, model, session) {
    if (session.once) {
      model.note('prompt', 'requested')
      const { code, tail } = await run(
        prefix('hermes', '.local/bin/hermes'),
        [
          'chat',
          ...(session.resume ? ['--resume', session.resume.id] : []),
          ...['-q', 'Please start.']
        ],
        { home: state.HOME, cwd: p.dir, log: 'hermes.log' },
        2 * MINUTE
      )
      session.id = /--resume (\S+)/.exec(tail)?.[1]
      need(code === 0, `it exited ${code}: ${lastLines(tail)}`)
      return session.closing?.()
    }
    let calls = 0
    const answers = new Map()
    const c = lines(
      p,
      'hermes.log',
      prefix('hermes', '.local/bin/hermes'),
      ['acp'],
      {},
      (e) => {
        if (e.id !== undefined && !e.method) answers.set(e.id, e)
        // A request of its own, such as session/request_permission.
        else if (e.id !== undefined)
          return `${e.method} ${JSON.stringify(e.params).slice(0, 300)}`
      }
    )
    session.process = c
    const ask = async (method, params) => {
      const id = ++calls
      c.send({ jsonrpc: '2.0', id, method, params })
      await c.wait(() => answers.has(id), `no answer to ${method}`)
      const { error, result } = answers.get(id)
      need(!error, `${method} failed: ${JSON.stringify(error)}`)
      return result
    }
    await ask('initialize', { protocolVersion: 1, clientCapabilities: {} })
    const at = { cwd: p.dir, mcpServers: [] }
    if (session.resume) {
      session.id = session.resume.id
      await ask('session/load', { ...at, sessionId: session.id })
    } else session.id = (await ask('session/new', at)).sessionId
    await prompts(model, async (text) => {
      model.note('prompt', 'requested')
      await ask('session/prompt', {
        sessionId: session.id,
        prompt: [{ type: 'text', text }]
      })
    })
    await end(c)
  }
}

export const antigravity = {
  name: 'antigravity',
  title: 'Antigravity CLI',
  pkg: 'antigravity-cli@1.6.6',
  // Its hook runs before every model call.
  hookOnList: true,
  summaryWords: /Write a continuation summary/,
  withoutTrust: {
    skippedBy: 'a rule in its settings allows the NeuroStrata tools',
    cases: { live: ASKS, 'many-claimed': ASKS },
    notTested: [
      'the sessions live and many-claimed, which call NeuroStrata; without a person Antigravity refuses such a call unless a rule in its settings allows it'
    ]
  },
  noHandoff: true,
  bringsNote: true,
  installer: `curl -fsSL https://storage.googleapis.com/antigravity-public/\
antigravity-cli/1.6.6-5246849309868032/linux-x64/cli_linux_x64.tar.gz -o a.tgz
echo "c094bc26f28e5fe1808ad9dc68362cb1e3d3baa02ddbc7431da85aee76a24088\
7556cb34f412810cc953851b32e5cb9667013795d574b1bcfbb637c89f49c96a  a.tgz" |
sha512sum -c && tar xzf a.tgz`,
  look: (p, file) => ({
    tool: 'read_file',
    args: { Path: path.join(p.dir, file) }
  }),
  touch(p) {
    return this.look(p, p.linked)
  },
  memory: (tool, args) => ({
    // It offers the tools of a large server through this one.
    tool: 'call_mcp_tool',
    memoryCall: true,
    args: {
      ServerName: 'neurostrata',
      ToolName: `neurostrata_${tool}`,
      Arguments: args
    }
  }),
  spawn: (p) => ({
    spawns: true,
    tool: 'invoke_subagent',
    args: {
      TypeName: 'research',
      Role: 'File reader',
      Prompt: `Please look at ${p.plain}.`
    }
  }),
  waitChild: { say: 'Waiting for the subagent.' },
  setup() {
    // The key mode of its documentation, with this model as the endpoint.
    writeJson(home('.gemini/antigravity-cli/settings.json'), {
      modelProvider: 'gemini',
      ...(options.skipTrustPrompts && {
        permissions: { allow: ['mcp(neurostrata/*)'] }
      })
    })
    writeJson(home('.gemini/config/mcp_config.json'), {
      mcpServers: { neurostrata: server() }
    })
  },
  async drive(p, model, session) {
    model.note('prompt', 'requested')
    const c = child(
      prefix('antigravity', 'antigravity'),
      [
        ...(session.resume ? ['--continue'] : []),
        ...['--output-format', 'json', '-p', 'Please start.']
      ],
      {
        home: state.HOME,
        cwd: p.dir,
        log: 'antigravity.log',
        env: { GEMINI_API_KEY: 'smoke', GOOGLE_GEMINI_BASE_URL: model.url }
      }
    )
    session.process = c
    c.stdin.end()
    const code = await within(c.done, 3 * MINUTE, 'it did not finish its turn')
    session.id = /"conversation_?id":\s*"([^"]+)"/i.exec(c.tail)?.[1]
    need(code === 0, `it exited ${code}: ${lastLines(c.tail)}`)
  }
}

export const muse = {
  name: 'muse',
  title: 'Muse Code',
  // Its installer takes the newest release. Once it is there, `readVersion`
  // tells which one that was, for run.json and the page.
  pkg: 'muse-code@newest',
  hookOnList: true,
  // Its reminder observer runs beside the conversation.
  helperWords: /You are a reminder observer/,
  startStays: true,
  startRenewed: true,
  withoutTrust: {
    skippedBy:
      '--trust-workspace trusts the project folder, and --approval-mode never asks nobody before a tool runs',
    cases: {
      live: UNKNOWN,
      'many-claimed': UNKNOWN,
      child:
        'it starts subagents only in a trusted folder: --skip-trust-prompts'
    },
    notTested: [
      'the hooks file in the project folder, where NeuroStrata installs it; Muse Code loads it only from a folder a person trusted, so the test copied its hooks to the user settings',
      'the sessions live, many-claimed and child, which call NeuroStrata or start a subagent; without the trust and approval options that is not known to work'
    ]
  },
  noHandoff: true,
  bringsNote: true,
  installer:
    'curl -fsSL https://dev.meta.ai/install.sh | MUSE_NO_MODIFY_PATH=1 bash',
  readVersion() {
    const file = prefix('muse', '.local/bin/.muse-version')
    const version = fs.readFileSync(file, 'utf8').trim()
    need(/^\d+\.\d+\.\d+/.test(version), `${file} says "${version}"`)
    return version
  },
  look: (p, file) => ({
    tool: 'muse.read_file',
    args: { path: file }
  }),
  touch(p) {
    return this.look(p, p.linked)
  },
  memory: (tool, args) => ({
    tool: `mcp__neurostrata.neurostrata_${tool}`,
    args
  }),
  spawn: (p) => ({
    spawns: true,
    tool: 'muse.subagent_spawn',
    args: {
      command_id: 'look',
      role: 'reader',
      objective: `Please look at ${p.plain}.`
    }
  }),
  waitChild: { say: 'Waiting for the subagent.' },
  setup(p) {
    // Hooks in the user's own settings need no trust.
    const installed = installedFile(p, '.muse/hooks.json')
    const { hooks } = JSON.parse(fs.readFileSync(installed, 'utf8'))
    writeJson(home('.config/muse/settings.json'), {
      schema_version: 1,
      mcpServers: { neurostrata: server() },
      ...(!options.skipTrustPrompts && { hooks })
    })
  },
  async drive(p, model, session) {
    const version = this.readVersion()
    need(version === this.version, `it changed itself to ${version}`)
    session.id = session.resume?.id ?? randomUUID()
    model.note('prompt', 'requested')
    const c = child(
      prefix('muse', '.local/bin/muse'),
      [
        ...['exec', '--base-url', `${model.url}/v1`, '--model', 'smoke-model'],
        // Without the first no hook of the project runs.
        ...(options.skipTrustPrompts
          ? ['--trust-workspace', '--approval-mode', 'never']
          : []),
        ...['--session-id', session.id, 'Please start.']
      ],
      {
        home: state.HOME,
        cwd: p.dir,
        log: 'muse.log',
        env: { META_API_KEY: 'smoke', MUSE_NO_AUTO_UPDATE: '1' }
      }
    )
    session.process = c
    c.stdin.end()
    const code = await within(c.done, 3 * MINUTE, 'it did not finish its turn')
    need(code === 0, `it exited ${code}: ${lastLines(c.tail)}`)
  }
}
