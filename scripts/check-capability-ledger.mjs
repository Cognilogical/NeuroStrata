#!/usr/bin/env node
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { spawnSync } from 'node:child_process'
import { fileURLToPath, pathToFileURL } from 'node:url'

const CAPABILITIES_FILE = 'docs/capabilities.json'
const SCHEMA_FILE = 'docs/capabilities.schema.json'
const ALLOWED_MUTATION_DIR = 'tests/capability-mutations/'
const ID_RE = /^[a-z0-9]+(?:-[a-z0-9]+)*$/
const ANCHOR_KINDS = new Set([
  'rust_fn',
  'ts_fn',
  'cli_command',
  'mcp_tool',
  'http_route'
])
const RUNNERS = new Set(['rust-bin', 'node-test'])

function err(file, message, line) {
  const loc = line ? `${file}:${line}` : file
  return `capability-ledger: ${loc}: ${message}`
}

function isObject(v) {
  return v !== null && typeof v === 'object' && !Array.isArray(v)
}

function isNonEmptyString(v) {
  return typeof v === 'string' && v.length > 0
}

function normalizeRepoPath(p, label) {
  if (!isNonEmptyString(p))
    return { ok: false, error: `${label} must be a non-empty string` }
  if (p.includes('\\'))
    return { ok: false, error: `${label} must use forward slashes: ${p}` }
  if (path.isAbsolute(p))
    return { ok: false, error: `${label} must be repository-relative: ${p}` }
  const norm = path.posix.normalize(p)
  if (norm === '..' || norm.startsWith('../') || norm === '.') {
    return { ok: false, error: `${label} must stay within repository: ${p}` }
  }
  return { ok: true, value: norm }
}

function expectKeys(obj, allowed, ctx, errors) {
  for (const k of Object.keys(obj)) {
    if (!allowed.has(k))
      errors.push(err(CAPABILITIES_FILE, `unknown field "${k}" in ${ctx}`))
  }
  for (const k of allowed) {
    if (!(k in obj))
      errors.push(err(CAPABILITIES_FILE, `missing field "${k}" in ${ctx}`))
  }
}

export function parseLedger(text, file = CAPABILITIES_FILE) {
  try {
    return { ok: true, value: JSON.parse(text) }
  } catch (e) {
    return { ok: false, errors: [err(file, `malformed JSON: ${e.message}`)] }
  }
}

function validateAnchorShape(anchor, ctx, errors) {
  if (!isObject(anchor)) {
    errors.push(err(CAPABILITIES_FILE, `${ctx} must be an object`))
    return
  }
  expectKeys(anchor, new Set(['kind', 'file', 'symbol']), ctx, errors)
  if (!ANCHOR_KINDS.has(anchor.kind)) {
    errors.push(
      err(
        CAPABILITIES_FILE,
        `${ctx}.kind must be one of ${[...ANCHOR_KINDS].join(', ')}`
      )
    )
  }
  const f = normalizeRepoPath(anchor.file, `${ctx}.file`)
  if (!f.ok) errors.push(err(CAPABILITIES_FILE, f.error))
  if (!isNonEmptyString(anchor.symbol)) {
    errors.push(
      err(CAPABILITIES_FILE, `${ctx}.symbol must be a non-empty string`)
    )
  }
}

function validateAnchorArray(value, ctx, errors, minItems = 1) {
  if (!Array.isArray(value)) {
    errors.push(err(CAPABILITIES_FILE, `${ctx} must be an array`))
    return
  }
  if (value.length < minItems) {
    errors.push(
      err(CAPABILITIES_FILE, `${ctx} must have at least ${minItems} item(s)`)
    )
  }
  value.forEach((v, i) => validateAnchorShape(v, `${ctx}[${i}]`, errors))
}

export function validateLedger(ledger) {
  const errors = []
  if (!isObject(ledger)) {
    return {
      ok: false,
      errors: [err(CAPABILITIES_FILE, 'ledger must be a JSON object')]
    }
  }
  expectKeys(
    ledger,
    new Set(['schema_version', 'capabilities']),
    'ledger',
    errors
  )
  if (ledger.schema_version !== 1) {
    errors.push(err(CAPABILITIES_FILE, 'schema_version must be 1'))
  }
  if (!Array.isArray(ledger.capabilities)) {
    errors.push(err(CAPABILITIES_FILE, 'capabilities must be an array'))
    return { ok: errors.length === 0, errors, value: ledger }
  }
  const seen = new Set()
  ledger.capabilities.forEach((cap, idx) => {
    const ctx = `capabilities[${idx}]`
    if (!isObject(cap)) {
      errors.push(err(CAPABILITIES_FILE, `${ctx} must be an object`))
      return
    }
    expectKeys(
      cap,
      new Set([
        'id',
        'claim',
        'entrypoints',
        'write_path',
        'read_path',
        'witness',
        'persistence',
        'mutation',
        'docs'
      ]),
      ctx,
      errors
    )
    if (!isNonEmptyString(cap.id) || !ID_RE.test(cap.id)) {
      errors.push(
        err(CAPABILITIES_FILE, `${ctx}.id must be lowercase kebab-case`)
      )
    } else if (seen.has(cap.id)) {
      errors.push(err(CAPABILITIES_FILE, `duplicate capability id: ${cap.id}`))
    } else {
      seen.add(cap.id)
    }
    if (!isNonEmptyString(cap.claim))
      errors.push(
        err(CAPABILITIES_FILE, `${ctx}.claim must be a non-empty string`)
      )
    validateAnchorArray(cap.entrypoints, `${ctx}.entrypoints`, errors, 1)
    validateAnchorArray(cap.write_path, `${ctx}.write_path`, errors, 1)
    validateAnchorArray(cap.read_path, `${ctx}.read_path`, errors, 1)

    if (!isObject(cap.witness)) {
      errors.push(err(CAPABILITIES_FILE, `${ctx}.witness must be an object`))
    } else {
      expectKeys(
        cap.witness,
        new Set(['runner', 'target', 'test']),
        `${ctx}.witness`,
        errors
      )
      if (!RUNNERS.has(cap.witness.runner))
        errors.push(
          err(
            CAPABILITIES_FILE,
            `${ctx}.witness.runner must be rust-bin or node-test`
          )
        )
      if (!isNonEmptyString(cap.witness.target))
        errors.push(
          err(
            CAPABILITIES_FILE,
            `${ctx}.witness.target must be a non-empty string`
          )
        )
      if (!isNonEmptyString(cap.witness.test))
        errors.push(
          err(
            CAPABILITIES_FILE,
            `${ctx}.witness.test must be a non-empty string`
          )
        )
    }

    if (cap.persistence === null) {
      // ok
    } else if (!isObject(cap.persistence)) {
      errors.push(
        err(CAPABILITIES_FILE, `${ctx}.persistence must be object or null`)
      )
    } else {
      expectKeys(
        cap.persistence,
        new Set(['probe_test', 'reopen']),
        `${ctx}.persistence`,
        errors
      )
      if (!isNonEmptyString(cap.persistence.probe_test))
        errors.push(
          err(
            CAPABILITIES_FILE,
            `${ctx}.persistence.probe_test must be a non-empty string`
          )
        )
      if (cap.persistence.reopen !== true)
        errors.push(
          err(CAPABILITIES_FILE, `${ctx}.persistence.reopen must be true`)
        )
    }

    if (!isObject(cap.mutation)) {
      errors.push(err(CAPABILITIES_FILE, `${ctx}.mutation must be an object`))
    } else {
      expectKeys(
        cap.mutation,
        new Set(['patch', 'expected_failure']),
        `${ctx}.mutation`,
        errors
      )
      const p = normalizeRepoPath(cap.mutation.patch, `${ctx}.mutation.patch`)
      if (!p.ok) errors.push(err(CAPABILITIES_FILE, p.error))
      else if (!p.value.startsWith(ALLOWED_MUTATION_DIR)) {
        errors.push(
          err(
            CAPABILITIES_FILE,
            `${ctx}.mutation.patch must be under ${ALLOWED_MUTATION_DIR}`
          )
        )
      }
      if (!isNonEmptyString(cap.mutation.expected_failure))
        errors.push(
          err(
            CAPABILITIES_FILE,
            `${ctx}.mutation.expected_failure must be a non-empty string`
          )
        )
    }

    if (!Array.isArray(cap.docs)) {
      errors.push(err(CAPABILITIES_FILE, `${ctx}.docs must be an array`))
    } else {
      cap.docs.forEach((d, i) => {
        const p = normalizeRepoPath(d, `${ctx}.docs[${i}]`)
        if (!p.ok) errors.push(err(CAPABILITIES_FILE, p.error))
      })
    }
  })
  return { ok: errors.length === 0, errors, value: ledger }
}
function readText(file) {
  return fs.readFileSync(file, 'utf8')
}

function existsRepoFile(root, rel) {
  const norm = normalizeRepoPath(rel, 'path')
  if (!norm.ok) return { ok: false, error: norm.error }
  const abs = path.join(root, norm.value)
  return { ok: fs.existsSync(abs), abs, rel: norm.value }
}

function lstatOrNull(abs) {
  try {
    return { ok: true, stat: fs.lstatSync(abs) }
  } catch (e) {
    if (e && e.code === 'ENOENT') return { ok: true, stat: null }
    return { ok: false, error: e }
  }
}

function findSymlinkInRepoPath(root, rel) {
  const parts = rel.split('/')
  let cur = root
  for (let i = 0; i < parts.length; i++) {
    cur = path.join(cur, parts[i])
    const res = lstatOrNull(cur)
    if (!res.ok) {
      return {
        error: res.error,
        rel: parts.slice(0, i + 1).join('/')
      }
    }
    if (!res.stat) return null
    if (res.stat.isSymbolicLink()) {
      return {
        symlink: true,
        rel: parts.slice(0, i + 1).join('/')
      }
    }
  }
  return null
}

function collectRsFiles(dir, ctx, errors, out = []) {
  const top = lstatOrNull(dir)
  if (!top.ok) {
    errors.push(
      err(
        CAPABILITIES_FILE,
        `${ctx}: cannot inspect module directory ${dir}: ${top.error.message}`
      )
    )
    return out
  }
  if (!top.stat) return out
  if (top.stat.isSymbolicLink()) {
    errors.push(
      err(
        CAPABILITIES_FILE,
        `${ctx}: module directory is a symlink and will not be followed: ${dir}`
      )
    )
    return out
  }
  if (!top.stat.isDirectory()) {
    errors.push(
      err(CAPABILITIES_FILE, `${ctx}: module path is not a directory: ${dir}`)
    )
    return out
  }
  let names
  try {
    names = fs.readdirSync(dir)
  } catch (e) {
    errors.push(
      err(
        CAPABILITIES_FILE,
        `${ctx}: module directory ${dir} is unreadable: ${e.message}`
      )
    )
    return out
  }
  names.sort()
  for (const name of names) {
    const p = path.join(dir, name)
    const meta = lstatOrNull(p)
    if (!meta.ok) {
      errors.push(
        err(
          CAPABILITIES_FILE,
          `${ctx}: cannot inspect module entry ${p}: ${meta.error.message}`
        )
      )
      continue
    }
    if (!meta.stat) continue
    if (meta.stat.isSymbolicLink()) {
      errors.push(
        err(
          CAPABILITIES_FILE,
          `${ctx}: module directory contains a symlink and will not follow it: ${p}`
        )
      )
      continue
    }
    if (meta.stat.isDirectory()) collectRsFiles(p, ctx, errors, out)
    else if (meta.stat.isFile() && name.endsWith('.rs')) out.push(p)
  }
  return out
}

function isIdentStartCode(code) {
  return (
    (code >= 65 && code <= 90) || (code >= 97 && code <= 122) || code === 95
  )
}

function isIdentContinueCode(code) {
  return isIdentStartCode(code) || (code >= 48 && code <= 57)
}

function rustRawStringEnd(text, start) {
  let i = start
  if (text[i] === 'b' || text[i] === 'c') {
    if (text[i + 1] !== 'r') return -1
    i += 1
  }
  if (text[i] !== 'r') return -1
  i += 1
  let hashes = 0
  while (text[i] === '#') {
    hashes += 1
    i += 1
  }
  if (text[i] !== '"') return -1
  i += 1
  while (i < text.length) {
    if (text[i] === '"') {
      let j = i + 1
      let seen = 0
      while (seen < hashes && text[j] === '#') {
        j += 1
        seen += 1
      }
      if (seen === hashes) return j
    }
    i += 1
  }
  return text.length
}

function rustNormalStringEnd(text, quote) {
  let i = quote + 1
  while (i < text.length) {
    if (text[i] === '\\') {
      i += 2
      continue
    }
    if (text[i] === '"') return i + 1
    i += 1
  }
  return text.length
}

function rustCharLiteralEnd(text, quote) {
  if (text[quote + 1] === '\\') {
    const escape = quote + 2
    if (text[escape] === 'u' && text[escape + 1] === '{') {
      const close = text.indexOf('}', escape + 2)
      if (close === -1) return -1
      return text[close + 1] === "'" ? close + 2 : -1
    }
    if (text[escape] === 'x') {
      return text[escape + 3] === "'" ? escape + 4 : -1
    }
    return text[escape + 1] === "'" ? escape + 2 : -1
  }
  const cp = text.codePointAt(quote + 1)
  if (cp === undefined) return -1
  const width = cp > 0xffff ? 2 : 1
  return text[quote + 1 + width] === "'" ? quote + 2 + width : -1
}

function rustDeclarationTokens(text) {
  const tokens = []
  let i = 0
  const n = text.length
  while (i < n) {
    const ch = text[i]
    if (/\s/.test(ch)) {
      i += 1
      continue
    }
    if (ch === '/' && text[i + 1] === '/') {
      i += 2
      while (i < n && text[i] !== '\n') i += 1
      continue
    }
    if (ch === '/' && text[i + 1] === '*') {
      let depth = 1
      i += 2
      while (i < n && depth > 0) {
        if (text[i] === '/' && text[i + 1] === '*') {
          depth += 1
          i += 2
        } else if (text[i] === '*' && text[i + 1] === '/') {
          depth -= 1
          i += 2
        } else {
          i += 1
        }
      }
      continue
    }
    const rawEnd = rustRawStringEnd(text, i)
    if (rawEnd !== -1) {
      i = rawEnd
      continue
    }
    if (ch === '"') {
      i = rustNormalStringEnd(text, i)
      continue
    }
    if ((ch === 'b' || ch === 'c') && text[i + 1] === '"') {
      i = rustNormalStringEnd(text, i + 1)
      continue
    }
    if (ch === "'") {
      const charEnd = rustCharLiteralEnd(text, i)
      if (charEnd !== -1) {
        i = charEnd
        continue
      }
      const nextCode = text.charCodeAt(i + 1)
      if (isIdentStartCode(nextCode)) {
        i += 1
        while (isIdentContinueCode(text.charCodeAt(i))) i += 1
        continue
      }
      tokens.push({ kind: 'punct', text: "'" })
      i += 1
      continue
    }
    if ((ch === 'b' || ch === 'c') && text[i + 1] === "'") {
      const charEnd = rustCharLiteralEnd(text, i + 1)
      if (charEnd !== -1) {
        i = charEnd
        continue
      }
    }
    if (
      ch === 'r' &&
      text[i + 1] === '#' &&
      isIdentStartCode(text.charCodeAt(i + 2))
    ) {
      let j = i + 3
      while (isIdentContinueCode(text.charCodeAt(j))) j += 1
      tokens.push({ kind: 'ident', text: text.slice(i, j) })
      i = j
      continue
    }
    const code = text.charCodeAt(i)
    if (isIdentStartCode(code)) {
      let j = i + 1
      while (isIdentContinueCode(text.charCodeAt(j))) j += 1
      tokens.push({ kind: 'ident', text: text.slice(i, j) })
      i = j
      continue
    }
    if (code >= 48 && code <= 57) {
      let j = i + 1
      while (j < n && /[0-9A-Za-z_.]/.test(text[j])) j += 1
      i = j
      continue
    }
    tokens.push({ kind: 'punct', text: ch })
    i += 1
  }
  return tokens
}

function rustDelimiterMatches(tokens) {
  const pairs = { '(': ')', '[': ']', '{': '}' }
  const stack = []
  const matches = new Map()
  for (let i = 0; i < tokens.length; i += 1) {
    const tok = tokens[i]
    if (tok.kind !== 'punct') continue
    if (pairs[tok.text]) {
      stack.push(i)
    } else if (tok.text === ')' || tok.text === ']' || tok.text === '}') {
      const open = stack.pop()
      if (open !== undefined && pairs[tokens[open].text] === tok.text) {
        matches.set(open, i)
        matches.set(i, open)
      }
    }
  }
  return matches
}

function hasRustFnDeclaration(text, symbol) {
  const tokens = rustDeclarationTokens(text)
  const matches = rustDelimiterMatches(tokens)
  const afterGroup = (openIndex) => {
    const close = matches.get(openIndex)
    return close === undefined ? tokens.length : close + 1
  }
  const isGroupOpen = (tok) =>
    tok &&
    tok.kind === 'punct' &&
    (tok.text === '(' || tok.text === '[' || tok.text === '{')
  let prev2 = null
  let prev1 = null
  let i = 0
  while (i < tokens.length) {
    const tok = tokens[i]
    if (tok.kind === 'punct' && tok.text === '#') {
      let j = i + 1
      if (tokens[j] && tokens[j].kind === 'punct' && tokens[j].text === '!') {
        j += 1
      }
      if (isGroupOpen(tokens[j]) && tokens[j].text === '[') {
        i = afterGroup(j)
        prev2 = null
        prev1 = null
        continue
      }
    }
    if (
      tok.kind === 'ident' &&
      (tok.text === 'macro_rules' || tok.text === 'r#macro_rules') &&
      tokens[i + 1] &&
      tokens[i + 1].kind === 'punct' &&
      tokens[i + 1].text === '!'
    ) {
      let j = i + 2
      if (tokens[j] && tokens[j].kind === 'ident') j += 1
      if (isGroupOpen(tokens[j])) i = afterGroup(j)
      else i = j
      prev2 = null
      prev1 = null
      continue
    }
    if (
      tok.kind === 'punct' &&
      tok.text === '!' &&
      isGroupOpen(tokens[i + 1])
    ) {
      i = afterGroup(i + 1)
      prev2 = null
      prev1 = null
      continue
    }
    if (
      tok.kind === 'punct' &&
      (tok.text === '(' || tok.text === '<') &&
      prev2 &&
      prev2.kind === 'ident' &&
      prev2.text === 'fn' &&
      prev1 &&
      prev1.kind === 'ident' &&
      (prev1.text === symbol || prev1.text === `r#${symbol}`)
    ) {
      return true
    }
    prev2 = prev1
    prev1 = tok
    i += 1
  }
  return false
}

function hasRustFnSymbol(candidates, symbol, ctx, errors) {
  for (const abs of candidates) {
    const meta = lstatOrNull(abs)
    if (!meta.ok) {
      errors.push(
        err(
          CAPABILITIES_FILE,
          `${ctx}: cannot inspect file ${abs}: ${meta.error.message}`
        )
      )
      continue
    }
    if (!meta.stat) continue
    if (meta.stat.isSymbolicLink()) {
      errors.push(
        err(
          CAPABILITIES_FILE,
          `${ctx}: candidate file is a symlink and will not be followed: ${abs}`
        )
      )
      continue
    }
    if (!meta.stat.isFile()) continue
    let text
    try {
      text = readText(abs)
    } catch (e) {
      errors.push(
        err(CAPABILITIES_FILE, `${ctx}: cannot read file ${abs}: ${e.message}`)
      )
      continue
    }
    if (hasRustFnDeclaration(text, symbol)) return true
  }
  return false
}

export function validateAnchor(anchor, root, ctx) {
  const errors = []
  if (!isObject(anchor))
    return [err(CAPABILITIES_FILE, `${ctx} must be an object`)]
  const file = anchor.file
  const symbol = anchor.symbol
  const kind = anchor.kind
  const normalized = normalizeRepoPath(file, `${ctx}.file`)
  if (!normalized.ok) {
    errors.push(
      err(CAPABILITIES_FILE, `${ctx}.file missing or invalid: ${file}`)
    )
    return errors
  }
  const abs = path.join(root, normalized.value)
  const symlinkCheck = findSymlinkInRepoPath(root, normalized.value)
  if (symlinkCheck && symlinkCheck.error) {
    errors.push(
      err(
        CAPABILITIES_FILE,
        `${ctx}.file cannot be inspected (${symlinkCheck.rel}): ${symlinkCheck.error.message}`
      )
    )
    return errors
  }
  if (symlinkCheck && symlinkCheck.symlink) {
    errors.push(
      err(
        CAPABILITIES_FILE,
        `${ctx}.file path contains a symlink and will not be followed: ${symlinkCheck.rel}`
      )
    )
    return errors
  }
  const absStat = lstatOrNull(abs)
  if (!absStat.ok) {
    errors.push(
      err(
        CAPABILITIES_FILE,
        `${ctx}.file cannot be inspected: ${file}: ${absStat.error.message}`
      )
    )
    return errors
  }
  const stat = absStat.stat
  if (stat && stat.isSymbolicLink()) {
    errors.push(
      err(
        CAPABILITIES_FILE,
        `${ctx}.file is a symlink and will not be followed: ${file}`
      )
    )
    return errors
  }
  if (kind === 'rust_fn') {
    if (stat && !stat.isDirectory() && !stat.isFile()) {
      errors.push(
        err(CAPABILITIES_FILE, `${ctx}.file is not a regular file: ${file}`)
      )
      return errors
    }
    const candidates = []
    if (stat && stat.isFile()) {
      candidates.push(abs)
    } else {
      if (stat && stat.isDirectory()) {
        collectRsFiles(abs, `${ctx}.file`, errors, candidates)
        if (errors.length > 0) return errors
      }
      const extensionless = path.posix.extname(normalized.value) === ''
      if (extensionless) {
        const sibling = `${abs}.rs`
        const siblingStat = lstatOrNull(sibling)
        if (!siblingStat.ok) {
          errors.push(
            err(
              CAPABILITIES_FILE,
              `${ctx}.file sibling cannot be inspected (${file}.rs): ${siblingStat.error.message}`
            )
          )
          return errors
        }
        if (siblingStat.stat) {
          if (siblingStat.stat.isSymbolicLink()) {
            errors.push(
              err(
                CAPABILITIES_FILE,
                `${ctx}.file sibling is a symlink and will not be followed: ${file}.rs`
              )
            )
            return errors
          }
          if (!siblingStat.stat.isFile()) {
            errors.push(
              err(
                CAPABILITIES_FILE,
                `${ctx}.file sibling is not a regular file: ${file}.rs`
              )
            )
            return errors
          }
          candidates.push(sibling)
        }
      }
      if (!stat && candidates.length === 0) {
        errors.push(err(CAPABILITIES_FILE, `${ctx}.file not found: ${file}`))
        return errors
      }
    }
    const before = errors.length
    const found = hasRustFnSymbol(candidates, symbol, `${ctx}.file`, errors)
    if (errors.length > before) return errors
    if (!found)
      errors.push(err(CAPABILITIES_FILE, `${ctx}.symbol not found: ${symbol}`))
    return errors
  }
  if (!stat) {
    errors.push(err(CAPABILITIES_FILE, `${ctx}.file not found: ${file}`))
    return errors
  }
  if (!stat.isFile()) {
    errors.push(
      err(CAPABILITIES_FILE, `${ctx}.file is not a regular file: ${file}`)
    )
    return errors
  }
  let content
  try {
    content = readText(abs)
  } catch (e) {
    errors.push(
      err(CAPABILITIES_FILE, `${ctx}.file is unreadable: ${file}: ${e.message}`)
    )
    return errors
  }
  if (kind === 'ts_fn') {
    const re = new RegExp(
      `(^|\\n)\\s*(export\\s+)?(async\\s+)?function\\s+${escapeRegExp(symbol)}\\b|(^|\\n)\\s*(export\\s+)?const\\s+${escapeRegExp(symbol)}\\b`,
      'm'
    )
    if (!re.test(content))
      errors.push(err(CAPABILITIES_FILE, `${ctx}.symbol not found: ${symbol}`))
  } else if (kind === 'cli_command') {
    const mainFile = path.join(root, 'src/main.rs')
    const hay = fs.existsSync(mainFile) ? readText(mainFile) : content
    if (!hay.includes(`"${symbol}"`) && !hay.includes(`'${symbol}'`)) {
      errors.push(err(CAPABILITIES_FILE, `${ctx}.symbol not found: ${symbol}`))
    }
  } else if (kind === 'mcp_tool' || kind === 'http_route') {
    const candidates = [path.join(root, 'src/server.rs')]
    let found = false
    for (const c of candidates) {
      if (fs.existsSync(c) && readText(c).includes(`"${symbol}"`)) {
        found = true
        break
      }
    }
    if (!found) {
      // fallback search under src/
      const src = path.join(root, 'src')
      if (fs.existsSync(src)) found = searchDirForString(src, `"${symbol}"`)
    }
    if (!found)
      errors.push(err(CAPABILITIES_FILE, `${ctx}.symbol not found: ${symbol}`))
  }
  return errors
}

function escapeRegExp(s) {
  return s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}

function searchDirForString(dir, needle) {
  for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, ent.name)
    if (ent.isDirectory()) {
      if (searchDirForString(p, needle)) return true
    } else if (ent.isFile()) {
      try {
        if (readText(p).includes(needle)) return true
      } catch {
        /* ignore */
      }
    }
  }
  return false
}

function unquoteGitPath(raw) {
  if (!(raw.startsWith('"') && raw.endsWith('"'))) return raw
  const body = raw.slice(1, -1)
  return body.replace(/\\([0-7]{3}|.)/g, (_, e) => {
    if (/^[0-7]{3}$/.test(e)) return String.fromCharCode(parseInt(e, 8))
    if (e === 'n') return '\n'
    if (e === 't') return '\t'
    if (e === 'r') return '\r'
    return e
  })
}

function splitGitHeaderTokens(rest) {
  const tokens = []
  let i = 0
  while (i < rest.length) {
    while (rest[i] === ' ') i += 1
    if (i >= rest.length) break
    if (rest[i] === '"') {
      let j = i + 1
      while (j < rest.length) {
        if (rest[j] === '\\') j += 2
        else if (rest[j] === '"') break
        else j += 1
      }
      tokens.push(rest.slice(i, Math.min(j + 1, rest.length)))
      i = j + 1
    } else {
      let j = rest.indexOf(' ', i)
      if (j === -1) j = rest.length
      tokens.push(rest.slice(i, j))
      i = j
    }
  }
  return tokens
}

function patchTouchedPaths(text) {
  const paths = []
  let inHunk = false
  for (const line of text.split('\n')) {
    if (line.startsWith('diff --git ')) {
      inHunk = false
      paths.push(...splitGitHeaderTokens(line.slice('diff --git '.length)))
    } else if (line.startsWith('@@')) {
      inHunk = true
    } else if (
      !inHunk &&
      (line.startsWith('+++ ') || line.startsWith('--- '))
    ) {
      let raw = line.slice(4)
      const tab = raw.indexOf('\t')
      if (tab !== -1) raw = raw.slice(0, tab)
      paths.push(raw.trim())
    }
  }
  return [...new Set(paths)]
}

function checkTouchedPath(raw, patchPath, errors) {
  const unquoted = unquoteGitPath(raw)
  if (!unquoted || unquoted === '/dev/null') return
  let p = unquoted
  if (p.startsWith('a/') || p.startsWith('b/')) p = p.slice(2)
  if (p === '') {
    errors.push(err(patchPath, 'mutation patch has an empty file path'))
    return
  }
  if (
    p.startsWith('/') ||
    path.posix.isAbsolute(p) ||
    /^[A-Za-z]:[\\/]/.test(p)
  ) {
    errors.push(err(patchPath, `mutation patch has an absolute path: ${p}`))
    return
  }
  if (p.includes('\\')) {
    errors.push(
      err(patchPath, `mutation patch path must use forward slashes: ${p}`)
    )
    return
  }
  if (p.split('/').includes('..')) {
    errors.push(err(patchPath, `mutation patch path escapes repository: ${p}`))
    return
  }
  const norm = path.posix.normalize(p)
  if (norm === '.' || norm === '..' || norm.startsWith('../')) {
    errors.push(err(patchPath, `mutation patch path escapes repository: ${p}`))
    return
  }
  if (norm === 'docs/capabilities.json') {
    errors.push(
      err(
        patchPath,
        `mutation patch must not touch the capability ledger: ${norm}`
      )
    )
  } else if (norm.startsWith('docs/') || norm.startsWith('.github/')) {
    errors.push(err(patchPath, `mutation patch must not touch ${norm}`))
  } else if (norm.startsWith('tests/')) {
    errors.push(err(patchPath, `mutation patch must not touch tests: ${norm}`))
  }
}

export function validateMutationPatchText(text, patchPath) {
  const errors = []
  if (!patchPath.startsWith(ALLOWED_MUTATION_DIR)) {
    errors.push(
      err(patchPath, `mutation patch must be under ${ALLOWED_MUTATION_DIR}`)
    )
  }
  const touched = patchTouchedPaths(text)
  if (touched.length === 0) {
    errors.push(err(patchPath, 'mutation patch touches no files'))
  }
  for (const raw of touched) checkTouchedPath(raw, patchPath, errors)
  return errors
}

function git(args, cwd) {
  return spawnSync('git', args, { cwd, encoding: 'utf8' })
}

function gitOutput(args, cwd) {
  const r = git(args, cwd)
  if (r.status !== 0)
    return { ok: false, error: (r.stderr || r.stdout || '').trim(), r }
  return { ok: true, out: r.stdout }
}

export function resolveBase(root, baseArg) {
  if (baseArg) return baseArg
  const up = git(
    ['rev-parse', '--abbrev-ref', '--symbolic-full-name', '@{upstream}'],
    root
  )
  if (up.status === 0 && up.stdout.trim()) return up.stdout.trim()
  for (const branch of ['main', 'master', 'develop']) {
    const ref = `origin/${branch}`
    if (git(['rev-parse', '--verify', ref], root).status === 0) return ref
  }
  const prev = git(['rev-parse', '--verify', 'HEAD^'], root)
  if (prev.status === 0) return 'HEAD^'
  return 'HEAD'
}
export function parseReleaseNoteDiff(diffText) {
  const items = []
  let file = null
  let newLine = 0
  for (const raw of diffText.split('\n')) {
    if (raw.startsWith('+++ b/')) {
      file = raw.slice(6)
      continue
    }
    if (raw.startsWith('@@')) {
      const m = raw.match(/\+([0-9]+)(?:,([0-9]+))?/)
      newLine = m ? parseInt(m[1], 10) : 0
      continue
    }
    if (!file) continue
    if (raw.startsWith('+') && !raw.startsWith('+++')) {
      const text = raw.slice(1)
      if (/^\s*[-*]\s+/.test(text)) {
        items.push({ file, line: newLine, text })
      }
      newLine += 1
    } else if (raw.startsWith('-') && !raw.startsWith('---')) {
      // removed line, no new-line increment
    } else if (raw.startsWith(' ')) {
      newLine += 1
    } else if (raw.startsWith('\\')) {
      // no newline marker
    }
  }
  return items
}

export function validateReleaseNoteCitations(items, knownIds) {
  const errors = []
  const citRe = /\[capability:([^\]]+)\]/g
  for (const item of items) {
    const citations = [...item.text.matchAll(citRe)].map((m) => m[1])
    if (citations.length === 0) {
      errors.push(
        err(
          item.file,
          'changed release-note bullet missing [capability:<id>] citation',
          item.line
        )
      )
      continue
    }
    for (const id of citations) {
      if (!ID_RE.test(id)) {
        errors.push(
          err(item.file, `malformed capability citation: ${id}`, item.line)
        )
      } else if (!knownIds.has(id)) {
        errors.push(err(item.file, `unknown capability ID: ${id}`, item.line))
      }
    }
  }
  return errors
}

function collectAnchorErrors(ledger, root) {
  const errors = []
  for (let i = 0; i < ledger.capabilities.length; i++) {
    const cap = ledger.capabilities[i]
    const ctx = `capabilities[${i}]`
    for (const [name, arr] of [
      ['entrypoints', cap.entrypoints],
      ['write_path', cap.write_path],
      ['read_path', cap.read_path]
    ]) {
      if (!Array.isArray(arr)) continue
      arr.forEach((a, j) =>
        errors.push(...validateAnchor(a, root, `${ctx}.${name}[${j}]`))
      )
    }
  }
  return errors
}

function collectWitnessErrors(ledger, root) {
  const errors = []
  for (let i = 0; i < ledger.capabilities.length; i++) {
    const cap = ledger.capabilities[i]
    const ctx = `capabilities[${i}].witness`
    const w = cap.witness
    if (!isObject(w)) continue
    if (w.runner === 'rust-bin') {
      // ensure target is plausible: neurostrata-mcp or exists in Cargo manifests when manifests exist
      if (w.target !== 'neurostrata-mcp') {
        const hasCargo = fs.existsSync(path.join(root, 'Cargo.toml'))
        if (hasCargo) {
          const found = searchDirForString(root, `name = "${w.target}"`)
          if (!found)
            errors.push(
              err(CAPABILITIES_FILE, `${ctx}.target not found: ${w.target}`)
            )
        }
      }
      // test name must appear in src/ or tests/
      const leaf = w.test.includes('::') ? w.test.split('::').pop() : w.test
      let found = false
      for (const dir of ['src', 'tests']) {
        const abs = path.join(root, dir)
        if (fs.existsSync(abs) && searchDirForString(abs, `fn ${leaf}(`)) {
          found = true
          break
        }
        if (fs.existsSync(abs) && searchDirForString(abs, w.test)) {
          found = true
          break
        }
      }
      if (!found)
        errors.push(err(CAPABILITIES_FILE, `${ctx}.test not found: ${w.test}`))
    } else if (w.runner === 'node-test') {
      const t = existsRepoFile(root, w.target)
      if (!t.ok || !fs.existsSync(t.abs))
        errors.push(
          err(CAPABILITIES_FILE, `${ctx}.target not found: ${w.target}`)
        )
    }
  }
  return errors
}

function collectDocErrors(ledger, root) {
  const errors = []
  for (let i = 0; i < ledger.capabilities.length; i++) {
    const cap = ledger.capabilities[i]
    if (!Array.isArray(cap.docs)) continue
    cap.docs.forEach((d, j) => {
      const p = existsRepoFile(root, d)
      if (!p.ok || !fs.existsSync(p.abs))
        errors.push(
          err(
            CAPABILITIES_FILE,
            `capabilities[${i}].docs[${j}] not found: ${d}`
          )
        )
    })
  }
  return errors
}

function collectMutationErrors(ledger, root) {
  const errors = []
  for (let i = 0; i < ledger.capabilities.length; i++) {
    const cap = ledger.capabilities[i]
    const m = cap.mutation
    if (!isObject(m) || !isNonEmptyString(m.patch)) continue
    const norm = normalizeRepoPath(m.patch, 'mutation.patch')
    if (!norm.ok) continue
    const abs = path.join(root, norm.value)
    if (!fs.existsSync(abs)) {
      errors.push(
        err(
          CAPABILITIES_FILE,
          `capabilities[${i}].mutation.patch not found: ${m.patch}`
        )
      )
      continue
    }
    const text = readText(abs)
    errors.push(...validateMutationPatchText(text, norm.value))
    // Check apply-ability in a disposable detached worktree so validation works
    // against HEAD rather than a potentially dirty working tree.
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'cap-patch-'))
    try {
      const wt = git(
        ['worktree', 'add', '--detach', '--quiet', tmp, 'HEAD'],
        root
      )
      if (wt.status !== 0) {
        errors.push(
          err(
            norm.value,
            `could not create temp worktree for git apply --check: ${(wt.stderr || '').trim()}`
          )
        )
      } else {
        const chk = git(['apply', '--check', abs], tmp)
        if (chk.status !== 0) {
          errors.push(
            err(
              norm.value,
              `git apply --check failed (does not apply): ${(chk.stderr || '').trim()}`
            )
          )
        }
        git(['worktree', 'remove', '--force', tmp], root)
      }
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true })
    }
  }
  return errors
}
function loadLedger(root) {
  const file = path.join(root, CAPABILITIES_FILE)
  if (!fs.existsSync(file))
    return { ok: false, errors: [err(CAPABILITIES_FILE, 'file not found')] }
  const parsed = parseLedger(readText(file), CAPABILITIES_FILE)
  if (!parsed.ok) return parsed
  const v = validateLedger(parsed.value)
  return v
}

function validateReleaseNotes(root, base, head, knownIds) {
  const errors = []
  const diff = gitOutput(
    [
      'diff',
      '--unified=0',
      base,
      head,
      '--',
      'CHANGELOG.md',
      'docs/releases/changelog/*.md'
    ],
    root
  )
  if (!diff.ok) {
    // if base missing etc, treat as error
    errors.push(
      err('release-notes', `could not diff ${base}..${head}: ${diff.error}`)
    )
    return { errors, governed: 0 }
  }
  const items = parseReleaseNoteDiff(diff.out)
  errors.push(...validateReleaseNoteCitations(items, knownIds))
  return { errors, governed: items.length }
}

function witnessKey(runner, target, testName) {
  return JSON.stringify([runner, target, testName])
}

function witnessCommand(capability, testName = capability.witness.test) {
  const w = capability.witness
  if (w.runner === 'rust-bin') {
    return {
      cmd: 'cargo',
      args: [
        'test',
        '--bin',
        w.target,
        testName,
        '--',
        '--exact',
        '--test-threads=1'
      ]
    }
  }
  if (w.runner === 'node-test') {
    return {
      cmd: 'npm',
      args: [
        '--prefix',
        w.target,
        'test',
        '--',
        '--test-name-pattern',
        testName
      ]
    }
  }
  throw new Error(`unknown witness runner: ${w.runner}`)
}

function runWitness(root, capability, kind, testName) {
  let command
  try {
    command = witnessCommand(capability, testName)
  } catch (e) {
    console.error(err(CAPABILITIES_FILE, e.message))
    process.exit(1)
  }
  const { cmd, args } = command
  console.error(
    `capability-ledger: witness capability=${capability.id} kind=${kind} test=${testName}`
  )
  const r = spawnSync(cmd, args, { cwd: root, encoding: 'utf8' })
  const out = (r.stdout || '') + (r.stderr || '')
  if (r.error) {
    console.error(
      err(
        CAPABILITIES_FILE,
        `capability ${capability.id} test ${testName} failed to start: ${r.error.message}`
      )
    )
    if (out) console.error(out)
    process.exit(1)
  }
  if (r.status !== 0) {
    console.error(
      err(
        CAPABILITIES_FILE,
        `capability ${capability.id} test ${testName} failed (exit ${r.status})`
      )
    )
    if (out) console.error(out)
    process.exit(1)
  }
  if (out) process.stderr.write(out)
}

function cmdWitness(args) {
  const root = path.resolve(getArg(args, '--root', '.'))
  const ledgerRes = loadLedger(root)
  if (!ledgerRes.ok) {
    for (const e of ledgerRes.errors) console.error(e)
    process.exit(1)
  }
  // full validation first (fail closed)
  const head = getArg(args, '--head', 'HEAD')
  const baseArg = getArg(args, '--base', null)
  const base = resolveBase(root, baseArg)
  const allErrors = []
  const ledger = ledgerRes.value
  allErrors.push(...collectAnchorErrors(ledger, root))
  allErrors.push(...collectWitnessErrors(ledger, root))
  allErrors.push(...collectDocErrors(ledger, root))
  allErrors.push(...collectMutationErrors(ledger, root))
  const knownIds = new Set((ledger.capabilities || []).map((c) => c.id))
  const rn = validateReleaseNotes(root, base, head, knownIds)
  allErrors.push(...rn.errors)
  if (allErrors.length > 0) {
    for (const e of allErrors) console.error(e)
    process.exit(1)
  }

  const seen = new Set()
  for (const cap of ledger.capabilities) {
    const w = cap.witness
    const k = witnessKey(w.runner, w.target, w.test)
    if (!seen.has(k)) {
      seen.add(k)
      runWitness(root, cap, 'witness', w.test)
    }
    if (cap.persistence && cap.persistence.probe_test) {
      const pk = witnessKey(w.runner, w.target, cap.persistence.probe_test)
      if (!seen.has(pk)) {
        seen.add(pk)
        runWitness(root, cap, 'persistence', cap.persistence.probe_test)
      }
    }
  }
  console.log(`capability-ledger: witness ok (${seen.size} run(s))`)
}

function mutateCapability(root, capability) {
  const errors = []
  const m = capability.mutation
  const norm = normalizeRepoPath(m.patch, 'mutation.patch')
  if (!norm.ok) {
    errors.push(
      err(CAPABILITIES_FILE, `capability ${capability.id}: ${norm.error}`)
    )
    return errors
  }
  if (!norm.value.startsWith(ALLOWED_MUTATION_DIR)) {
    errors.push(
      err(
        CAPABILITIES_FILE,
        `capability ${capability.id}: mutation patch must be under ${ALLOWED_MUTATION_DIR}`
      )
    )
    return errors
  }
  const patchAbs = path.join(root, norm.value)
  let stat = null
  try {
    stat = fs.lstatSync(patchAbs)
  } catch {
    stat = null
  }
  if (!stat) {
    errors.push(
      err(
        CAPABILITIES_FILE,
        `capability ${capability.id}: mutation patch not found: ${norm.value}`
      )
    )
    return errors
  }
  if (!stat.isFile()) {
    errors.push(
      err(
        CAPABILITIES_FILE,
        `capability ${capability.id}: mutation patch is not a regular file: ${norm.value}`
      )
    )
    return errors
  }
  const patchText = readText(patchAbs)
  const patchErrors = validateMutationPatchText(patchText, norm.value)
  if (patchErrors.length > 0) {
    return errors.concat(
      patchErrors.map((e) => `${e} (capability ${capability.id})`)
    )
  }

  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'cap-mutate-'))
  const wt = path.join(tmp, 'wt')
  let wtAdded = false
  try {
    const add = git(
      ['worktree', 'add', '--detach', '--quiet', wt, 'HEAD'],
      root
    )
    if (add.status !== 0) {
      errors.push(
        err(
          CAPABILITIES_FILE,
          `capability ${capability.id}: could not create disposable worktree: ${(add.stderr || add.stdout || '').trim()}`
        )
      )
      return errors
    }
    wtAdded = true
    const chk = git(['apply', '--check', '--', patchAbs], wt)
    if (chk.status !== 0) {
      errors.push(
        err(
          CAPABILITIES_FILE,
          `capability ${capability.id}: mutation patch does not apply: ${(chk.stderr || chk.stdout || '').trim()}`
        )
      )
      return errors
    }
    const app = git(['apply', '--', patchAbs], wt)
    if (app.status !== 0) {
      errors.push(
        err(
          CAPABILITIES_FILE,
          `capability ${capability.id}: mutation patch failed to apply: ${(app.stderr || app.stdout || '').trim()}`
        )
      )
      return errors
    }
    const { cmd, args } = witnessCommand(capability, capability.witness.test)
    console.error(
      `capability-ledger: mutate capability=${capability.id} test=${capability.witness.test}`
    )
    const res = spawnSync(cmd, args, { cwd: wt, encoding: 'utf8' })
    const out = `${res.stdout || ''}${res.stderr || ''}`
    if (res.error) {
      errors.push(
        err(
          CAPABILITIES_FILE,
          `capability ${capability.id}: mutated witness failed to start: ${res.error.message}`
        )
      )
      return errors
    }
    if (res.status === 0) {
      errors.push(
        err(
          CAPABILITIES_FILE,
          `capability ${capability.id}: unexpected pass: mutated witness ${capability.witness.test} still passed`
        )
      )
      return errors
    }
    const missing = []
    if (!out.includes(capability.witness.test))
      missing.push('witness test name')
    if (!out.includes(m.expected_failure))
      missing.push(`expected_failure "${m.expected_failure}"`)
    if (missing.length > 0) {
      errors.push(
        err(
          CAPABILITIES_FILE,
          `capability ${capability.id}: expected failure evidence missing (compile error, missing test, or wrong failure mode); output lacks ${missing.join(' and ')}`
        )
      )
    }
  } finally {
    if (wtAdded) {
      const rm = git(['worktree', 'remove', '--force', wt], root)
      if (rm.status !== 0) {
        errors.push(
          err(
            CAPABILITIES_FILE,
            `capability ${capability.id}: fatal: could not remove disposable worktree ${wt}: ${(rm.stderr || rm.stdout || '').trim()}`
          )
        )
      }
    }
    try {
      fs.rmSync(tmp, { recursive: true, force: true })
    } catch (e) {
      errors.push(
        err(
          CAPABILITIES_FILE,
          `capability ${capability.id}: fatal: could not remove temp directory ${tmp}: ${e.message}`
        )
      )
    }
  }
  return errors
}

function parseShardArg(args) {
  const i = args.indexOf('--shard')
  if (i === -1) return { ok: true, value: null }
  const raw = args[i + 1]
  if (
    raw === undefined ||
    raw === '' ||
    !/^[1-9][0-9]*\/[1-9][0-9]*$/.test(raw)
  ) {
    return {
      ok: false,
      error: `invalid --shard value "${raw ?? ''}": expected <index>/<total> with 1 <= index <= total`
    }
  }
  const [indexStr, totalStr] = raw.split('/')
  const index = Number(indexStr)
  const total = Number(totalStr)
  if (
    !Number.isSafeInteger(index) ||
    !Number.isSafeInteger(total) ||
    index < 1 ||
    index > total
  ) {
    return {
      ok: false,
      error: `invalid --shard value "${raw}": expected <index>/<total> with 1 <= index <= total`
    }
  }
  return { ok: true, value: { index, total } }
}

function selectMutateCapabilities(capabilities, shard) {
  if (!shard) return capabilities
  const rustCaps = []
  const otherCaps = []
  for (const cap of capabilities) {
    if (cap.witness?.runner === 'rust-bin') rustCaps.push(cap)
    else otherCaps.push(cap)
  }
  const ordered = rustCaps.concat(otherCaps)
  return ordered.filter((_, idx) => idx % shard.total === shard.index - 1)
}

function cmdMutate(args) {
  const shardRes = parseShardArg(args)
  if (!shardRes.ok) {
    console.error(`capability-ledger: ${shardRes.error}`)
    usage()
    process.exit(2)
  }
  const shard = shardRes.value
  const root = path.resolve(getArg(args, '--root', '.'))
  const ledgerRes = loadLedger(root)
  if (!ledgerRes.ok) {
    for (const e of ledgerRes.errors) console.error(e)
    process.exit(1)
  }
  const ledger = ledgerRes.value
  const selected = selectMutateCapabilities(ledger.capabilities, shard)
  const errors = []
  for (const cap of selected) {
    errors.push(...mutateCapability(root, cap))
  }
  if (errors.length > 0) {
    for (const e of errors) console.error(e)
    process.exit(1)
  }
  if (shard) {
    console.log(
      `capability-ledger: mutate ok (${selected.length} capability mutation(s), shard ${shard.index}/${shard.total})`
    )
  } else {
    console.log(
      `capability-ledger: mutate ok (${ledger.capabilities.length} capability mutation(s))`
    )
  }
}

function cmdValidate(args) {
  const root = path.resolve(getArg(args, '--root', '.'))
  const head = getArg(args, '--head', 'HEAD')
  const baseArg = getArg(args, '--base', null)
  const base = resolveBase(root, baseArg)

  const allErrors = []
  const ledgerRes = loadLedger(root)
  if (!ledgerRes.ok) {
    for (const e of ledgerRes.errors) console.error(e)
    process.exit(1)
  }
  const ledger = ledgerRes.value
  allErrors.push(...ledgerRes.errors) // should be none
  allErrors.push(...collectAnchorErrors(ledger, root))
  allErrors.push(...collectWitnessErrors(ledger, root))
  allErrors.push(...collectDocErrors(ledger, root))
  allErrors.push(...collectMutationErrors(ledger, root))

  const knownIds = new Set((ledger.capabilities || []).map((c) => c.id))
  const rn = validateReleaseNotes(root, base, head, knownIds)
  allErrors.push(...rn.errors)

  if (allErrors.length > 0) {
    for (const e of allErrors) console.error(e)
    process.exit(1)
  }
  if (rn.governed === 0) {
    console.log('capability-ledger: governed changes: 0')
  } else {
    console.log(
      `capability-ledger: ok (${rn.governed} governed release-note bullet(s))`
    )
  }
}

function getArg(args, name, def) {
  const i = args.indexOf(name)
  if (i === -1) return def
  const v = args[i + 1]
  if (v === undefined) return def
  return v
}

function usage() {
  console.error(
    'usage: check-capability-ledger.mjs <validate|witness|mutate> [--root <dir>] [--base <sha>] [--head <ref>] [--shard <i/n>]'
  )
}

export async function main(argv = process.argv.slice(2)) {
  const [cmd, ...rest] = argv
  if (cmd === 'validate') {
    cmdValidate(rest)
    return
  }
  if (cmd === 'witness') {
    cmdWitness(rest)
    return
  }
  if (cmd === 'mutate') {
    cmdMutate(rest)
    return
  }
  console.error(`capability-ledger: unknown command: ${cmd ?? ''}`)
  usage()
  process.exit(2)
}

const isMain = (() => {
  try {
    return (
      process.argv[1] &&
      import.meta.url === pathToFileURL(fs.realpathSync(process.argv[1])).href
    )
  } catch {
    return false
  }
})()

if (isMain) {
  main().catch((e) => {
    console.error(`capability-ledger: ${e?.stack || e}`)
    process.exit(1)
  })
}
