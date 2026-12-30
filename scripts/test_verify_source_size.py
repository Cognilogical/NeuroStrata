#!/usr/bin/env python3
"""Fixture tests for scripts/verify-source-size.py (TDD red-first).

Builds throwaway git repositories in temporary directories and runs the
checker against them, so the ratchet contract in
docs/superpowers/specs/2026-12-25-source-size-ratchet-design.md is exercised
end to end: which files are measured, how lines are counted, what a baseline
may and may not do, and every fail-closed path.

Exit-code contract: 0 pass, 1 size violation, 2 fail-closed error.
"""
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("verify-source-size.py")

CEILING = 4500


class CheckerTestCase(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name) / "repo"
        self.repo.mkdir()
        self.baseline = self.repo / "baseline.tsv"
        self.git("init", "-q")
        self.git("config", "user.email", "fixture@example.invalid")
        self.git("config", "user.name", "fixture")

    # -- fixture helpers ---------------------------------------------------

    def git(self, *args):
        subprocess.run(
            ["git", *args], cwd=self.repo, check=True, capture_output=True, text=True
        )

    def write(self, rel, n, final_newline=True):
        """Write a tracked-later file of n physical lines under the repo."""
        p = self.repo / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        text = "x\n" * n
        if not final_newline:
            text = text[:-1] if text.endswith("\n") else text
        p.write_text(text)
        return p

    def track(self, *rels):
        self.git("add", "--", *rels)

    def write_baseline(self, entries):
        self.baseline.write_text(
            "".join(f"{path}\t{size}\n" for path, size in entries)
        )
        self.track("baseline.tsv")

    def commit(self, message):
        self.git("commit", "-q", "-m", message)

    def commit_all(self, message):
        self.git("add", "-A")
        self.commit(message)

    def invoke(self, *args):
        self.assertTrue(SCRIPT.is_file(), f"the gate is missing: {SCRIPT}")
        return subprocess.run(
            [sys.executable, "-I", str(SCRIPT), *args],
            capture_output=True,
            text=True,
        )

    def check(self, mode=None, base_ref=None, baseline=None):
        if baseline is None:
            # A missing baseline file is exit 2 (spec section 5), so a test
            # that wrote none runs against an empty default.
            if not self.baseline.exists():
                self.baseline.write_text("")
            baseline = self.baseline
        args = []
        if mode is not None:
            args.append(mode)
        args += [
            "--root",
            str(self.repo),
            "--baseline",
            str(baseline if baseline is not None else self.baseline),
        ]
        if base_ref is not None:
            args += ["--base-ref", base_ref]
        return self.invoke(*args)

    def output(self, result):
        return result.stdout + result.stderr

    def assertPass(self, result):
        self.assertEqual(
            result.returncode, 0, f"expected pass, got:\n{self.output(result)}"
        )

    def assertSizeViolation(self, result):
        self.assertEqual(
            result.returncode, 1, f"expected violation, got:\n{self.output(result)}"
        )

    def assertFailClosed(self, result):
        self.assertEqual(
            result.returncode, 2, f"expected fail-closed, got:\n{self.output(result)}"
        )

    # -- the checker exists (red until it does) ----------------------------

    def test_gate_is_present(self):
        self.assertTrue(SCRIPT.is_file(), f"the gate is missing: {SCRIPT}")

    # -- rules 1 and 2 of the spec: new and grown oversize files fail ------

    def test_new_file_at_ceiling_fails(self):
        self.write("src/new_thing.rs", CEILING)
        self.track("src/new_thing.rs")
        result = self.check()
        self.assertSizeViolation(result)
        self.assertIn("src/new_thing.rs", self.output(result))

    def test_file_below_ceiling_passes(self):
        self.write("src/small.rs", CEILING - 1)
        self.track("src/small.rs")
        self.assertPass(self.check())

    def test_listed_file_at_recorded_size_passes(self):
        self.write("src/listed.rs", CEILING)
        self.track("src/listed.rs")
        self.write_baseline([("src/listed.rs", CEILING)])
        self.assertPass(self.check())

    def test_listed_file_growth_fails(self):
        self.write("src/listed.rs", CEILING + 1)
        self.track("src/listed.rs")
        self.write_baseline([("src/listed.rs", CEILING)])
        result = self.check()
        self.assertSizeViolation(result)
        self.assertIn("src/listed.rs", self.output(result))

    # -- baseline rows are caps: headroom under a row is allowed ------------

    def test_ceiling_is_4500_lines(self):
        self.write("src/under.rs", 4499)
        self.track("src/under.rs")
        self.assertPass(self.check())
        self.write("src/at.rs", 4500)
        self.track("src/at.rs")
        self.assertSizeViolation(self.check())

    def test_listed_file_under_its_limit_passes_quietly(self):
        self.write("src/listed.rs", CEILING - 500)
        self.track("src/listed.rs")
        self.write_baseline([("src/listed.rs", CEILING)])
        result = self.check()
        self.assertPass(result)
        self.assertNotIn("lower", self.output(result).lower())

    def test_shrink_without_lowering_the_row_passes_ci_mode(self):
        self.write("src/listed.rs", CEILING)
        self.write_baseline([("src/listed.rs", CEILING)])
        self.commit_all("base")
        self.write("src/listed.rs", CEILING - 500)
        self.commit_all("shrink, limit kept")
        self.assertPass(self.check(mode="ci", base_ref="HEAD~1"))

    def test_listed_file_may_grow_up_to_its_limit_but_not_past_it(self):
        self.write("src/listed.rs", CEILING)
        self.write_baseline([("src/listed.rs", CEILING + 100)])
        self.commit_all("base")
        self.write("src/listed.rs", CEILING + 100)
        self.commit_all("grow to the limit")
        self.assertPass(self.check(mode="ci", base_ref="HEAD~1"))
        self.write("src/listed.rs", CEILING + 101)
        self.commit_all("grow past the limit")
        self.assertSizeViolation(self.check(mode="ci", base_ref="HEAD~1"))

    # -- rule 4: stale rows -------------------------------------------------

    def test_stale_row_for_deleted_file_fails(self):
        self.write("src/gone.rs", 10)
        self.track("src/gone.rs")
        self.write_baseline([("src/gone.rs", CEILING)])
        self.git("rm", "-q", "--cached", "src/gone.rs")
        (self.repo / "src/gone.rs").unlink()
        result = self.check()
        self.assertSizeViolation(result)
        self.assertIn("src/gone.rs", self.output(result))

    # -- rule 6: ci mode against the merge-base baseline ------------------

    def test_ci_mode_blocks_baseline_raise(self):
        self.write("src/listed.rs", CEILING)
        self.write_baseline([("src/listed.rs", CEILING)])
        self.commit_all("base")
        # The same change pads its own baseline row to buy future headroom.
        self.write_baseline([("src/listed.rs", 10 * CEILING)])
        self.commit_all("pad the baseline")
        result = self.check(mode="ci", base_ref="HEAD~1")
        self.assertSizeViolation(result)
        self.assertIn("src/listed.rs", self.output(result))

    def test_ci_mode_allows_unchanged_baseline(self):
        self.write("src/listed.rs", CEILING)
        self.write_baseline([("src/listed.rs", CEILING)])
        self.commit_all("base")
        self.assertPass(self.check(mode="ci", base_ref="HEAD"))

    def test_first_pull_request_has_no_baseline_at_merge_base(self):
        # The ratchet's introduction pull request: the merge base has no
        # baseline file, so ci mode reads the base baseline as empty instead
        # of failing closed, and seeding today's rows is allowed.
        self.write("src/listed.rs", CEILING)
        self.track("src/listed.rs")
        self.commit_all("base, no baseline yet")
        self.write_baseline([("src/listed.rs", CEILING)])
        self.commit_all("introduce the baseline")
        self.assertPass(self.check(mode="ci", base_ref="HEAD~1"))

    def test_ci_mode_blocks_a_new_baseline_row(self):
        # Listing a new oversize file must not be a way around rule 1.
        self.write("src/small.rs", 10)
        self.track("src/small.rs")
        self.write_baseline([])
        self.commit_all("base")
        self.write("src/huge.rs", CEILING + 2000)
        self.track("src/huge.rs")
        self.write_baseline([("src/huge.rs", CEILING + 2000)])
        self.commit_all("list it")
        result = self.check(mode="ci", base_ref="HEAD~1")
        self.assertSizeViolation(result)
        self.assertIn("src/huge.rs", self.output(result))

    def test_one_removed_row_covers_only_one_new_row(self):
        self.write("src/old.rs", CEILING)
        self.track("src/old.rs")
        self.write_baseline([("src/old.rs", CEILING)])
        self.commit_all("base")
        self.git("mv", "src/old.rs", "src/new_a.rs")
        self.write("src/new_b.rs", CEILING)
        self.track("src/new_b.rs")
        self.write_baseline([("src/new_a.rs", CEILING), ("src/new_b.rs", CEILING)])
        self.commit_all("rename and add")
        self.assertSizeViolation(self.check(mode="ci", base_ref="HEAD~1"))

    def test_shrunk_row_removal_does_not_free_slot_for_new_oversize_file(self):
        # A file that shrank below the ceiling is no longer a baseline row, but
        # it is still a tracked source file: its removed row must not cover an
        # unrelated new oversize file (review #1017, item 1).
        self.write("src/big.rs", CEILING + 2000)
        self.track("src/big.rs")
        self.write_baseline([("src/big.rs", CEILING + 2000)])
        self.commit_all("base")
        self.write("src/big.rs", CEILING - 1000)
        self.write("src/brandnew.rs", CEILING + 1999)
        self.track("src/brandnew.rs")
        self.write_baseline([("src/brandnew.rs", CEILING + 1999)])
        self.commit_all("shrink old row away, add unrelated new file")
        result = self.check(mode="ci", base_ref="HEAD~1")
        self.assertSizeViolation(result)
        self.assertIn("src/brandnew.rs", self.output(result))

    def test_unknown_base_ref_fails_closed(self):
        self.write("src/small.rs", 10)
        self.track("src/small.rs")
        self.write_baseline([])
        self.commit_all("base")
        self.assertFailClosed(self.check(mode="ci", base_ref="no-such-ref"))

    # -- what is measured (spec section 3) ----------------------------------

    def test_vendor_and_dist_directories_are_exempt(self):
        self.write("plugins/x/dist/bundle.js", CEILING + 1000)
        self.track("plugins/x/dist/bundle.js")
        self.assertPass(self.check())

    def test_other_dist_and_vendor_directories_are_measured(self):
        for rel in ("src/dist/engine.rs", "src/vendor/thing.rs", "dist/bundle.js"):
            self.write(rel, CEILING)
            self.track(rel)
        result = self.check()
        self.assertSizeViolation(result)
        for rel in ("src/dist/engine.rs", "src/vendor/thing.rs", "dist/bundle.js"):
            self.assertIn(rel, self.output(result))

    def test_uppercase_suffix_hooks_and_script_types_are_measured(self):
        rels = ("src/BIG.RS", "scripts/hooks/pre-commit", "tools/run.ps1", "src/a.tsx", "src/a.jsx")
        for rel in rels:
            self.write(rel, CEILING)
            self.track(rel)
        result = self.check()
        self.assertSizeViolation(result)
        for rel in rels:
            self.assertIn(rel, self.output(result))

    def test_new_row_cannot_bank_headroom(self):
        self.write("src/old.rs", CEILING + 1000)
        self.track("src/old.rs")
        self.write_baseline([("src/old.rs", CEILING + 1000)])
        self.commit_all("base")
        self.git("rm", "-q", "src/old.rs")
        self.write("src/fresh.rs", 5)
        self.track("src/fresh.rs")
        self.write_baseline([("src/fresh.rs", CEILING + 1000)])
        self.commit_all("bank a row")
        self.assertSizeViolation(self.check(mode="ci", base_ref="HEAD~1"))

    def test_non_source_extensions_are_not_measured(self):
        self.write("data/big.json", CEILING + 1000)
        self.write("docs/style.css", CEILING + 1000)
        self.track("data/big.json", "docs/style.css")
        self.assertPass(self.check())

    def test_symlink_is_skipped_but_target_still_measured(self):
        self.write("src/real.rs", CEILING + 500)
        self.track("src/real.rs")
        os.symlink("real.rs", self.repo / "src/link.rs")
        self.track("src/link.rs")
        result = self.check()
        self.assertSizeViolation(result)
        out = self.output(result)
        self.assertIn("src/real.rs", out)
        self.assertNotIn("src/link.rs", out)

    def test_final_partial_line_counts(self):
        # 4499 newline bytes plus one unterminated line is 4500 lines.
        self.write("src/partial.rs", CEILING, final_newline=False)
        self.track("src/partial.rs")
        result = self.check()
        self.assertSizeViolation(result)
        self.assertIn("src/partial.rs", self.output(result))

    # -- renames -------------------------------------------------------------

    def test_rename_requires_baseline_update(self):
        self.write("src/old_name.rs", CEILING)
        self.track("src/old_name.rs")
        self.write_baseline([("src/old_name.rs", CEILING)])
        self.commit_all("base")
        self.git("mv", "src/old_name.rs", "src/new_name.rs")
        result = self.check(mode="ci", base_ref="HEAD")
        self.assertSizeViolation(result)
        self.assertIn("src/old_name.rs", self.output(result))
        self.assertIn("src/new_name.rs", self.output(result))
        # Moving the row at the same recorded size repairs it.
        self.write_baseline([("src/new_name.rs", CEILING)])
        self.commit_all("move the row")
        self.assertPass(self.check(mode="ci", base_ref="HEAD~1"))

    # -- fail-closed behaviour (spec section 5) ------------------------------

    def test_unreadable_source_fails_closed(self):
        p = self.write("src/locked.rs", 10)
        self.track("src/locked.rs")
        p.chmod(0o000)
        self.addCleanup(lambda: p.chmod(0o644))
        result = self.check()
        self.assertFailClosed(result)
        self.assertIn("src/locked.rs", self.output(result))

    def test_tracked_source_missing_on_disk_fails_closed(self):
        self.write("src/vanished.rs", 10)
        self.track("src/vanished.rs")
        (self.repo / "src/vanished.rs").unlink()
        result = self.check()
        self.assertFailClosed(result)
        self.assertIn("src/vanished.rs", self.output(result))

    def test_missing_baseline_file_fails_closed(self):
        self.write("src/small.rs", 10)
        self.track("src/small.rs")
        self.assertFailClosed(self.check(baseline=self.repo / "nope.tsv"))

    def test_root_that_is_not_a_repository_fails_closed(self):
        plain = tempfile.mkdtemp()
        self.addCleanup(lambda: subprocess.run(["rm", "-rf", plain]))
        self.baseline.write_text("")
        self.assertFailClosed(
            self.invoke(
                "--root",
                str(plain),
                "--baseline",
                str(self.baseline),
            )
        )

    def test_malformed_baseline_rows_fail_closed(self):
        self.write("src/a.rs", 10)
        self.track("src/a.rs")
        cases = {
            "missing size": "src/a.rs\n",
            "non-integer size": "src/a.rs\tmany\n",
            "zero size": "src/a.rs\t0\n",
            "negative size": "src/a.rs\t-1\n",
            "duplicate row": "src/a.rs\t10\nsrc/a.rs\t10\n",
            "absolute path": "/etc/passwd\t3000\n",
            "escaping path": "../outside.rs\t3000\n",
            "unsorted rows": "src/b.rs\t10\nsrc/a.rs\t10\n",
        }
        for label, text in cases.items():
            with self.subTest(case=label):
                self.baseline.write_text(text)
                self.assertFailClosed(self.check())

    def test_missing_required_flags_fail_closed(self):
        result = self.invoke("--root", str(self.repo))
        self.assertFailClosed(result)

    def test_empty_baseline_passes_small_tree(self):
        self.write("src/small.rs", 10)
        self.track("src/small.rs")
        self.write_baseline([])
        self.assertPass(self.check())


REPO_ROOT = Path(__file__).resolve().parent.parent
CI_YML = REPO_ROOT / ".github" / "workflows" / "ci.yml"


def _extract_job_block(text, job_id):
    """Return the lines of the top-level `  <job_id>:` block in ci.yml."""
    lines = text.splitlines()
    start = None
    for i, line in enumerate(lines):
        if line == f"  {job_id}:":
            start = i
            break
    if start is None:
        return ""
    block = [lines[start]]
    for line in lines[start + 1:]:
        # Stop ONLY at the next top-level job key (2-space indent, key: value).
        # A 2-space `#` comment inside the job must NOT truncate the block.
        if re.match(r"^  [A-Za-z0-9_-]+:", line):
            break
        block.append(line)
    return "\n".join(block)


def _extract_step_block(job_block, step_name):
    """Return the lines of the `      - name: <step_name>` step in a job block."""
    lines = job_block.splitlines()
    target = f"      - name: {step_name}"
    start = None
    for i, line in enumerate(lines):
        if line == target:
            start = i
            break
    if start is None:
        return ""
    block = [lines[start]]
    for line in lines[start + 1:]:
        if line.startswith("      - name:"):
            break
        block.append(line)
    return "\n".join(block)


def _assert_if_before_run(testcase, step_block, if_line, run_substr, label):
    """Assert the exact `if:` line exists in the step and precedes the run line."""
    testcase.assertRegex(
        step_block,
        r"(?m)^" + re.escape(if_line) + r"$",
        f"{label} missing exact guard line: {if_line.strip()}",
    )
    lines = step_block.splitlines()
    if_idx = lines.index(if_line)
    run_idx = next(
        (i for i, l in enumerate(lines) if run_substr in l), None
    )
    testcase.assertIsNotNone(run_idx, f"{label} missing run line containing: {run_substr}")
    testcase.assertLess(
        if_idx, run_idx, f"{label}: if: guard must precede the run: line"
    )


class CiWorkflowWiringTestCase(unittest.TestCase):
    """The dedicated source-size-ratchet job contract (governance spec section 2)."""

    def setUp(self):
        self.assertTrue(CI_YML.is_file(), f"ci.yml not found: {CI_YML}")
        self.text = CI_YML.read_text(encoding="utf-8")

    # -- shared production assertion helpers --------------------------------
    # Single source of truth for the wiring regexes. Both the positive
    # contract tests and the mutant-rejection test call these exact methods,
    # so a regex literal can never drift between them.

    def _non_comment_lines(self, block):
        """Return the lines of block with comment lines stripped."""
        return [line for line in block.splitlines() if not line.lstrip().startswith("#")]

    def _assert_no_continue_on_error_key(self, block):
        """Reject ANY continue-on-error key (quoted, spaced, or flow YAML
        included), so `"continue-on-error": true`,
        `continue-on-error : true`, `{ name: x, continue-on-error: true }`,
        or `continue-on-error: ${{ true }}` all fail. See #1022."""
        self.assertNotRegex(
            block, r"""continue-on-error["']?\s*:""",
            "source-size-ratchet job must not contain any continue-on-error key",
        )

    def _assert_no_defaults_key(self, block):
        """Reject ANY defaults: key on the job (plain, quoted, spaced, flow
        YAML, or dash-prefixed sequence-item), so a job-level
        `defaults: run: shell: "true {0"}` bypass fails. See #1026."""
        self.assertNotRegex(
            "\n".join(self._non_comment_lines(block)),
            r"""(?m)(?:^\s*(?:-\s+)?|[{,]\s*)["']?defaults["']?\s*:""",
            "source-size-ratchet job must not contain any defaults key",
        )

    def _assert_no_yaml_indirection(self, block):
        """Reject YAML explicit keys (`? key` / `: value`), anchors (`&a`),
        aliases (`*a`), tags (`!str`), and merge keys (`<<:`). These
        indirection mechanisms can smuggle bypass keys past line-anchored
        regex checks. Must NOT false-match `!=` in
        `github.event_name != 'pull_request'`."""
        self.assertNotRegex(
            "\n".join(self._non_comment_lines(block)),
            r"(?m)(?:^\s*(?:\?(?:\s|$)|:(?:\s|$)|<<\s*:)|(?:^|[\s,{])(?:[&*][A-Za-z0-9_-]+|![A-Za-z0-9_!<>-]+))",
            "source-size-ratchet job must not contain YAML indirection "
            "(explicit keys, anchors, aliases, tags, or merge keys)",
        )

    def _assert_only_expected_if_keys(self, block):
        """The only if: keys allowed in the job are the two expected event
        guards on the check steps. Any extra if: (on the job, on Checkout,
        on a self-test step, a duplicate, a flow-YAML mid-line key like
        `- { name: x, if: false }`, or a dash-prefixed sequence-item key
        like `      - if: false`) fails. See #1026."""
        if_lines = [
            line for line in self._non_comment_lines(block)
            if re.search(r"""(?:^\s*(?:-\s+)?|[{,]\s*)["']?if["']?\s*:""", line)
        ]
        self.assertEqual(
            if_lines,
            ["        if: github.event_name == 'pull_request'",
             "        if: github.event_name != 'pull_request'"],
            "source-size-ratchet job must have exactly the 2 expected if: guards",
        )

    def _assert_all_run_steps_use_bash_shell(self, block):
        """Every shell: key line in the job must be exactly
        `        shell: bash` (4 occurrences), every run: key line must be
        exactly one of the 4 expected run: lines (no duplicate `run: true`),
        each run step must carry `shell: bash` and its exact anchored run:
        line, and both self-test steps must be unconditional (no if: key).
        Flow-YAML mid-line keys and dash-prefixed sequence-item keys are
        caught via re.search. See #1026."""
        shell_lines = [
            line for line in self._non_comment_lines(block)
            if re.search(r"""(?:^\s*(?:-\s+)?|[{,]\s*)["']?shell["']?\s*:""", line)
        ]
        self.assertEqual(
            shell_lines, ["        shell: bash"] * 4,
            "source-size-ratchet job must have exactly 4 '        shell: bash' lines",
        )
        # Enforce exactly the 4 expected run: key lines, in order.
        # A duplicate `run: true` or any extra/missing run: key fails.
        run_lines = [
            line for line in self._non_comment_lines(block)
            if re.search(r"""(?:^\s*(?:-\s+)?|[{,]\s*)["']?run["']?\s*:""", line)
        ]
        self.assertEqual(
            run_lines,
            [
                "        run: python3 -I scripts/test_verify_source_size.py",
                "        run: python3 -I scripts/classify-ratchet-prs.py --self-test",
                '        run: python3 -I scripts/verify-source-size.py ci --root . --baseline docs/features-api/source-size-baseline.tsv --base-ref "origin/$BASE_REF"',
                "        run: python3 -I scripts/verify-source-size.py --root . --baseline docs/features-api/source-size-baseline.tsv",
            ],
            "source-size-ratchet job must have exactly the 4 expected run: lines",
        )
        expected = [
            ("Source size ratchet self-test",
             r"(?m)^        run: python3 -I scripts/test_verify_source_size\.py$"),
            ("Source size ratchet classifier self-test",
             r"(?m)^        run: python3 -I scripts/classify-ratchet-prs\.py --self-test$"),
            ("Source size ratchet check",
             r'(?m)^        run: python3 -I scripts/verify-source-size\.py ci --root \. --baseline docs/features-api/source-size-baseline\.tsv --base-ref "origin/\$BASE_REF"$'),
            ("Source size ratchet check (no base)",
             r"(?m)^        run: python3 -I scripts/verify-source-size\.py --root \. --baseline docs/features-api/source-size-baseline\.tsv$"),
        ]
        for step_name, run_pattern in expected:
            step = _extract_step_block(block, step_name)
            self.assertTrue(step, f"could not extract '{step_name}' step")
            self.assertRegex(
                step, r"(?m)^        shell: bash$",
                f"'{step_name}' step missing 'shell: bash'",
            )
            self.assertRegex(
                step, run_pattern,
                f"'{step_name}' step missing exact anchored run line",
            )
        for step_name in ("Source size ratchet self-test",
                          "Source size ratchet classifier self-test"):
            step = _extract_step_block(block, step_name)
            self.assertNotRegex(
                step, r"""(?m)^\s*["']?if["']?\s*:""",
                f"'{step_name}' step must be unconditional (no if:)",
            )

    def _assert_classifier_step_valid(self, block):
        """The classifier self-test step must exist with its exact run
        line, `shell: bash`, and no `if:` guard. Delegates to the shared
        all-run-steps assertion (zero duplicated regexes)."""
        self._assert_all_run_steps_use_bash_shell(block)

    def _mutant_text(self, anchor, mutant_line):
        """Return a copy of self.text with mutant_line injected immediately
        after the first line exactly equal to anchor."""
        lines = self.text.splitlines()
        for i, line in enumerate(lines):
            if line == anchor:
                lines.insert(i + 1, mutant_line)
                return "\n".join(lines) + "\n"
        raise AssertionError(f"mutant anchor line not found in ci.yml: {anchor!r}")

    def _replace_in_step(self, step_name, old, new):
        """Return a copy of self.text with `old` replaced by `new` inside the
        named step block of the source-size-ratchet job (first occurrence)."""
        block = _extract_job_block(self.text, "source-size-ratchet")
        step = _extract_step_block(block, step_name)
        if not step:
            raise AssertionError(f"step not found: {step_name!r}")
        if old not in step:
            raise AssertionError(f"{old!r} not found in step {step_name!r}")
        new_step = step.replace(old, new, 1)
        return self.text.replace(step, new_step, 1)

    def _remove_line_in_step(self, step_name, line):
        """Return a copy of self.text with the exact `line` removed from the
        named step block of the source-size-ratchet job."""
        block = _extract_job_block(self.text, "source-size-ratchet")
        step = _extract_step_block(block, step_name)
        if not step:
            raise AssertionError(f"step not found: {step_name!r}")
        lines = step.splitlines()
        if line not in lines:
            raise AssertionError(f"{line!r} not found in step {step_name!r}")
        lines.remove(line)
        new_step = "\n".join(lines)
        return self.text.replace(step, new_step, 1)

    def test_ci_workflow_has_dedicated_source_size_ratchet_job(self):
        # Top-level job exists
        self.assertIn("\n  source-size-ratchet:", self.text,
                      "no top-level 'source-size-ratchet:' job in ci.yml")
        block = _extract_job_block(self.text, "source-size-ratchet")
        self.assertTrue(block, "could not extract source-size-ratchet job block")

        # Job name is exactly source-size-ratchet (becomes the ruleset context)
        self.assertRegex(block, r"(?m)^    name: source-size-ratchet$",
                         "job missing exact '    name: source-size-ratchet' line")

        # SHA-pinned checkout with fetch-depth: 0
        self.assertIn("actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1", block,
                      "job missing SHA-pinned actions/checkout")
        self.assertIn("fetch-depth: 0", block,
                      "job missing 'fetch-depth: 0'")

        # Self-test step
        self.assertIn("python3 -I scripts/test_verify_source_size.py", block,
                      "job missing self-test step")

        # PR ci check step: exact if: guard before run:, env BASE_REF, "origin/$BASE_REF"
        pr_step = _extract_step_block(block, "Source size ratchet check")
        self.assertTrue(pr_step, "could not extract 'Source size ratchet check' step")
        _assert_if_before_run(
            self, pr_step,
            "        if: github.event_name == 'pull_request'",
            "verify-source-size.py ci",
            "PR check step",
        )
        self.assertIn("          BASE_REF: ${{ github.event.pull_request.base.ref }}",
                      pr_step,
                      "PR check step missing 'BASE_REF: ${{ github.event.pull_request.base.ref }}' env")
        self.assertIn('--base-ref "origin/$BASE_REF"', pr_step,
                      "PR check step must pass --base-ref \"origin/$BASE_REF\"")

        # Push no-base step: exact if: guard before run:. The exact run: line
        # is already enforced by _assert_all_run_steps_use_bash_shell.
        no_base_step = _extract_step_block(block, "Source size ratchet check (no base)")
        self.assertTrue(no_base_step,
                        "could not extract 'Source size ratchet check (no base)' step")
        _assert_if_before_run(
            self, no_base_step,
            "        if: github.event_name != 'pull_request'",
            "verify-source-size.py --root",
            "no-base step",
        )

        # Shared production helpers — single source of truth for every wiring
        # regex. The same methods are called by the mutant-rejection tests.
        # See #1022 and #1026.
        self._assert_no_continue_on_error_key(block)
        self._assert_no_defaults_key(block)
        self._assert_no_yaml_indirection(block)
        self._assert_only_expected_if_keys(block)
        self._assert_all_run_steps_use_bash_shell(block)

    def test_ci_workflow_has_classifier_self_test_step(self):
        """The classifier self-test step must exist with its exact run line."""
        block = _extract_job_block(self.text, "source-size-ratchet")
        self.assertTrue(block, "could not extract source-size-ratchet job block")
        self._assert_classifier_step_valid(block)

    def test_ci_workflow_rejects_continue_on_error_and_if_mutants(self):
        """Mutant regression: injecting any continue-on-error key into the
        source-size-ratchet job, or any if: guard into the classifier self-test
        step, must make the SAME production assertion code used by the positive
        contract tests raise AssertionError. See #1022."""
        job_anchor = "      - name: Source size ratchet self-test"
        step_anchor = "      - name: Source size ratchet classifier self-test"

        # continue-on-error mutants injected into the source-size-ratchet job
        coe_mutants = [
            "        continue-on-error: true",
            '        "continue-on-error": true',
            "        continue-on-error : true",
            "        { name: x, continue-on-error: true }",
            "        continue-on-error: ${{ true }}",
            "        'continue-on-error': false",
        ]
        for mutant in coe_mutants:
            with self.subTest(mutant=mutant):
                mutated = self._mutant_text(job_anchor, mutant)
                block = _extract_job_block(mutated, "source-size-ratchet")
                self.assertTrue(block, "could not extract job block from mutant")
                with self.assertRaises(AssertionError):
                    self._assert_no_continue_on_error_key(block)

        # if: mutants injected into the classifier self-test step
        if_mutants = [
            "        if: false",
            "        if: github.event_name == 'pull_request'",
            '        "if": false',
            "        if : false",
        ]
        for mutant in if_mutants:
            with self.subTest(mutant=mutant):
                mutated = self._mutant_text(step_anchor, mutant)
                block = _extract_job_block(mutated, "source-size-ratchet")
                self.assertTrue(block, "could not extract job block from mutant")
                with self.assertRaises(AssertionError):
                    self._assert_classifier_step_valid(block)

    def test_ci_workflow_rejects_inner_comment_truncation_mutants(self):
        """A 2-space `#` comment inside the job must NOT truncate job-block
        extraction: bypass keys hidden after such a comment must still land
        in the extracted block and be caught by the same production assertion
        helpers. See #1026."""
        anchor = "      - name: Source size ratchet self-test"

        with self.subTest(mutant="inner-comment-continue-on-error"):
            mutated = self._mutant_text(
                anchor, "  # inner comment\n        continue-on-error: true"
            )
            block = _extract_job_block(mutated, "source-size-ratchet")
            self.assertTrue(block, "could not extract job block from mutant")
            self.assertIn(
                "        continue-on-error: true", block,
                "job block truncated at 2-space '#' comment; bypass key lost",
            )
            with self.assertRaises(AssertionError):
                self._assert_no_continue_on_error_key(block)

        with self.subTest(mutant="inner-comment-if-false"):
            mutated = self._mutant_text(
                anchor, "  # inner comment\n        if: false"
            )
            block = _extract_job_block(mutated, "source-size-ratchet")
            self.assertTrue(block, "could not extract job block from mutant")
            self.assertIn(
                "        if: false", block,
                "job block truncated at 2-space '#' comment; bypass key lost",
            )
            with self.assertRaises(AssertionError):
                self._assert_only_expected_if_keys(block)

    def test_ci_workflow_rejects_shell_defaults_and_if_mutants(self):
        """All surviving edits plus bypass variants must make the SAME
        production assertion helpers used by the positive contract test
        raise AssertionError. See #1026."""
        run_steps = [
            "Source size ratchet self-test",
            "Source size ratchet classifier self-test",
            "Source size ratchet check",
            "Source size ratchet check (no base)",
        ]

        # -- shell: "true {0}" replacing shell: bash on each run step --
        for step_name in run_steps:
            with self.subTest(mutant=f"shell-replace:{step_name}"):
                mutated = self._replace_in_step(
                    step_name, "        shell: bash", '        shell: "true {0}"'
                )
                block = _extract_job_block(mutated, "source-size-ratchet")
                with self.assertRaises(AssertionError):
                    self._assert_all_run_steps_use_bash_shell(block)

        # -- Duplicate shell alongside shell: bash, quoted/flow --
        for step_name in run_steps:
            with self.subTest(mutant=f"shell-duplicate:{step_name}"):
                mutated = self._mutant_text(
                    f"      - name: {step_name}", '        shell: "true {0}"'
                )
                block = _extract_job_block(mutated, "source-size-ratchet")
                with self.assertRaises(AssertionError):
                    self._assert_all_run_steps_use_bash_shell(block)
        with self.subTest(mutant="shell-quoted-flow"):
            mutated = self._replace_in_step(
                "Source size ratchet check",
                "        shell: bash", '        "shell": "true {0}"'
            )
            block = _extract_job_block(mutated, "source-size-ratchet")
            with self.assertRaises(AssertionError):
                self._assert_all_run_steps_use_bash_shell(block)

        # -- defaults: on the job with self-test shell removed --
        with self.subTest(mutant="defaults-with-run-shell"):
            mutated = self._remove_line_in_step(
                "Source size ratchet self-test", "        shell: bash"
            )
            mutated_lines = mutated.splitlines()
            for i, line in enumerate(mutated_lines):
                if line == "  source-size-ratchet:":
                    mutated_lines.insert(i + 1, "    defaults:")
                    mutated_lines.insert(i + 2, '      run: { shell: "true {0}" }')
                    break
            mutated = "\n".join(mutated_lines) + "\n"
            block = _extract_job_block(mutated, "source-size-ratchet")
            with self.assertRaises(AssertionError):
                self._assert_no_defaults_key(block)
            with self.assertRaises(AssertionError):
                self._assert_all_run_steps_use_bash_shell(block)

        # -- defaults: alone variants (plain, quoted, spaced, flow) --
        defaults_mutants = [
            "    defaults:",
            '    "defaults":',
            "    defaults :",
            "    { defaults: { run: { shell: \"true {0}\" } } }",
        ]
        for mutant in defaults_mutants:
            with self.subTest(mutant=f"defaults-alone:{mutant}"):
                mutated = self._mutant_text("  source-size-ratchet:", mutant)
                block = _extract_job_block(mutated, "source-size-ratchet")
                with self.assertRaises(AssertionError):
                    self._assert_no_defaults_key(block)

        # -- if: false on Source size ratchet self-test --
        with self.subTest(mutant="if-false:self-test"):
            mutated = self._mutant_text(
                "      - name: Source size ratchet self-test", "        if: false"
            )
            block = _extract_job_block(mutated, "source-size-ratchet")
            with self.assertRaises(AssertionError):
                self._assert_only_expected_if_keys(block)
            with self.assertRaises(AssertionError):
                self._assert_all_run_steps_use_bash_shell(block)

        # -- if: false on the source-size-ratchet: job --
        with self.subTest(mutant="if-false:job"):
            mutated = self._mutant_text("  source-size-ratchet:", "    if: false")
            block = _extract_job_block(mutated, "source-size-ratchet")
            with self.assertRaises(AssertionError):
                self._assert_only_expected_if_keys(block)

        # -- if: false on Checkout (within the source-size-ratchet job) --
        with self.subTest(mutant="if-false:checkout"):
            mutated = self._replace_in_step(
                "Checkout",
                "        uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1",
                "        if: false\n"
                "        uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1",
            )
            block = _extract_job_block(mutated, "source-size-ratchet")
            with self.assertRaises(AssertionError):
                self._assert_only_expected_if_keys(block)

        # -- second if: false on Source size ratchet check --
        with self.subTest(mutant="if-false:second-on-check"):
            mutated = self._mutant_text(
                "      - name: Source size ratchet check", "        if: false"
            )
            block = _extract_job_block(mutated, "source-size-ratchet")
            with self.assertRaises(AssertionError):
                self._assert_only_expected_if_keys(block)

    def test_ci_workflow_rejects_yaml_indirection_flow_key_and_duplicate_run_mutants(self):
        """Static-audit hardening mutants (TDD red-first): flow-YAML mid-line
        keys, YAML indirection (explicit keys, anchors, aliases, tags, merge
        keys), duplicate run: keys, and dash-prefixed sequence-item keys must
        all make the SAME production assertion helpers raise AssertionError."""
        job_anchor = "  source-size-ratchet:"
        step_anchor = "      - name: Source size ratchet self-test"
        check_step_anchor = "      - name: Source size ratchet check"

        # -- Flow-YAML mid-line keys --
        with self.subTest(mutant="flow-if-midline"):
            mutated = self._mutant_text(job_anchor, "        - { name: x, if: false }")
            block = _extract_job_block(mutated, "source-size-ratchet")
            with self.assertRaises(AssertionError):
                self._assert_only_expected_if_keys(block)

        with self.subTest(mutant="flow-shell-midline"):
            mutated = self._mutant_text(job_anchor, '        - { name: x, shell: "true {0}" }')
            block = _extract_job_block(mutated, "source-size-ratchet")
            with self.assertRaises(AssertionError):
                self._assert_all_run_steps_use_bash_shell(block)

        # -- YAML indirection: explicit keys, anchors, aliases, tags, merge keys --
        indirection_mutants = [
            "        ? if\n        : false",
            '        ? shell\n        : "true {0}"',
            "        ? defaults",
            "    name: &a source-size-ratchet",
            "        if: *a",
            "        <<: *a",
            "        run: !str true",
        ]
        for mutant in indirection_mutants:
            with self.subTest(mutant=f"indirection:{mutant!r}"):
                mutated = self._mutant_text(job_anchor, mutant)
                block = _extract_job_block(mutated, "source-size-ratchet")
                with self.assertRaises(AssertionError):
                    self._assert_no_yaml_indirection(block)

        # -- Duplicate run: key injected into Source size ratchet check --
        with self.subTest(mutant="duplicate-run-true"):
            mutated = self._mutant_text(check_step_anchor, "        run: true")
            block = _extract_job_block(mutated, "source-size-ratchet")
            with self.assertRaises(AssertionError):
                self._assert_all_run_steps_use_bash_shell(block)

        # -- Dash-prefixed YAML sequence-item keys (e.g. `      - if: false`) --
        # A dash-prefixed key on its own line is a valid YAML sequence item
        # that smuggles a bypass key past line-anchored regexes which only
        # look for keys at start-of-line or after flow-YAML delimiters.
        dash_anchor = "      - name: Source size ratchet check"

        with self.subTest(mutant="dash-if"):
            mutated = self._mutant_text(dash_anchor, "      - if: false")
            block = _extract_job_block(mutated, "source-size-ratchet")
            with self.assertRaises(AssertionError):
                self._assert_only_expected_if_keys(block)

        with self.subTest(mutant="dash-run"):
            mutated = self._mutant_text(dash_anchor, "      - run: true")
            block = _extract_job_block(mutated, "source-size-ratchet")
            with self.assertRaises(AssertionError):
                self._assert_all_run_steps_use_bash_shell(block)

        with self.subTest(mutant="dash-shell"):
            mutated = self._mutant_text(dash_anchor, '      - shell: "true {0}"')
            block = _extract_job_block(mutated, "source-size-ratchet")
            with self.assertRaises(AssertionError):
                self._assert_all_run_steps_use_bash_shell(block)

        with self.subTest(mutant="dash-defaults"):
            mutated = self._mutant_text(dash_anchor, "      - defaults: {}")
            block = _extract_job_block(mutated, "source-size-ratchet")
            with self.assertRaises(AssertionError):
                self._assert_no_defaults_key(block)

    def test_ci_workflow_ratchet_steps_removed_from_scripts_job(self):
        block = _extract_job_block(self.text, "scripts")
        self.assertTrue(block, "could not extract scripts: job block")
        self.assertNotIn("Source size ratchet", block,
                         "'Source size ratchet' steps must be removed from scripts: job")
        self.assertNotIn("verify-source-size.py", block,
                         "verify-source-size.py must not be invoked from scripts: job")
        self.assertNotIn("test_verify_source_size.py", block,
                         "test_verify_source_size.py must not be invoked from scripts: job")

    def test_ci_workflow_test_job_needs_source_size_ratchet(self):
        block = _extract_job_block(self.text, "test")
        self.assertTrue(block, "could not extract test: job block")

        # needs: list specifically includes source-size-ratchet
        self.assertRegex(block, r"needs:\s*\[[^\]]*\bsource-size-ratchet\b[^\]]*\]",
                         "test: job needs: [...] list missing source-size-ratchet")

        # env var wired
        self.assertIn("SOURCE_SIZE_RATCHET: ${{ needs['source-size-ratchet'].result }}", block,
                      "test: job missing SOURCE_SIZE_RATCHET env var")

        # loop entry wired
        self.assertIn('"source-size-ratchet=$SOURCE_SIZE_RATCHET"', block,
                      "test: job verification loop missing source-size-ratchet entry")

    def test_ci_workflow_cache_and_continue_on_error_invariants(self):
        rust_pin = "Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0"
        actions_pin = "actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9"

        rust_by_job = {}
        actions_by_job = {}
        current_job = None
        for line in self.text.splitlines():
            job_match = re.match(r"^  ([a-z][a-z0-9-]*):$", line)
            if job_match:
                current_job = job_match.group(1)
                continue
            if rust_pin in line:
                rust_by_job[current_job] = rust_by_job.get(current_job, 0) + 1
            if actions_pin in line:
                actions_by_job[current_job] = actions_by_job.get(current_job, 0) + 1

        expected_rust_by_job = {
            "build": 1,
            "build-tests": 1,
            "capability-ledger": 1,
            "capability-ledger-mutate": 1,
            "remediation-evals": 1,
            "macos-watcher": 1,
            "test-report": 1,
        }
        self.assertEqual(
            rust_by_job,
            expected_rust_by_job,
            f"unexpected rust-cache placement: {rust_by_job}",
        )

        expected_actions_by_job = {
            "lean-parity": 2,
            "formal": 3,
            "staged-production": 1,
        }
        self.assertEqual(
            actions_by_job,
            expected_actions_by_job,
            f"unexpected actions/cache placement: {actions_by_job}",
        )

        # continue-on-error: true count must stay at 1 (platform_tests only)
        coe_count = self.text.count("continue-on-error: true")
        self.assertEqual(coe_count, 1,
                         f"expected exactly 1 continue-on-error: true, got {coe_count}")


if __name__ == "__main__":
    unittest.main()
