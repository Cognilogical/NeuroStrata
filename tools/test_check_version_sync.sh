#!/usr/bin/env bash
# Self-test for tools/check_version_sync.sh.
#
# The fixture tests build copies of the four manifests in a temp directory;
# the real-tree test runs the checker against this repository and is the
# standing local guard (the RED record for the J33 drift: before the stale
# copies were synced it failed, naming all three 0.1.1 files).
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CHECKER="$SCRIPT_DIR/check_version_sync.sh"

ROOT_VERSION="1.2.3"
STALE_VERSION="0.0.9"

fail() { echo "FAIL: $1" >&2; exit 1; }

# write_fixture_tree <base> <copy_version>: the four manifests under base,
# root at ROOT_VERSION and the three synced copies at copy_version.
write_fixture_tree() {
  local base="$1" copy_version="$2"
  mkdir -p "$base/src-tauri" "$base/web-ui"
  printf '[package]\nname = "core"\nversion = "%s"\n' "$ROOT_VERSION" \
    > "$base/Cargo.toml"
  printf '[package]\nname = "gui"\nversion = "%s"\n' "$copy_version" \
    > "$base/src-tauri/Cargo.toml"
  printf '{"version": "%s"}\n' "$copy_version" \
    > "$base/src-tauri/tauri.conf.json"
  printf '{"name": "web-ui", "version": "%s"}\n' "$copy_version" \
    > "$base/web-ui/package.json"
}

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# 1. Matching versions pass (exit 0) and name the version.
write_fixture_tree "$tmp" "$ROOT_VERSION"
out="$("$CHECKER" "$tmp" 2>&1)"; rc=$?
[[ "$rc" -eq 0 ]] || fail "matching tree: expected exit 0, got $rc: $out"
[[ "$out" == *"$ROOT_VERSION"* ]] || fail "matching tree: output missing version"

# 2. Each drifting file is named, exit 1.
write_fixture_tree "$tmp" "$STALE_VERSION"
out="$("$CHECKER" "$tmp" 2>&1)"; rc=$?
[[ "$rc" -eq 1 ]] || fail "drifting tree: expected exit 1, got $rc: $out"
for rel in src-tauri/Cargo.toml src-tauri/tauri.conf.json web-ui/package.json; do
  [[ "$out" == *"$rel"* ]] || fail "drifting tree: output missing $rel"
done

# 3. A deleted copy fails closed with a clean message, no traceback.
write_fixture_tree "$tmp" "$ROOT_VERSION"
rm "$tmp/web-ui/package.json"
out="$("$CHECKER" "$tmp" 2>&1)"; rc=$?
[[ "$rc" -eq 1 ]] || fail "missing manifest: expected exit 1, got $rc: $out"
[[ "$out" == *"web-ui/package.json is missing"* ]] \
  || fail "missing manifest: no clean message: $out"
[[ "$out" != *"Traceback"* ]] || fail "missing manifest: leaked traceback"

# 4. The repository this test lives in must satisfy its own check.
"$CHECKER" >/dev/null 2>&1 || fail "real tree: expected exit 0"

echo "check_version_sync self-test: ok"
