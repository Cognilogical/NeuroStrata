#!/usr/bin/env bash
# Guard the single version fact.
#
# The root Cargo.toml [package] version is the project's one version fact.
# Three other manifests carry copies of it -- the Tauri crate, the Tauri app
# config, and the web UI package. This check reads the root version and asserts
# equality in the three files, parsing JSON with jq and TOML's [package].version
# with a scoped awk (never a whole-file regex), and exits non-zero naming each
# drifting file.
#
# Usage: bash tools/check_version_sync.sh [ROOT]  (ROOT defaults to the
# repository root, the parent of this script's tools/ directory.)
set -uo pipefail

#: Manifests whose version must equal the root version, as repo-relative
#: paths. The root Cargo.toml itself is the source of truth and is not in this
#: list.
SYNCED_FILES=(
  src-tauri/Cargo.toml
  src-tauri/tauri.conf.json
  web-ui/package.json
)

if [[ -n "${1:-}" ]]; then
  ROOT="$(cd "$1" && pwd)"
else
  ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
fi

# manifest_version <path>: print the package version on stdout; on failure
# print a short problem phrase ("is missing", "has no version field",
# "is unreadable (...)") on stderr and return non-zero.
manifest_version() {
  local path="$1" v
  [[ -f "$path" ]] || { echo "is missing" >&2; return 1; }
  case "$path" in
    *.toml)
      # Only the [package] table's version key qualifies; a [dependencies]
      # entry or [workspace.package] never matches. The field separator is a
      # double quote so the value is extracted whole regardless of spacing.
      v="$(awk -F'"' '
        /^\[package\]/ { in_pkg = 1; next }
        /^\[/          { in_pkg = 0 }
        in_pkg && /^version[[:space:]]*=/{ print $2; exit }
      ' "$path")"
      ;;
    *.json)
      if ! command -v jq >/dev/null 2>&1; then
        echo "is unreadable (jq not installed)" >&2
        return 1
      fi
      # A non-mapping or versionless document yields empty rather than a
      # crash; malformed JSON fails jq with a non-zero exit. `objects` skips
      # arrays/scalars so indexing never raises.
      v="$(jq -r 'objects | .version // empty' "$path" 2>/dev/null)" || {
        echo "is unreadable (invalid JSON)" >&2
        return 1
      }
      ;;
    *)
      echo "is unsupported" >&2
      return 1
      ;;
  esac
  [[ -n "$v" ]] || { echo "has no version field" >&2; return 1; }
  printf '%s\n' "$v"
}

main() {
  local expected actual problem rel
  local drift=0

  if ! expected="$(manifest_version "$ROOT/Cargo.toml" 2>/dev/null)"; then
    problem="$(manifest_version "$ROOT/Cargo.toml" 2>&1 >/dev/null)"
    echo "version drift: Cargo.toml $problem"
    return 1
  fi

  for rel in "${SYNCED_FILES[@]}"; do
    if actual="$(manifest_version "$ROOT/$rel" 2>/dev/null)"; then
      if [[ "$actual" != "$expected" ]]; then
        echo "version drift: $rel has $actual, expected $expected (root Cargo.toml)"
        drift=1
      fi
    else
      problem="$(manifest_version "$ROOT/$rel" 2>&1 >/dev/null)"
      echo "version drift: $rel $problem"
      return 1
    fi
  done

  [[ "$drift" -eq 0 ]] || return 1
  echo "version sync ok: all manifests at $expected"
}

main
