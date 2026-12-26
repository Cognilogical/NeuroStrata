#!/usr/bin/env python3
"""Self-test for scripts/verify-suite-coverage.py (TDD red-first, spec item 4.2).

The script ships in the same commit as this file, so loading it fails until it
exists: that is the red. What the checks below pin, from
docs/superpowers/specs/2026-12-25-ladybug-m51-tooling-design.md 4.2, starts with
the command line it must accept:

    python3 -I scripts/verify-suite-coverage.py \\
      --old-list OLD --new-list NEW --old-ignored OLD_IGNORED --new-ignored NEW_IGNORED \\
      --base-registry BASE_REG.json --registry eval/registry.json \\
      --map MAP.json --supersets SUPERSETS.json [--suite NAME ...]

All eight inputs are required; `--suite` narrows the run to the suites named.
Every input is a file the run reads, never writes.

Selection. A command's positional tokens before `--` (minus
`cargo test --locked --bin neurostrata-mcp`) are its filters; `--exact` and
`--skip NAME` are read after `--`. A name is selected when a filter matches it
(equality under `--exact`, substring otherwise) and no skip value matches it as
a substring, as cargo does. A command without `--bin neurostrata-mcp` selects
nothing and is skipped, except that one naming a store test module is unusable
input. The same grammar is applied to the ignored list, so `.ignored` names are
selected from `--old-ignored` and `--new-ignored`.

Rules, per suite. The old runnable selection, mapped through the rename map,
must be a subset of the new runnable selection (`drop:` per name). Anything the
new selection gains on the mapped old one must be declared in
`supersets.suites[<suite>].tests` (`undeclared:`); a declared name that is not a
gain is `stale superset:`. The same three rules apply to ignored names via
`.ignored`. A suite absent from the supersets file is an error only when it has
a gain. Independently of selection, every suite and every command of the base
registry must still exist in the head registry: `suite removed: <name>` and
`command removed: <suite>: <command>`.

Exit 0 clean, 1 a rule failed, 2 unusable input (an unknown `--suite`, a missing
or malformed input file, a `--test` command naming a store module, a required
flag left off). The run ends with `coverage: <n> suites, <m> affected`, where
`<m>` counts the suites whose commands or selections changed.

The fixtures below build the eight inputs in a temporary directory. Test paths
carry cargo's `: test` suffix, which the list parse strips.
"""
import importlib.util
import json
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("verify-suite-coverage.py")
REPO_ROOT = Path(__file__).resolve().parents[1]
REGISTRY = REPO_ROOT / "eval/registry.json"

CHECKER = None


def load_checker():
    if not SCRIPT.is_file():
        raise FileNotFoundError(
            f"{SCRIPT} is missing: item 4.2 ships it with this self-test, and "
            "the self-test ships before the coverage run is wired"
        )
    spec = importlib.util.spec_from_file_location("verify_suite_coverage", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    # Before 3.15 a module looks itself up in sys.modules while it is still
    # executing, so it has to be registered first.
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def checker():
    global CHECKER
    if CHECKER is None:
        CHECKER = load_checker()
    return CHECKER


SUITE = "store-write-turn"
OLD_MODULE = "store::ladybug::tests::store_busy"
BUSY_READS_MODULE = "store::ladybug::tests::turn::busy_reads"
WRITE_DEADLINE_MODULE = "store::ladybug::tests::turn::write_deadline"

# The live suite splits 16 tests 10/6 across turn/busy_reads and
# turn/write_deadline; the six are the write half plus the turn-budget test.
BUSY_READS_LEAVES = (
    "store_busy_is_recoverable_in_under_five_seconds",
    "a_read_behind_a_held_turn_reports_busy_not_empty",
    "active_generations_behind_a_held_turn_report_busy",
    "mention_symbol_ids_behind_a_held_turn_report_busy",
    "shape_warnings_behind_a_held_turn_report_busy",
    "busy_detection_rejects_an_ordinary_error",
    "busy_detection_finds_a_wrapped_busy",
    "mention_symbol_ids_keep_their_cache_when_a_refresh_is_busy",
    "get_behind_a_held_turn_reports_busy_not_a_missing_row",
    "reads_recover_once_the_turn_is_released",
)
WRITE_DEADLINE_LEAVES = (
    "a_turn_wait_past_its_budget_returns_typed_store_busy",
    "write_with_deadline_behind_a_held_turn_reports_busy",
    "a_dispatched_write_marks_dirty_when_its_caller_is_cancelled",
    "a_write_error_after_mutation_keeps_the_dirty_flag",
    "a_write_cancelled_before_dispatch_neither_dispatches_nor_marks_dirty",
    "a_cancelled_write_leaves_the_turn_free_once_the_statement_ends",
)
ALL_LEAVES = BUSY_READS_LEAVES + WRITE_DEADLINE_LEAVES

IGNORED_LEAF = "a_held_turn_recovers_after_a_restart"
GAINED_LEAF = "busy_is_reported_through_the_read_cache"

BIN = "cargo test --locked --bin neurostrata-mcp"
BASE_BUSY = f"{BIN} {OLD_MODULE} -- --test-threads=1"
HEAD_BUSY_READS = f"{BIN} {BUSY_READS_MODULE} -- --test-threads=1"
HEAD_WRITE_DEADLINE = f"{BIN} {WRITE_DEADLINE_MODULE} -- --test-threads=1"
TEST_BIN = "cargo test --locked --test semantic_eval_metrics_test -- --test-threads=1"
TEST_BIN_STORE = (
    "cargo test --locked --test semantic_eval_metrics_test store::ladybug::tests -- --test-threads=1"
)

FLAG_ORDER = (
    "--old-list",
    "--new-list",
    "--old-ignored",
    "--new-ignored",
    "--base-registry",
    "--registry",
    "--map",
    "--supersets",
)


def old_path(leaf):
    return f"{OLD_MODULE}::{leaf}"


def new_path(leaf):
    module = BUSY_READS_MODULE if leaf in BUSY_READS_LEAVES else WRITE_DEADLINE_MODULE
    return f"{module}::{leaf}"


OLD_IGNORED_PATH = f"{OLD_MODULE}::{IGNORED_LEAF}"
NEW_IGNORED_PATH = f"{BUSY_READS_MODULE}::{IGNORED_LEAF}"
GAINED_PATH = f"{BUSY_READS_MODULE}::{GAINED_LEAF}"


def busy_renames():
    renames = {old_path(leaf): new_path(leaf) for leaf in ALL_LEAVES}
    renames[OLD_IGNORED_PATH] = NEW_IGNORED_PATH
    return renames


def listing(names):
    """A captured list: one `<path>: test` line per name, LF-terminated."""
    return "".join(f"{name}: test\n" for name in names)


def registry(suites):
    return {"version": 1, "suites": suites}


def suite(commands, tests, ignored=0):
    return {
        "commands": list(commands),
        "tests": list(tests),
        "thresholds": {"ignored": ignored},
    }


def output_of(result):
    return result.stdout + result.stderr


def messages(result, prefix):
    return [line for line in output_of(result).splitlines() if prefix in line]


def coverage_counts(result):
    match = re.search(
        r"^coverage: (\d+) suites, (\d+) affected$", output_of(result), re.MULTILINE
    )
    if match is None:
        return None
    return (int(match.group(1)), int(match.group(2)))


class World:
    """A throwaway directory holding the eight inputs the check reads."""

    def __init__(self, case):
        self.dir = Path(tempfile.mkdtemp(prefix="verify-suite-coverage-"))
        case.addCleanup(shutil.rmtree, self.dir, ignore_errors=True)
        self.flags = {}

    def _write(self, name, text):
        path = self.dir / name
        path.write_text(text, encoding="utf-8")
        return str(path)

    def _json(self, name, payload):
        return self._write(name, json.dumps(payload, indent=2) + "\n")

    def lists(self, old, new, old_ignored=(), new_ignored=()):
        self.flags["--old-list"] = self._write("old.txt", listing(old))
        self.flags["--new-list"] = self._write("new.txt", listing(new))
        self.flags["--old-ignored"] = self._write("old-ignored.txt", listing(old_ignored))
        self.flags["--new-ignored"] = self._write("new-ignored.txt", listing(new_ignored))
        return self

    def registries(self, base, head):
        self.flags["--base-registry"] = self._json("base-registry.json", base)
        self.flags["--registry"] = self._json("registry.json", head)
        return self

    def rename_map(self, renames, base_commit="675ca3eb"):
        payload = {
            "schema_version": 1,
            "base_commit": base_commit,
            "renames": renames,
        }
        self.flags["--map"] = self._json("map.json", payload)
        return self

    def supersets(self, suites):
        self.flags["--supersets"] = self._json(
            "supersets.json", {"schema_version": 1, "suites": suites}
        )
        return self

    def absent(self, *flags):
        for flag in flags:
            self.flags[flag] = str(self.dir / "absent.json")
        return self

    def without(self, *flags):
        for flag in flags:
            self.flags.pop(flag, None)
        return self

    def corrupt(self, flag, text):
        self.flags[flag] = self._write(f"corrupt{flag.replace('-', '_')}.json", text)
        return self

    def run(self, *extra):
        argv = [sys.executable, "-I", str(SCRIPT)]
        for flag in FLAG_ORDER:
            if flag in self.flags:
                argv.extend([flag, self.flags[flag]])
        argv.extend(extra)
        return subprocess.run(
            argv,
            cwd=str(self.dir),
            capture_output=True,
            text=True,
        )


def write_world(
    case,
    *,
    base_registry,
    head_registry,
    old,
    new,
    old_ignored=(),
    new_ignored=(),
    renames=None,
    supersets=None,
):
    world = World(case)
    world.lists(old, new, old_ignored, new_ignored)
    world.registries(base_registry, head_registry)
    world.rename_map(renames if renames is not None else {})
    world.supersets(supersets if supersets is not None else {})
    return world


class FixtureCase(unittest.TestCase):
    def setUp(self):
        # Loaded per test rather than once per module, so that while the script
        # is absent each test reports its own failure instead of the suite
        # collapsing into a single setUpModule error.
        self.checker = checker()

    def assertExit(self, result, expected):
        self.assertEqual(result.returncode, expected, output_of(result))

    def assertMentions(self, result, *needles):
        output = output_of(result)
        for needle in needles:
            self.assertIn(needle, output)

    def busy_world(
        self,
        *,
        base_commands=(BASE_BUSY,),
        head_commands=(HEAD_BUSY_READS, HEAD_WRITE_DEADLINE),
        new_missing=(),
        new_extra=(),
        old_ignored_kept=True,
        new_ignored_kept=True,
        supersets=None,
        head_suite=SUITE,
        extra_base_suites=None,
    ):
        old = [old_path(leaf) for leaf in ALL_LEAVES]
        new = [new_path(leaf) for leaf in ALL_LEAVES if leaf not in new_missing]
        new.extend(new_extra)
        old_ignored = [OLD_IGNORED_PATH] if old_ignored_kept else []
        new_ignored = [NEW_IGNORED_PATH] if new_ignored_kept else []
        base_suites = {
            SUITE: suite(base_commands, old + old_ignored, len(old_ignored)),
        }
        base_suites.update(extra_base_suites or {})
        return write_world(
            self,
            base_registry=registry(base_suites),
            head_registry=registry(
                {head_suite: suite(head_commands, new + new_ignored, len(new_ignored))}
            ),
            old=old,
            new=new,
            old_ignored=old_ignored,
            new_ignored=new_ignored,
            renames=busy_renames(),
            supersets=supersets,
        )

    def gain_world(self, *, skip=False, supersets=None):
        """A read-heavy suite whose head command also matches one new test.

        Both sides carry the same tail, including the skip, so that only the
        selection differs between them and not the shape of the command.
        """
        old = [old_path(leaf) for leaf in BUSY_READS_LEAVES]
        new = [new_path(leaf) for leaf in BUSY_READS_LEAVES] + [GAINED_PATH]
        tail = f"-- --skip {GAINED_LEAF} --test-threads=1" if skip else "-- --test-threads=1"
        return write_world(
            self,
            base_registry=registry({SUITE: suite([f"{BIN} {OLD_MODULE} {tail}"], old)}),
            head_registry=registry({SUITE: suite([f"{BIN} {BUSY_READS_MODULE} {tail}"], new)}),
            old=old,
            new=new,
            renames={old_path(leaf): new_path(leaf) for leaf in BUSY_READS_LEAVES},
            supersets=supersets,
        )


class CleanTree(FixtureCase):
    def test_an_identity_tree_passes_and_affects_no_suite(self):
        old = [old_path(leaf) for leaf in ALL_LEAVES]
        world = write_world(
            self,
            base_registry=registry({SUITE: suite([BASE_BUSY], old)}),
            head_registry=registry({SUITE: suite([BASE_BUSY], old)}),
            old=old,
            new=list(old),
        )
        result = world.run()
        self.assertExit(result, 0)
        self.assertEqual(coverage_counts(result), (1, 0), output_of(result))

    def test_a_suite_rewritten_to_its_two_split_filters_passes(self):
        world = self.busy_world()
        result = world.run()
        self.assertExit(result, 0)
        self.assertEqual(coverage_counts(result), (1, 1), output_of(result))

    def test_a_suite_absent_from_the_supersets_file_passes_when_it_gains_nothing(self):
        world = self.busy_world(supersets={})
        self.assertExit(world.run(), 0)


class Drops(FixtureCase):
    def test_omitting_the_write_deadline_filter_drops_its_six_tests(self):
        world = self.busy_world(head_commands=(HEAD_BUSY_READS,))
        result = world.run()
        self.assertExit(result, 1)
        drops = messages(result, "drop:")
        self.assertEqual(len(drops), 6, output_of(result))
        for leaf in WRITE_DEADLINE_LEAVES:
            self.assertTrue(
                any(leaf in line for line in drops),
                f"{leaf} is not named in a drop: line\n{output_of(result)}",
            )

    def test_a_new_list_missing_a_renamed_test_drops_it(self):
        missing = "active_generations_behind_a_held_turn_report_busy"
        world = self.busy_world(new_missing=(missing,))
        result = world.run()
        self.assertExit(result, 1)
        self.assertMentions(result, "drop:", missing)

    def test_an_exact_filter_whose_target_name_changed_drops_it(self):
        leaf = "reads_recover_once_the_turn_is_released"
        command = f"{BIN} {OLD_MODULE}::{leaf} -- --exact --test-threads=1"
        old = [old_path(name) for name in ALL_LEAVES]
        new = [new_path(name) for name in ALL_LEAVES]
        world = write_world(
            self,
            base_registry=registry({SUITE: suite([command], old)}),
            head_registry=registry({SUITE: suite([command], new)}),
            old=old,
            new=new,
            renames=busy_renames(),
        )
        result = world.run()
        self.assertExit(result, 1)
        self.assertMentions(result, "drop:", leaf)

    def test_an_exact_filter_selects_by_equality_and_not_by_substring(self):
        # A module path is a substring of every test under it, so under
        # equality it selects none of them and all sixteen are dropped.
        exact_module = f"{BIN} {BUSY_READS_MODULE} -- --exact --test-threads=1"
        world = self.busy_world(head_commands=(exact_module,))
        result = world.run()
        self.assertExit(result, 1)
        self.assertEqual(len(messages(result, "drop:")), 16, output_of(result))


class ExpectedTests(FixtureCase):
    def test_a_suite_still_expecting_an_old_name_fails(self):
        old = [old_path(leaf) for leaf in BUSY_READS_LEAVES]
        new = [new_path(leaf) for leaf in BUSY_READS_LEAVES]
        head = f"{BIN} {BUSY_READS_MODULE} -- --test-threads=1"
        world = write_world(
            self,
            base_registry=registry({SUITE: suite([BASE_BUSY], old)}),
            head_registry=registry({SUITE: suite([head], old[:1] + new[1:])}),
            old=old,
            new=new,
            old_ignored=[],
            new_ignored=[],
            renames=busy_renames(),
            supersets=None,
        )
        result = world.run()
        self.assertExit(result, 1)
        self.assertMentions(result, "stale expected test:", old[0])


class Supersets(FixtureCase):
    def test_a_broad_filter_that_gains_a_test_is_undeclared(self):
        world = self.gain_world()
        result = world.run()
        self.assertExit(result, 1)
        self.assertMentions(result, "undeclared:", GAINED_LEAF)

    def test_a_declared_excess_passes(self):
        world = self.gain_world(
            supersets={SUITE: {"tests": [GAINED_PATH], "ignored": []}}
        )
        result = world.run()
        self.assertExit(result, 0)

    def test_a_declared_name_that_is_not_an_excess_is_stale(self):
        declared = new_path("busy_detection_finds_a_wrapped_busy")
        world = self.busy_world(supersets={SUITE: {"tests": [declared]}})
        result = world.run()
        self.assertExit(result, 1)
        self.assertMentions(result, "stale superset:", declared)


class IgnoredNames(FixtureCase):
    def test_a_mapped_ignored_name_kept_at_head_passes(self):
        world = self.busy_world()
        self.assertExit(world.run(), 0)

    def test_a_mapped_ignored_name_missing_at_head_drops(self):
        world = self.busy_world(new_ignored_kept=False)
        result = world.run()
        self.assertExit(result, 1)
        # The spec says only that the drop rules reach ignored names via
        # `.ignored`; it does not fix the wording of that message.
        self.assertMentions(result, "drop", IGNORED_LEAF)


class Skips(FixtureCase):
    def test_a_skip_hiding_a_matched_name_selects_it_on_neither_side(self):
        self.assertExit(self.gain_world(skip=True).run(), 0)
        # The same tree without the skip gains the name, which proves the skip
        # was what hid it rather than the name being out of reach.
        result = self.gain_world(skip=False).run()
        self.assertExit(result, 1)
        self.assertMentions(result, "undeclared:", GAINED_LEAF)


class CommandGrammar(FixtureCase):
    def test_a_command_without_the_bin_target_is_skipped(self):
        world = self.busy_world(base_commands=(TEST_BIN,), head_commands=(TEST_BIN,))
        result = world.run()
        self.assertExit(result, 0)

    def test_a_command_without_the_bin_target_naming_a_store_module_is_unusable(self):
        world = self.busy_world(
            base_commands=(TEST_BIN_STORE,), head_commands=(TEST_BIN_STORE,)
        )
        self.assertExit(world.run(), 2)


class ShellSyntax(FixtureCase):
    def test_a_quoted_argument_reads_as_the_shell_reads_it(self):
        leaf = BUSY_READS_LEAVES[0]
        for quoted in (f"'{leaf}'", f'"{leaf}"'):
            with self.subTest(quoted=quoted):
                world = self.busy_world(
                    head_commands=(
                        f"{HEAD_BUSY_READS} --skip {quoted}",
                        HEAD_WRITE_DEADLINE,
                    )
                )
                result = world.run()
                self.assertExit(result, 1)
                self.assertMentions(result, "drop:", leaf)

    def test_syntax_the_shell_would_expand_or_chain_is_unusable(self):
        for tail, reason in (
            ("--skip $NAME", "shell syntax"),
            ("--skip `name`", "shell syntax"),
            ("&& true", "shell syntax"),
            ("; true", "shell syntax"),
            ("| cat", "shell syntax"),
            ("> log", "shell syntax"),
            ("# note", "shell syntax"),
            ("--skip store::*", "shell syntax"),
            ("--skip 'open", "cannot split command"),
        ):
            with self.subTest(tail=tail):
                command = f"{HEAD_BUSY_READS} {tail}"
                world = self.busy_world(head_commands=(command, HEAD_WRITE_DEADLINE))
                result = world.run()
                self.assertExit(result, 2)
                self.assertMentions(result, reason)

    def test_a_command_that_does_not_start_with_cargo_test_is_unusable(self):
        command = f"FILTER=x {HEAD_BUSY_READS}"
        world = self.busy_world(head_commands=(command, HEAD_WRITE_DEADLINE))
        result = world.run()
        self.assertExit(result, 2)
        self.assertMentions(result, "not a `cargo test` command")


class DivergentSpellings(FixtureCase):
    def test_a_cargo_side_skip_is_unusable_rather_than_read_as_a_filter(self):
        world = self.busy_world(
            head_commands=(f"{BIN} --skip {OLD_MODULE} -- --test-threads=1",)
        )
        self.assertExit(world.run(), 2)

    def test_a_filter_after_the_separator_is_unusable(self):
        world = self.busy_world(head_commands=(f"{BIN} -- {OLD_MODULE}",))
        self.assertExit(world.run(), 2)


class ExecutionFlags(FixtureCase):
    def test_a_flag_that_changes_what_runs_is_unusable(self):
        commands = {
            "--ignored": f"{HEAD_BUSY_READS} --ignored",
            "--include-ignored": f"{HEAD_BUSY_READS} --include-ignored",
            "--no-run": f"{BIN} --no-run {OLD_MODULE} -- --test-threads=1",
        }
        for flag, command in commands.items():
            with self.subTest(flag=flag):
                world = self.busy_world(head_commands=(command, HEAD_WRITE_DEADLINE))
                self.assertExit(world.run(), 2)


class HarnessSelection(FixtureCase):
    """What the test harness runs, for the three cases easy to read wrong."""

    def lost(self, base_command, head_command):
        world = write_world(
            self,
            base_registry=registry({SUITE: suite([base_command], ["m::alpha_two"])}),
            head_registry=registry({SUITE: suite([head_command], ["m::alpha_two"])}),
            old=["m::alpha", "m::alpha_two"],
            new=["m::alpha", "m::alpha_two"],
        )
        result = world.run()
        self.assertExit(result, 1)
        self.assertMentions(result, "drop:", "m::alpha_two")

    def test_under_exact_a_skip_is_exact_too(self):
        self.lost(
            f"{BIN} -- --exact --skip m::alpha --test-threads=1",
            f"{BIN} no_such_test -- --test-threads=1",
        )

    def test_a_command_without_a_filter_selects_every_test(self):
        self.lost(
            f"{BIN} -- --test-threads=1",
            f"{BIN} no_such_test -- --test-threads=1",
        )

    def test_a_command_naming_no_target_runs_the_binary_too(self):
        self.lost(
            "cargo test --locked -- --test-threads=1",
            "cargo test --locked no_such_test -- --test-threads=1",
        )


class RegistryShape(FixtureCase):
    def test_a_suite_missing_from_the_head_registry_is_reported(self):
        world = self.busy_world(head_suite="store-turn")
        result = world.run()
        self.assertExit(result, 1)
        self.assertMentions(result, "suite removed:", SUITE)

    def test_a_command_missing_from_the_head_suite_is_reported(self):
        kept = f"{BIN} {OLD_MODULE}::busy_detection -- --test-threads=1"
        # A distinct tail keeps this command's shape unique in its suite, so the
        # one the head lacks is unambiguous whichever way commands are paired.
        gone = f"{BIN} {OLD_MODULE}::absent_filter -- --exact --test-threads=1"
        rewritten = f"{BIN} {BUSY_READS_MODULE}::busy_detection -- --test-threads=1"
        old = [old_path(leaf) for leaf in ALL_LEAVES]
        new = [new_path(leaf) for leaf in ALL_LEAVES]
        world = write_world(
            self,
            base_registry=registry({SUITE: suite([kept, gone], old)}),
            head_registry=registry({SUITE: suite([rewritten], new)}),
            old=old,
            new=new,
            renames=busy_renames(),
        )
        result = world.run()
        self.assertExit(result, 1)
        self.assertMentions(result, "command removed:", SUITE, "absent_filter")
        # The command that survived kept its selection, so nothing dropped.
        self.assertEqual(messages(result, "drop:"), [], output_of(result))


class SuiteSelection(FixtureCase):
    def test_a_named_suite_narrows_the_run_to_that_suite(self):
        removed = suite([BASE_BUSY], [old_path(leaf) for leaf in ALL_LEAVES])
        world = self.busy_world(extra_base_suites={"turn-extra": removed})
        result = world.run()
        self.assertExit(result, 1)
        self.assertMentions(result, "suite removed:", "turn-extra")

        narrowed = world.run("--suite", SUITE)
        self.assertExit(narrowed, 0)


class UnusableInput(FixtureCase):
    def test_an_unknown_suite_name_is_unusable(self):
        world = self.busy_world()
        self.assertExit(world.run("--suite", "no-such-suite"), 2)

    def test_a_missing_base_registry_is_unusable(self):
        world = self.busy_world().absent("--base-registry")
        self.assertExit(world.run(), 2)

    def test_a_missing_old_list_is_unusable(self):
        world = self.busy_world().absent("--old-list")
        self.assertExit(world.run(), 2)

    def test_a_runnable_list_with_no_test_names_is_unusable(self):
        for flag in ("--old-list", "--new-list"):
            for captured in ("", "error[E0432]: unresolved import\n"):
                with self.subTest(flag=flag, captured=captured):
                    world = self.busy_world().corrupt(flag, captured)
                    result = world.run()
                    self.assertExit(result, 2)
                    self.assertMentions(result, "empty list")

    def test_a_malformed_head_registry_is_unusable(self):
        world = self.busy_world().corrupt("--registry", '{"version": 1, "suites": {')
        self.assertExit(world.run(), 2)

    def test_a_malformed_rename_map_is_unusable(self):
        world = self.busy_world().corrupt("--map", "not json at all\n")
        self.assertExit(world.run(), 2)

    def test_a_malformed_supersets_file_is_unusable(self):
        world = self.busy_world().corrupt("--supersets", "[]\n")
        self.assertExit(world.run(), 2)

    def test_a_required_flag_left_off_is_unusable(self):
        world = self.busy_world().without("--supersets")
        self.assertExit(world.run(), 2)


class RealRegistry(FixtureCase):
    def test_the_live_suite_still_holds_the_sixteen_tests_the_fixtures_split(self):
        suites = json.loads(REGISTRY.read_text(encoding="utf-8"))["suites"]
        live = suites[SUITE]
        for module in (BUSY_READS_MODULE, WRITE_DEADLINE_MODULE):
            self.assertIn(f"{BIN} {module} -- --test-threads=1", live["commands"])
        self.assertEqual({name.rsplit("::", 1)[1] for name in live["tests"]}, set(ALL_LEAVES))
        for name in live["tests"]:
            self.assertTrue(name.startswith("store::ladybug::tests::turn::"), name)


class CommandGrammarLimits(FixtureCase):
    """cargo accepts one TESTNAME; `=` forms only on value options."""

    def test_two_positional_filters_before_the_separator_are_unusable(self):
        command = f"{BIN} {OLD_MODULE} extra_filter -- --test-threads=1"
        world = self.busy_world(head_commands=(command, HEAD_WRITE_DEADLINE))
        result = world.run()
        self.assertExit(result, 2)
        self.assertMentions(result, "more than one positional filter")

    def test_equals_forms_of_flag_options_are_unusable(self):
        for tail in (
            f"--exact=true -- --test-threads=1",
            f"-- --exact=true",
            f"-- --nocapture=true",
            f"--locked=true --bin neurostrata-mcp {OLD_MODULE} -- --test-threads=1",
        ):
            with self.subTest(tail=tail):
                if tail.startswith("--locked"):
                    command = f"cargo test {tail}"
                else:
                    command = f"{BIN} {OLD_MODULE} {tail}" if "--exact=true --" in tail else f"{BIN} {OLD_MODULE} {tail}"
                world = self.busy_world(head_commands=(command, HEAD_WRITE_DEADLINE))
                result = world.run()
                self.assertExit(result, 2)

    def test_the_bin_equals_form_targets_the_binary(self):
        bin_eq = "cargo test --locked --bin=neurostrata-mcp"
        world = write_world(
            self,
            base_registry=registry(
                {SUITE: suite([f"{bin_eq} {OLD_MODULE} -- --test-threads=1"], [old_path(l) for l in ALL_LEAVES])}
            ),
            head_registry=registry(
                {
                    SUITE: suite(
                        [
                            f"{bin_eq} {BUSY_READS_MODULE} -- --test-threads=1",
                            f"{bin_eq} {WRITE_DEADLINE_MODULE} -- --test-threads=1",
                        ],
                        [new_path(l) for l in ALL_LEAVES],
                    )
                }
            ),
            old=[old_path(l) for l in ALL_LEAVES],
            new=[new_path(l) for l in ALL_LEAVES],
            renames=busy_renames(),
        )
        result = world.run()
        self.assertExit(result, 0)
        self.assertEqual(coverage_counts(result), (1, 1), output_of(result))

    def test_every_command_in_the_live_registry_parses(self):
        suites = json.loads(REGISTRY.read_text(encoding="utf-8"))["suites"]
        for name, suite in suites.items():
            for command in suite["commands"]:
                self.checker.parse_command(command)


class CommandRetentionAtEqualCount(FixtureCase):
    """A non-bin base command must be held verbatim whatever the counts."""

    def test_a_non_bin_base_command_dropped_at_equal_count_is_reported(self):
        old = [old_path(leaf) for leaf in ALL_LEAVES]
        new = [new_path(leaf) for leaf in ALL_LEAVES]
        world = write_world(
            self,
            base_registry=registry({SUITE: suite([TEST_BIN, BASE_BUSY], old)}),
            head_registry=registry(
                {SUITE: suite([HEAD_BUSY_READS, HEAD_WRITE_DEADLINE], new)}
            ),
            old=old,
            new=new,
            renames=busy_renames(),
        )
        result = world.run()
        self.assertExit(result, 1)
        self.assertMentions(result, "command removed:", SUITE, "semantic_eval_metrics_test")
        self.assertEqual(messages(result, "drop:"), [], output_of(result))


class IgnoredSupersets(FixtureCase):
    """The undeclared/stale-superset rules reach the ignored side too."""

    def extra_ignored_world(self, supersets=None):
        extra = f"{BUSY_READS_MODULE}::extra_ignored_leaf"
        old = [old_path(leaf) for leaf in ALL_LEAVES]
        new = [new_path(leaf) for leaf in ALL_LEAVES]
        return write_world(
            self,
            base_registry=registry(
                {SUITE: suite([BASE_BUSY], old + [OLD_IGNORED_PATH], 1)}
            ),
            head_registry=registry(
                {
                    SUITE: suite(
                        [HEAD_BUSY_READS, HEAD_WRITE_DEADLINE],
                        new + [NEW_IGNORED_PATH, extra],
                        2,
                    )
                }
            ),
            old=old,
            new=new,
            old_ignored=[OLD_IGNORED_PATH],
            new_ignored=[NEW_IGNORED_PATH, extra],
            renames=busy_renames(),
            supersets=supersets,
        ), extra

    def test_an_undeclared_ignored_gain_is_reported_and_passes_once_declared(self):
        world, extra = self.extra_ignored_world()
        result = world.run()
        self.assertExit(result, 1)
        self.assertMentions(result, "undeclared:", extra)

        declared, _ = self.extra_ignored_world(
            supersets={SUITE: {"tests": [], "ignored": [extra]}}
        )
        self.assertExit(declared.run(), 0)

    def test_a_stale_declared_ignored_name_is_reported(self):
        stale = f"{BUSY_READS_MODULE}::not_gained_ignored"
        world, _ = self.extra_ignored_world(
            supersets={SUITE: {"tests": [], "ignored": [stale]}}
        )
        result = world.run()
        self.assertExit(result, 1)
        self.assertMentions(result, "stale superset:", stale)


class StrictJsonInputs(FixtureCase):
    """Repeated keys and non-UTF-8 inputs are exit 2 without a traceback."""

    def assert_unusable(self, result):
        self.assertExit(result, 2)
        self.assertNotIn("Traceback", output_of(result))

    def rewrite_with_dup_key(self, world, flag):
        path = Path(world.flags[flag])
        text = path.read_text(encoding="utf-8")
        path.write_text(
            text.replace('"version": 1', '"version": 1, "version": 2', 1)
            if flag in ("--base-registry", "--registry")
            else text.replace('"renames": {', '"renames": {}, "renames": {', 1)
            if flag == "--map"
            else text.replace('"suites": {', '"suites": {}, "suites": {', 1),
            encoding="utf-8",
        )

    def test_a_repeated_key_in_a_registry_is_unusable(self):
        for flag in ("--base-registry", "--registry"):
            with self.subTest(flag=flag):
                world = self.busy_world()
                self.rewrite_with_dup_key(world, flag)
                self.assert_unusable(world.run())

    def test_a_repeated_key_in_the_map_is_unusable(self):
        world = self.busy_world()
        self.rewrite_with_dup_key(world, "--map")
        self.assert_unusable(world.run())

    def test_a_repeated_key_in_the_supersets_is_unusable(self):
        world = self.busy_world()
        self.rewrite_with_dup_key(world, "--supersets")
        self.assert_unusable(world.run())

    def test_a_non_utf8_map_is_unusable_without_a_traceback(self):
        world = self.busy_world()
        Path(world.flags["--map"]).write_bytes(b'{"schema_version": 1, "renames": {"a": "\xff"}}')
        self.assert_unusable(world.run())

    def test_a_non_utf8_list_is_unusable_without_a_traceback(self):
        world = self.busy_world()
        Path(world.flags["--old-list"]).write_bytes(b"m::alpha: test\n\xff\n")
        self.assert_unusable(world.run())


if __name__ == "__main__":
    unittest.main()
