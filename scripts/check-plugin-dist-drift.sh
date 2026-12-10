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

# Build core first (adapters reference core tsconfig/bundler), then adapters.
npm --prefix plugins/core run build
for d in "${adapters[@]}"; do
  if [ -f "$d/package.json" ] && grep -q '"build"' "$d/package.json"; then
    echo "building $d"
    npm --prefix "$d" run build
  fi
done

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
    mode="windows-adapter-maps-excluded"
    ;;
esac
echo "check-plugin-dist-drift: mode=${mode}"

drift=$(git diff --name-only -- 'plugins/*/dist' 'plugins/*/dist/**' "${map_exclude[@]}" || true)
if [ -n "$drift" ]; then
  echo "::error::Plugin dist drift detected. Rebuild plugins and commit the updated dist/ output." >&2
  printf '%s\n' "$drift"
  status=1
fi

# Also catch newly generated untracked files inside tracked dist dirs.
untracked=$(git ls-files --others --exclude-standard -- 'plugins/*/dist' 'plugins/*/dist/**' "${map_exclude[@]}" || true)
if [ -n "$untracked" ]; then
  echo "::error::Untracked plugin dist files detected:" >&2
  printf '%s\n' "$untracked"
  status=1
fi

if [ "$status" -ne 0 ]; then
  exit 1
fi

echo "Plugin dist bundles are up to date."
