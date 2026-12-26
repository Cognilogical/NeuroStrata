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

CEILING = 3000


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

    # -- rule 3: shrink is allowed, the baseline is lowered in the same PR -

    def test_listed_file_shrink_passes_with_reminder(self):
        self.write("src/listed.rs", CEILING - 500)
        self.track("src/listed.rs")
        self.write_baseline([("src/listed.rs", CEILING)])
        result = self.check()
        self.assertPass(result)
        self.assertIn("src/listed.rs", self.output(result))
        self.assertIn("lower", self.output(result).lower())

    def test_shrink_without_lowered_baseline_fails_in_ci_mode(self):
        self.write("src/listed.rs", CEILING)
        self.write_baseline([("src/listed.rs", CEILING)])
        self.commit_all("base")
        self.write("src/listed.rs", CEILING - 500)
        self.commit_all("shrink, baseline not lowered")
        result = self.check(mode="ci", base_ref="HEAD~1")
        self.assertSizeViolation(result)
        self.assertIn("src/listed.rs", self.output(result))

    def test_shrink_with_lowered_baseline_passes_ci_mode(self):
        self.write("src/listed.rs", CEILING)
        self.write_baseline([("src/listed.rs", CEILING)])
        self.commit_all("base")
        self.write("src/listed.rs", CEILING - 500)
        self.write_baseline([("src/listed.rs", CEILING - 500)])
        self.commit_all("shrink, baseline lowered")
        self.assertPass(self.check(mode="ci", base_ref="HEAD~1"))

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

    # -- rule 6/7: ci mode against the merge-base baseline ------------------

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

    def test_partly_lowered_row_cannot_keep_headroom(self):
        self.write("src/big.rs", CEILING + 500)
        self.track("src/big.rs")
        self.write_baseline([("src/big.rs", CEILING + 500)])
        self.commit_all("base")
        self.write("src/big.rs", CEILING + 100)
        self.write_baseline([("src/big.rs", CEILING + 499)])
        self.commit_all("shrink, lower by one")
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
        # 2999 newline bytes plus one unterminated line is 3000 lines.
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
        # Next top-level job starts at 2-space indent with a non-space char
        if line.startswith("  ") and not line.startswith("    ") and line.strip():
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

    def _assert_no_continue_on_error_key(self, block):
        """Fleet #1022 P3 + M5-B P2 #2: reject ANY continue-on-error key
        (quoted, spaced, or flow YAML included), so
        `"continue-on-error": true`, `continue-on-error : true`,
        `{ name: x, continue-on-error: true }`, or `continue-on-error: ${{ true }}`
        all fail."""
        self.assertNotRegex(
            block, r"""continue-on-error["']?\s*:""",
            "source-size-ratchet job must not contain any continue-on-error key",
        )

    def _assert_classifier_step_valid(self, block):
        """M5: the classifier self-test step must exist with its exact run
        line, `shell: bash`, and no `if:` guard (it must be unconditional)."""
        step = _extract_step_block(block, "Source size ratchet classifier self-test")
        self.assertTrue(
            step,
            "could not extract 'Source size ratchet classifier self-test' step",
        )
        self.assertRegex(
            step, r"(?m)^        shell: bash$",
            "classifier self-test step missing 'shell: bash'",
        )
        self.assertRegex(
            step,
            r"(?m)^        run: python3 -I scripts/classify-ratchet-prs\.py --self-test$",
            "classifier self-test step missing exact run line",
        )
        self.assertNotRegex(
            step, r"""(?m)^\s*["']?if["']?\s*:""",
            "classifier self-test step must be unconditional (no if:)",
        )

    def _mutant_text(self, anchor, mutant_line):
        """Return a copy of self.text with mutant_line injected immediately
        after the first line exactly equal to anchor."""
        lines = self.text.splitlines()
        for i, line in enumerate(lines):
            if line == anchor:
                lines.insert(i + 1, mutant_line)
                return "\n".join(lines) + "\n"
        raise AssertionError(f"mutant anchor line not found in ci.yml: {anchor!r}")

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

        # Push no-base step: exact if: guard before run:, escaped-dot regex
        no_base_step = _extract_step_block(block, "Source size ratchet check (no base)")
        self.assertTrue(no_base_step,
                        "could not extract 'Source size ratchet check (no base)' step")
        _assert_if_before_run(
            self, no_base_step,
            "        if: github.event_name != 'pull_request'",
            "verify-source-size.py --root",
            "no-base step",
        )
        self.assertRegex(no_base_step,
                         r"verify-source-size\.py --root \. --baseline "
                         r"docs/features-api/source-size-baseline\.tsv\s*$",
                         "no-base step missing push no-base check")

        # Fleet #1022 P3 + M5-B P2 #2: reject ANY continue-on-error key
        self._assert_no_continue_on_error_key(block)

        # Fleet #1022 P3: each run: line in source-size-ratchet must match
        # exactly, anchored at end-of-line, so appending `|| true` or any
        # other bypass fails.
        expected_runs = [
            r"^        run: python3 -I scripts/test_verify_source_size\.py$",
            r"^        run: python3 -I scripts/classify-ratchet-prs\.py --self-test$",
            r'^        run: python3 -I scripts/verify-source-size\.py ci --root \. --baseline docs/features-api/source-size-baseline\.tsv --base-ref "origin/\$BASE_REF"$',
            r"^        run: python3 -I scripts/verify-source-size\.py --root \. --baseline docs/features-api/source-size-baseline\.tsv$",
        ]
        for pattern in expected_runs:
            self.assertRegex(
                block, "(?m)" + pattern,
                f"source-size-ratchet job missing exact anchored run line: {pattern}",
            )

    def test_ci_workflow_has_classifier_self_test_step(self):
        """M5: the classifier self-test step must exist with its exact run line."""
        block = _extract_job_block(self.text, "source-size-ratchet")
        self.assertTrue(block, "could not extract source-size-ratchet job block")
        self._assert_classifier_step_valid(block)

    def test_ci_workflow_rejects_continue_on_error_and_if_mutants(self):
        """M5-B P2 #2 mutant regression: injecting any continue-on-error key
        into the source-size-ratchet job, or any if: guard into the classifier
        self-test step, must make the SAME production assertion code used by
        the positive contract tests raise AssertionError."""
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
        # rust-cache pin count must stay at 5
        rust_count = self.text.count(
            "Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0"
        )
        self.assertEqual(rust_count, 5,
                         f"expected 5 rust-cache pins, got {rust_count}")

        # actions/cache pin count must stay at 5
        cache_count = self.text.count(
            "actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9"
        )
        self.assertEqual(cache_count, 5,
                         f"expected 5 actions/cache pins, got {cache_count}")

        # continue-on-error: true count must stay at 1 (platform_tests only)
        coe_count = self.text.count("continue-on-error: true")
        self.assertEqual(coe_count, 1,
                         f"expected exactly 1 continue-on-error: true, got {coe_count}")


if __name__ == "__main__":
    unittest.main()
