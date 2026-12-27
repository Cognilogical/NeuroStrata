#!/usr/bin/env python3
"""Suite coverage gate for the M5.1 test split (spec item 4.2, Refs #885 #858).

`remediation-eval.sh --check-names` re-runs each registry command with `--list`
and only asks that expected names appear, so a filter that narrows still
passes. This gate compares what each suite's commands selected at the base
registry against what the head registry's commands select, through the rename
map, and fails when a test falls out of every filter.

    python3 -I scripts/verify-suite-coverage.py \
      --old-list OLD --new-list NEW --old-ignored OLD_IGNORED --new-ignored NEW_IGNORED \
      --base-registry BASE_REG.json --registry eval/registry.json \
      --map MAP.json --supersets SUPERSETS.json [--suite NAME ...]

All eight inputs are required and are read, never written. `--suite` narrows
the run to the named suites; a name absent from the base registry is unusable
input.

List files are captured `cargo test --list` output: one `<full path>: test`
per line. Lines not ending in `: test` are ignored; the suffix is stripped to
give the test name. Checks never run cargo.

Command grammar. A command's positional tokens before `--` (after the
`cargo test` prefix and its options such as `--locked`, `--bin NAME`,
`--test NAME`) are its filters. `--exact` and `--skip NAME` are read after
`--`. A name is selected when a filter matches it (equality under `--exact`,
substring otherwise) and no skip value matches it the same way; with no filter
every name is selected. A command naming neither --bin nor --test runs the binary
too. A command without `--bin neurostrata-mcp` selects nothing and is
skipped, except that one naming a store test module is unusable input: the
`--test` binaries hold no store tests, so such a command selects nothing by
accident rather than by design.

Rules, per suite in the base registry. The old runnable selection, mapped
through the rename map, must be a subset of the new runnable selection
(`drop:` per name). Anything the new selection gains on the mapped old one
must be declared in `supersets.suites[<suite>].tests` (`undeclared:`); a
declared name that is not a gain is `stale superset:`. The same three rules
apply to ignored names via `.ignored`, selected from the ignored lists with
the same grammar. A suite absent from the supersets file is an error only
when it has a gain. Independently of selection, every suite of the base
registry must exist in the head registry (`suite removed: <name>`), and
commands are checked two ways, each reported as
`command removed: <suite>: <command>`: a head suite with fewer commands than
its base suite reports every base command it no longer holds verbatim, and a
base command that does not target `--bin neurostrata-mcp` must be held
verbatim whatever the counts.

Exit 0 clean, 1 a rule failed, 2 unusable input (an unknown `--suite`, a
missing or malformed input file, a non-bin command naming a store test
module, a required flag left off). The run ends with
`coverage: <n> suites, <m> affected`, where `<m>` counts the suites whose
commands or selections changed between base and head.

Supersets schema:
`{"schema_version":1,"suites":{"<suite>":{"tests":[...],"ignored":[...]}}}}`.
Rename map schema:
`{"schema_version":1,"base_commit":"<sha>","renames":{"<old>":"<new>"}}`.
"""

from __future__ import annotations

import argparse
import importlib.util
import shlex
import sys
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent


def _load_attrs():
    """The shared strict-JSON loader, imported by path (python3 -I scripts/..)."""
    module = sys.modules.get("store_rust_attrs")
    if module is not None:
        return module
    spec = importlib.util.spec_from_file_location(
        "store_rust_attrs", SCRIPT_DIR / "store_rust_attrs.py"
    )
    if spec is None or spec.loader is None:
        raise FileNotFoundError(f"cannot import store_rust_attrs: {SCRIPT_DIR}")
    module = importlib.util.module_from_spec(spec)
    sys.modules["store_rust_attrs"] = module
    spec.loader.exec_module(module)
    return module


BIN_TARGET = "neurostrata-mcp"
# Characters that make a shell do more than split words.
SHELL_SYNTAX = frozenset(";&|<>$`(){}[]*?~#\n")
STORE_MODULE_PREFIX = "store::ladybug"
TEST_SUFFIX = ": test"

# Cargo-side options that consume the following token as their value.
CARGO_VALUE_OPTIONS = frozenset(
    {
        "--bin",
        "--test",
        "--package",
        "--profile",
        "--target",
        "--features",
        "--jobs",
        "--manifest-path",
        "--config",
        "--message-format",
        "--target-dir",
        "--exclude",
    }
)

# Test-harness-side options that consume the following token as their value.
HARNESS_VALUE_OPTIONS = frozenset({"--skip", "--test-threads"})

# The only options understood. Any other may change which tests execute
# (`--ignored`, `--no-run`), so a command carrying one cannot be judged.
CARGO_OPTIONS = frozenset({"--locked", "--bin", "--test"})
HARNESS_OPTIONS = frozenset({"--exact", "--skip", "--test-threads", "--nocapture"})


class UnusableInput(Exception):
    """The run cannot proceed: an input is missing, malformed or contradictory."""


def parse_list_file(path: Path) -> list[str]:
    """Read a captured `--list` file; keep the names on lines ending ': test'."""
    try:
        raw = path.read_bytes()
    except OSError as exc:
        raise UnusableInput(f"cannot read list {path}: {exc}") from exc
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise UnusableInput(f"list {path} is not valid UTF-8: {exc}") from exc
    names = []
    for line in text.splitlines():
        if line.endswith(TEST_SUFFIX):
            names.append(line[: -len(TEST_SUFFIX)])
    return names


def load_json(path: Path, what: str):
    """Strict JSON: a repeated object key anywhere is unusable input."""
    try:
        return _load_attrs().load_strict_json(path, what)
    except _load_attrs().StrictJsonError as exc:
        raise UnusableInput(str(exc)) from exc


def _require_dict(value, what: str) -> dict:
    if not isinstance(value, dict):
        raise UnusableInput(f"malformed {what}: expected an object")
    return value


def _require_str_list(value, what: str) -> list[str]:
    if not isinstance(value, list) or not all(isinstance(v, str) for v in value):
        raise UnusableInput(f"malformed {what}: expected a list of strings")
    return value


def load_registry(path: Path, what: str) -> dict:
    """Return the suite map of a registry file."""
    payload = _require_dict(load_json(path, what), what)
    suites = _require_dict(payload.get("suites"), f"{what} 'suites'")
    for name, suite in suites.items():
        entry = _require_dict(suite, f"{what} suite {name!r}")
        _require_str_list(entry.get("commands", []), f"{what} suite {name!r} commands")
    return suites


def load_renames(path: Path) -> dict:
    payload = _require_dict(load_json(path, "rename map"), "rename map")
    renames = _require_dict(payload.get("renames"), "rename map 'renames'")
    for old, new in renames.items():
        if not isinstance(old, str) or not isinstance(new, str):
            raise UnusableInput("malformed rename map: keys and values must be strings")
    return renames


def load_supersets(path: Path) -> dict:
    payload = _require_dict(load_json(path, "supersets"), "supersets")
    suites = _require_dict(payload.get("suites"), "supersets 'suites'")
    for name, entry in suites.items():
        entry = _require_dict(entry, f"supersets suite {name!r}")
        _require_str_list(entry.get("tests", []), f"supersets suite {name!r} tests")
        _require_str_list(entry.get("ignored", []), f"supersets suite {name!r} ignored")
    return suites


def split_command(command: str) -> list[str]:
    """The words a shell would pass on, for a plain `cargo test` command.

    Anything the shell would expand, chain or redirect is refused, since the
    tests it selects cannot be read off the text.
    """
    if SHELL_SYNTAX.intersection(command):
        raise UnusableInput(f"shell syntax is not supported: {command}")
    try:
        tokens = shlex.split(command)
    except ValueError as exc:
        raise UnusableInput(f"cannot split command ({exc}): {command}") from exc
    if tokens[:2] != ["cargo", "test"]:
        raise UnusableInput(f"not a `cargo test` command: {command}")
    return tokens


def parse_command(command: str) -> tuple[bool, list[str], bool, list[str]]:
    """Split a registry command into (targets_bin, filters, exact, skips).

    Filters are the positional tokens before `--` once the `cargo test`
    prefix and its options are removed; cargo accepts at most one TESTNAME,
    so more than one is unusable input. `--exact` and `--skip NAME` are read
    after `--`; a skip matches the way a filter does. An `=` form is accepted
    only on options that take a value (`--bin=`, `--test=`, `--skip=`,
    `--test-threads=`); on a flag such as `--exact=`, `--locked=` or
    `--nocapture=` it is unusable input.
    """
    tokens = split_command(command)
    try:
        sep = tokens.index("--")
    except ValueError:
        sep = len(tokens)
    cargo_side = tokens[:sep]
    harness_side = tokens[sep + 1 :] if sep < len(tokens) else []

    value_options = CARGO_VALUE_OPTIONS | HARNESS_VALUE_OPTIONS
    for side, allowed in ((cargo_side, CARGO_OPTIONS), (harness_side, HARNESS_OPTIONS)):
        for tok in side:
            if not tok.startswith("-"):
                continue
            name = tok.split("=")[0]
            if name not in allowed:
                raise UnusableInput(f"unsupported option {tok}: {command}")
            if "=" in tok and name not in value_options:
                raise UnusableInput(
                    f"option {name} takes no value, so {tok} is not supported: {command}"
                )

    targets_bin = False
    filters: list[str] = []
    i = 2
    while i < len(cargo_side):
        tok = cargo_side[i]
        if tok == "--bin":
            if i + 1 < len(cargo_side) and cargo_side[i + 1] == BIN_TARGET:
                targets_bin = True
            i += 2
            continue
        if tok.startswith("--bin="):
            if tok[len("--bin=") :] == BIN_TARGET:
                targets_bin = True
            i += 1
            continue
        if tok == "--skip" or tok.startswith("--skip="):
            raise UnusableInput(f"--skip before `--` is not supported: {command}")
        if tok in CARGO_VALUE_OPTIONS:
            i += 2
            continue
        if tok.startswith("-"):
            i += 1
            continue
        filters.append(tok)
        i += 1

    if len(filters) > 1:
        raise UnusableInput(
            f"more than one positional filter before `--` (cargo accepts one "
            f"TESTNAME): {command}"
        )

    exact = False
    skips: list[str] = []
    j = 0
    while j < len(harness_side):
        tok = harness_side[j]
        if tok == "--exact":
            exact = True
            j += 1
            continue
        if tok == "--skip":
            if j + 1 < len(harness_side):
                skips.append(harness_side[j + 1])
            j += 2
            continue
        if tok.startswith("--skip="):
            skips.append(tok[len("--skip=") :])
            j += 1
            continue
        if tok in HARNESS_VALUE_OPTIONS:
            j += 2
            continue
        if not tok.startswith("-"):
            raise UnusableInput(f"a filter after `--` is not supported: {command}")
        j += 1

    # With neither target named, cargo runs every target, the binary included.
    if not any(tok.split("=")[0] in ("--bin", "--test") for tok in cargo_side):
        targets_bin = True

    return targets_bin, filters, exact, skips


def names_store_module(filters: list[str]) -> bool:
    """Whether a filter names a module of the store test tree."""
    return any(
        f == STORE_MODULE_PREFIX or f.startswith(STORE_MODULE_PREFIX + "::")
        for f in filters
    )


def select(
    names: list[str], filters: list[str], exact: bool, skips: list[str]
) -> set[str]:
    """The names the test harness runs: every name when there is no filter,
    then none that a skip matches. `--exact` applies to filters and skips alike."""
    chosen: set[str] = set()
    for name in names:
        def matches(pattern: str) -> bool:
            return name == pattern if exact else pattern in name

        if any(matches(skip) for skip in skips):
            continue
        if not filters or any(matches(filt) for filt in filters):
            chosen.add(name)
    return chosen


def parse_suite_commands(
    suite_name: str, commands: list[str], side: str
) -> list[tuple[str, bool, list[str], bool, list[str]]]:
    """Parse every command of one suite, refusing a non-bin store-module command."""
    parsed = []
    for command in commands:
        targets_bin, filters, exact, skips = parse_command(command)
        if not targets_bin and names_store_module(filters):
            raise UnusableInput(
                f"{side} suite {suite_name!r}: command without "
                f"'--bin {BIN_TARGET}' names a store test module: {command}"
            )
        parsed.append((command, targets_bin, filters, exact, skips))
    return parsed


def selection_of(
    parsed: list[tuple[str, bool, list[str], bool, list[str]]], names: list[str]
) -> set[str]:
    """Union of the selections of the bin-targeting commands over `names`."""
    chosen: set[str] = set()
    for _command, targets_bin, filters, exact, skips in parsed:
        if targets_bin:
            chosen |= select(names, filters, exact, skips)
    return chosen


def run_checks(
    *,
    base_suites: dict,
    head_suites: dict,
    renames: dict,
    superset_suites: dict,
    old_list: list[str],
    new_list: list[str],
    old_ignored: list[str],
    new_ignored: list[str],
    suite_filter: list[str],
) -> tuple[list[str], int, int]:
    """Return (problems, suites_checked, suites_affected)."""
    if suite_filter:
        for name in suite_filter:
            if name not in base_suites:
                raise UnusableInput(f"unknown suite: {name}")
        selected = suite_filter
    else:
        selected = list(base_suites.keys())

    problems: list[str] = []
    affected = 0

    for suite_name in selected:
        base_suite = base_suites[suite_name]
        if suite_name not in head_suites:
            problems.append(f"suite removed: {suite_name}")
            affected += 1
            continue
        head_suite = head_suites[suite_name]

        base_commands = base_suite.get("commands", [])
        head_commands = head_suite.get("commands", [])
        base_parsed = parse_suite_commands(suite_name, base_commands, "base")
        head_parsed = parse_suite_commands(suite_name, head_commands, "head")

        suite_problems: list[str] = []
        head_command_set = set(head_commands)

        # Command retention, two ways: a shortened suite reports every base
        # command it no longer holds verbatim, and a non-bin command must be
        # held verbatim whatever the counts.
        reported: set[str] = set()
        if len(head_commands) < len(base_commands):
            for command in base_commands:
                if command not in head_command_set and command not in reported:
                    reported.add(command)
                    suite_problems.append(
                        f"command removed: {suite_name}: {command}"
                    )
        for command, targets_bin, _f, _e, _s in base_parsed:
            if (
                not targets_bin
                and command not in head_command_set
                and command not in reported
            ):
                reported.add(command)
                suite_problems.append(f"command removed: {suite_name}: {command}")

        # Selection, runnable and ignored, each mapped through the renames.
        old_sel = selection_of(base_parsed, old_list)
        new_sel = selection_of(head_parsed, new_list)
        old_ign_sel = selection_of(base_parsed, old_ignored)
        new_ign_sel = selection_of(head_parsed, new_ignored)

        mapped_old = {renames.get(n, n) for n in old_sel}
        mapped_old_ign = {renames.get(n, n) for n in old_ign_sel}

        for name in sorted(mapped_old - new_sel):
            suite_problems.append(f"drop: {name}")
        for name in sorted(mapped_old_ign - new_ign_sel):
            suite_problems.append(f"drop ignored: {name}")

        entry = superset_suites.get(suite_name)
        declared_tests = set(entry.get("tests", [])) if entry else set()
        declared_ignored = set(entry.get("ignored", [])) if entry else set()

        excess = new_sel - mapped_old
        for name in sorted(excess - declared_tests):
            suite_problems.append(f"undeclared: {name}")
        for name in sorted(declared_tests - excess):
            suite_problems.append(f"stale superset: {name}")

        excess_ign = new_ign_sel - mapped_old_ign
        for name in sorted(excess_ign - declared_ignored):
            suite_problems.append(f"undeclared: {name}")
        for name in sorted(declared_ignored - excess_ign):
            suite_problems.append(f"stale superset: {name}")

        # The runner requires each expected name in its output, so a suite that
        # still lists a renamed test can never pass.
        for name in head_suite.get("tests", []):
            if renames.get(name, name) != name:
                suite_problems.append(f"stale expected test: {suite_name}: {name}")

        if (
            set(base_commands) != set(head_commands)
            or mapped_old != new_sel
            or mapped_old_ign != new_ign_sel
        ):
            affected += 1

        problems.extend(suite_problems)

    return problems, len(selected), affected


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        description="Verify suite coverage across the M5.1 test split."
    )
    parser.add_argument("--old-list", required=True)
    parser.add_argument("--new-list", required=True)
    parser.add_argument("--old-ignored", required=True)
    parser.add_argument("--new-ignored", required=True)
    parser.add_argument("--base-registry", required=True)
    parser.add_argument("--registry", required=True)
    parser.add_argument("--map", required=True)
    parser.add_argument("--supersets", required=True)
    parser.add_argument("--suite", action="append", default=[])
    args = parser.parse_args(argv)

    try:
        old_list = parse_list_file(Path(args.old_list))
        new_list = parse_list_file(Path(args.new_list))
        # An empty capture selects nothing on both sides, so nothing could drop.
        for path, names in ((args.old_list, old_list), (args.new_list, new_list)):
            if not names:
                raise UnusableInput(f"empty list: {path}")
        old_ignored = parse_list_file(Path(args.old_ignored))
        new_ignored = parse_list_file(Path(args.new_ignored))
        base_suites = load_registry(Path(args.base_registry), "base registry")
        head_suites = load_registry(Path(args.registry), "registry")
        renames = load_renames(Path(args.map))
        superset_suites = load_supersets(Path(args.supersets))
        problems, checked, affected = run_checks(
            base_suites=base_suites,
            head_suites=head_suites,
            renames=renames,
            superset_suites=superset_suites,
            old_list=old_list,
            new_list=new_list,
            old_ignored=old_ignored,
            new_ignored=new_ignored,
            suite_filter=args.suite,
        )
    except UnusableInput as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    for problem in problems:
        print(problem)
    print(f"coverage: {checked} suites, {affected} affected")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
