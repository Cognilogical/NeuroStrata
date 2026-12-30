#!/usr/bin/env bash
# Guard: rebuild plugin bundles from source and fail if tracked dist/ output
# drifted. Catches stale committed bundles that pass the include_str! presence
# guard but no longer match the TypeScript sources.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# The adapter set is discovered, never listed: a new plugins/<name>/package.json
# joins the drift guard automatically instead of being silently unchecked.
adapters=()
for d in plugins/*/; do
  d="${d%/}"
  [ "$d" = "plugins/core" ] && continue
  # nous-hermes is built and verified in its own section below (emits bridge.mjs alongside index.js).
  [ "$d" = "plugins/nous-hermes" ] && continue
  [ -f "$d/package.json" ] && adapters+=("$d")
done

# Install build deps where declared. Use npm ci when a lockfile exists so the
# build is deterministic; fall back to npm install for packages without one.
for d in plugins/core "${adapters[@]}"; do
  if [ -f "$d/package-lock.json" ]; then
    npm --prefix "$d" ci --ignore-scripts --no-audit --no-fund
  elif [ -f "$d/package.json" ]; then
    echo "no package-lock.json in $d; pin build dependencies for deterministic output" >&2
    exit 1
  fi
done

# Build core first (adapters reference core tsconfig/bundler), then adapters,
# then the nous-hermes compiled bridge.
npm --prefix plugins/core run build
for d in "${adapters[@]}"; do
  if [ -f "$d/package.json" ] && grep -q '"build"' "$d/package.json"; then
    echo "building $d"
    npm --prefix "$d" run build
  fi
done
if [ -f plugins/nous-hermes/package.json ]; then
  if [ -f plugins/nous-hermes/package-lock.json ]; then
    npm --prefix plugins/nous-hermes ci --ignore-scripts --no-audit --no-fund
  else
    echo "no package-lock.json in plugins/nous-hermes; pin build dependencies for deterministic output" >&2
    exit 1
  fi
  echo "building plugins/nous-hermes"
  npm --prefix plugins/nous-hermes run build
fi

# Fail if tracked dist output drifted. On POSIX (Ubuntu/macOS), all 28 tracked
# artifacts — including sourcemaps (`*.map`), `.d.ts`, and adapter copies — are
# checked byte-identically (#535). On Windows (`core.autocrlf=true`), the checkout
# turns `index.ts` into CRLF so `sourcesContent` inside adapter `*.map` files
# embeds `\r\n`; the Windows runner therefore excludes only the adapter
# sourcemaps (the core map stays checked) while the Ubuntu leg guards the full
# 28-file set including `*.map`.
# NOTE (#645): the POSIX CI leg (ubuntu-latest) is the required sourcemap guard of record.
status=0
map_exclude=()
mode="posix-full"
case "${OS:-}:$(uname -s 2>/dev/null || echo unknown)" in
  # #646: Windows shells report MINGW*/MSYS*/CYGWIN* via uname; OS=Windows_NT is an env var.
  Windows_NT:*|*:MINGW*|*:MSYS*|*:CYGWIN*)
    # Exclude adapter sourcemaps only; core map stays checked when present.
    for d in "${adapters[@]}"; do map_exclude+=(":!$d/dist/*.map"); done
    map_exclude+=(":!plugins/nous-hermes/dist/*.map")
    mode="windows-adapter-maps-excluded"
    ;;
esac
echo "check-plugin-dist-drift: mode=${mode}"

drift=$(git diff --name-only -- 'plugins/*/dist' 'plugins/*/dist/**' ${map_exclude[@]+"${map_exclude[@]}"} || true)
if [ -n "$drift" ]; then
  echo "::error::Plugin dist drift detected. Rebuild plugins and commit the updated dist/ output." >&2
  printf '%s\n' "$drift"
  status=1
fi

# Also catch newly generated untracked files inside tracked dist dirs.
untracked=$(git ls-files --others --exclude-standard -- 'plugins/*/dist' 'plugins/*/dist/**' ${map_exclude[@]+"${map_exclude[@]}"} || true)
if [ -n "$untracked" ]; then
  echo "::error::Untracked plugin dist files detected:" >&2
  printf '%s\n' "$untracked"
  status=1
fi


# Official Nous Hermes bridge (Python shim + self-contained Node bridge inlining @neurostrata/plugin-core).
# Source-of-truth is plugins/nous-hermes/index.ts; dist is committed and rebuilt above.
if [ -f plugins/nous-hermes/index.ts ]; then
  echo "check-plugin-dist-drift: validating rebuilt nous-hermes bridge dist"
  nous_expected="bridge.mjs index.d.ts index.d.ts.map index.js index.js.map"
  nous_actual=$(cd plugins/nous-hermes/dist && find . -maxdepth 1 -type f | sed 's|^\./||' | sort | tr '\n' ' ')
  if [ "$nous_actual" != "$nous_expected " ]; then
    echo "::error::plugins/nous-hermes emits [$nous_actual], expected [$nous_expected]" >&2
    status=1
  fi
  node --check plugins/nous-hermes/dist/bridge.mjs || { echo "::error::plugins/nous-hermes/dist/bridge.mjs does not parse" >&2; status=1; }
  node --check plugins/nous-hermes/dist/index.js || { echo "::error::plugins/nous-hermes/dist/index.js does not parse" >&2; status=1; }
  if ! cmp -s plugins/nous-hermes/dist/index.js plugins/nous-hermes/dist/bridge.mjs; then
    echo "::error::plugins/nous-hermes/dist/bridge.mjs differs from dist/index.js" >&2
    status=1
  fi
fi
# Per-adapter artifact set and parse checks (#746 F0463/F0601): each layer must
# emit exactly its four tracked artifacts, each bundle must parse, and each
# sourcemap must embed THIS core source -- so a stale adapter fails by name
# instead of hiding in one global diff.
expected="index.d.ts index.d.ts.map index.js index.js.map"
for d in "${adapters[@]}"; do
  actual=$(cd "$d/dist" && find . -type f | sed 's|^\./||' | sort | tr '\n' ' ')
  if [ "$actual" != "$expected " ]; then
    echo "::error::$d emits [$actual], expected [$expected]" >&2
    status=1
  fi
  if ! node --check "$d/dist/index.js"; then
    echo "::error::$d/dist/index.js does not parse" >&2
    status=1
  fi
  if ! node -e 'for (const f of process.argv.slice(1)) JSON.parse(require("fs").readFileSync(f, "utf8"))' \
    "$d/dist/index.js.map" "$d/dist/index.d.ts.map"; then
    echo "::error::$d has a sourcemap that is not JSON" >&2
    status=1
  fi
  if ! node - "$d" <<'NODE'
const fs = require('fs')
const d = process.argv[2]
const map = JSON.parse(fs.readFileSync(`${d}/dist/index.js.map`, 'utf8'))
const i = map.sources.findIndex((s) => s.endsWith('core/index.ts'))
if (i < 0 || !Array.isArray(map.sourcesContent)) {
  console.error(`::error::${d}: sourcemap does not embed core/index.ts`)
  process.exit(1)
}
const embedded = String(map.sourcesContent[i]).replace(/\r\n/g, '\n')
const current = fs.readFileSync('plugins/core/index.ts', 'utf8').replace(/\r\n/g, '\n')
if (embedded !== current) {
  console.error(`::error::${d}: dist was built from a different core/index.ts`)
  process.exit(1)
}
NODE
  then
    status=1
  fi
done

if [ "$status" -ne 0 ]; then
  exit 1
fi

echo "Plugin dist bundles are up to date."
