#!/usr/bin/env bash
# Guard: rebuild plugin bundles from source and fail if tracked dist/ output
# drifted. Catches stale committed bundles that pass the include_str! presence
# guard but no longer match the TypeScript sources.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# Install build deps where declared. Use npm ci when a lockfile exists so the
# build is deterministic; fall back to npm install for packages without one.
for d in plugins/core plugins/claude plugins/codex plugins/github-cli plugins/hermes plugins/openclaw plugins/opencode; do
  if [ -f "$d/package-lock.json" ]; then
    npm --prefix "$d" ci --ignore-scripts --no-audit --no-fund
  elif [ -f "$d/package.json" ]; then
    echo "no package-lock.json in $d; pin build dependencies for deterministic output" >&2
    exit 1
  fi
done

# Build core first (adapters reference core tsconfig/bundler), then adapters.
npm --prefix plugins/core run build
for d in plugins/claude plugins/codex plugins/github-cli plugins/hermes plugins/openclaw plugins/opencode; do
  if [ -f "$d/package.json" ] && grep -q '"build"' "$d/package.json"; then
    echo "building $d"
    npm --prefix "$d" run build
  fi
done

# Fail if tracked dist output drifted. Sourcemap `*.map` files are excluded:
# their bytes embed platform-specific source paths, so a Windows rebuild
# legitimately differs from a POSIX-built committed copy. The `.js` bundle and
# `.d.ts` declarations are the deterministic artifacts the guard protects.
status=0
drift=$(git diff --name-only -- 'plugins/*/dist' 'plugins/*/dist/**' ':!plugins/*/dist/*.map' ':!plugins/*/dist/**/*.map' || true)
if [ -n "$drift" ]; then
  echo "::error::Plugin dist drift detected. Rebuild plugins and commit the updated dist/ output." >&2
  printf '%s\n' "$drift"
  status=1
fi

# Also catch newly generated untracked files inside tracked dist dirs.
untracked=$(git ls-files --others --exclude-standard -- 'plugins/*/dist' 'plugins/*/dist/**' ':!plugins/*/dist/*.map' ':!plugins/*/dist/**/*.map' || true)
if [ -n "$untracked" ]; then
  echo "::error::Untracked plugin dist files detected:" >&2
  printf '%s\n' "$untracked"
  status=1
fi

if [ "$status" -ne 0 ]; then
  exit 1
fi

echo "Plugin dist bundles are up to date."
