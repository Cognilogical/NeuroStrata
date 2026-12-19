#!/usr/bin/env bash
set -euo pipefail

tmpdir=$(mktemp -d "${TMPDIR:-/tmp}/prod-reach.XXXXXX")
trap 'rm -rf "$tmpdir"' EXIT

cat > "$tmpdir/Cargo.toml" <<'TOML'
[package]
name = "prod-reach-fixture"
version = "0.1.0"
edition = "2021"
TOML
mkdir -p "$tmpdir/src"

# Case 1: fn called only from tests -> all-targets passes, lib+bins fails dead_code.
cat > "$tmpdir/src/lib.rs" <<'RS'
fn only_used_by_tests() -> &'static str { "fixture" }

#[cfg(test)]
mod tests {
    use super::only_used_by_tests;
    #[test]
    fn uses_it() { assert_eq!(only_used_by_tests(), "fixture"); }
}
RS

# No dependencies, so the lockfile is generated offline once; every clippy
# invocation below keeps --locked, matching the real gate.
(cd "$tmpdir" && cargo generate-lockfile --offline >/dev/null)

(cd "$tmpdir" && cargo clippy --workspace --all-targets --locked --message-format=short >"$tmpdir/all-targets.out" 2>"$tmpdir/all-targets.err") && all_targets_ok=1 || all_targets_ok=0
# dead_code is warn-by-default, so the production pass promotes it to an error
# here; the real gate detects it by filtering JSON diagnostics. -D applies to
# this pass only, leaving the all-targets run at its default level.
(cd "$tmpdir" && RUSTFLAGS="-D dead_code" cargo clippy --workspace --lib --bins --locked --message-format=json >"$tmpdir/prod.err" 2>&1) && prod_ok=1 || prod_ok=0

[ "$all_targets_ok" -eq 1 ] || { echo "expected --all-targets to pass for test-only use" >&2; cat "$tmpdir/all-targets.err" >&2; exit 1; }
[ "$prod_ok" -eq 0 ] || { echo "expected --lib --bins to fail for test-only use" >&2; exit 1; }
grep -q '"dead_code"' "$tmpdir/prod.err" || { echo "expected dead_code warning" >&2; cat "$tmpdir/prod.err" >&2; exit 1; }

# Case 2: pub fn called from main -> both passes pass.
cat > "$tmpdir/src/lib.rs" <<'RS'
pub fn used_by_main() -> &'static str { "fixture" }
RS
cat > "$tmpdir/src/main.rs" <<'RS'
fn main() { println!("{}", prod_reach_fixture::used_by_main()); }
RS
(cd "$tmpdir" && cargo clippy --workspace --all-targets --locked --message-format=short -- -D warnings >/dev/null 2>"$tmpdir/all2.err")
(cd "$tmpdir" && cargo clippy --workspace --lib --bins --locked --message-format=short -- -D warnings >/dev/null 2>"$tmpdir/prod2.err")

# Case 3: #[cfg(test)] helper used only by tests does not fail production-only pass.
cat > "$tmpdir/src/lib.rs" <<'RS'
pub fn used_by_main() -> &'static str { helper() }
fn helper() -> &'static str { "ok" }

#[cfg(test)]
mod tests {
    #[test]
    fn helper_is_tested() { assert_eq!(super::helper(), "ok"); }
}
RS
cat > "$tmpdir/src/main.rs" <<'RS'
fn main() { println!("{}", prod_reach_fixture::used_by_main()); }
RS
(cd "$tmpdir" && cargo clippy --workspace --lib --bins --locked --message-format=short -- -D warnings >/dev/null 2>"$tmpdir/prod3.err")

echo "ok"
