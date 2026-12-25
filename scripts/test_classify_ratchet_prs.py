#!/usr/bin/env python3
"""Fixture tests for scripts/classify-ratchet-prs.py (TDD red-first).

Covers the M3 contract:
- clean / listed-growth / unlowered-shrink / new-oversize classification
- stacked-dependency detection (commit SHA containment => depends_on)
- deterministic wave ordering (clean first, then listed-growth by smallest
  blast radius, honoring stack edges so base PR precedes stacked PR)
- --format json and --format markdown output modes
- fail-closed exit code 2 on invalid baseline, missing repo/ref, or malformed
  PR input JSON

Uses temp git repos and synthetic PR metadata JSON only (offline mode).
Exit-code contract: 0 valid report, 2 fail-closed error.
"""
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("classify-ratchet-prs.py")
CEILING = 3000


class ClassifierTestCase(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.baseline = self.repo / "baseline.tsv"
        self.prs_json = self.root / "prs.json"
        self.git("init", "-q")
        self.git("config", "user.email", "fixture@example.invalid")
        self.git("config", "user.name", "fixture")

    # -- fixture helpers ---------------------------------------------------

    def git(self, *args, cwd=None):
        return subprocess.run(
            ["git", *args],
            cwd=self.repo if cwd is None else cwd,
            check=True,
            capture_output=True,
            text=True,
        )

    def write(self, rel, n, final_newline=True):
        p = self.repo / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        text = "x\n" * n
        if not final_newline:
            text = text[:-1] if text.endswith("\n") else text
        p.write_text(text)
        return p

    def track(self, *rels):
        self.git("add", "--", *rels)

    def commit(self, message):
        self.git("commit", "-q", "-m", message)
        return self.git("rev-parse", "HEAD").stdout.strip()

    def commit_all(self, message):
        self.git("add", "-A")
        return self.commit(message)

    def write_baseline(self, entries):
        self.baseline.write_text(
            "".join(f"{path}\t{size}\n" for path, size in entries)
        )

    def write_prs(self, prs):
        self.prs_json.write_text(json.dumps(prs))
        return self.prs_json

    def invoke(self, *args):
        self.assertTrue(SCRIPT.is_file(), f"the classifier is missing: {SCRIPT}")
        return subprocess.run(
            [sys.executable, "-I", str(SCRIPT), *args],
            capture_output=True,
            text=True,
        )

    def run_classifier(self, prs, fmt="json", base_ref="main", baseline=None):
        self.write_prs(prs)
        args = [
            "--root",
            str(self.repo),
            "--baseline",
            str(self.baseline if baseline is None else baseline),
            "--base-ref",
            base_ref,
            "--prs-json",
            str(self.prs_json),
            "--format",
            fmt,
        ]
        return self.invoke(*args)

    def output(self, result):
        return result.stdout + result.stderr

    def assertOk(self, result):
        self.assertEqual(
            result.returncode, 0, f"expected exit 0, got:\n{self.output(result)}"
        )

    def assertFailClosed(self, result):
        self.assertEqual(
            result.returncode, 2, f"expected fail-closed, got:\n{self.output(result)}"
        )

    def parse_json(self, result):
        self.assertOk(result)
        return json.loads(result.stdout)

    # -- base repo fixture -------------------------------------------------

    def make_base(self):
        """Create a main baseline with two listed oversized files."""
        self.git("checkout", "-B", "main")
        self.write("src/big_a.py", 3200)
        self.write("src/big_b.py", 3100)
        self.write("src/small.py", 10)
        self.write_baseline([("src/big_a.py", 3200), ("src/big_b.py", 3100)])
        self.track("src/big_a.py", "src/big_b.py", "src/small.py", "baseline.tsv")
        self.commit("base")

    # -- the classifier exists (red until it does) -------------------------

    def test_classifier_is_present(self):
        self.assertTrue(SCRIPT.is_file(), f"the classifier is missing: {SCRIPT}")

    # -- classification cases ----------------------------------------------

    def test_clean_pr_touches_no_listed_files(self):
        self.make_base()
        self.git("checkout", "-b", "pr-clean")
        self.write("src/small.py", 20)  # not listed, under ceiling
        head = self.commit_all("touch small")
        self.git("checkout", "main")

        report = self.parse_json(
            self.run_classifier(
                [{"number": 10, "title": "clean", "head_ref": "pr-clean", "head_sha": head, "commits": [head]}]
            )
        )
        pr = report["prs"][0]
        self.assertEqual(pr["number"], 10)
        self.assertEqual(pr["classification"], "clean")
        self.assertEqual(pr["net_listed_growth"], 0)
        self.assertEqual(pr["listed_growths"], [])

    def test_clean_pr_shrinks_listed_file_and_lowers_baseline(self):
        self.make_base()
        self.git("checkout", "-b", "pr-clean-shrink")
        self.write("src/big_a.py", 3000)  # shrunk
        self.write_baseline([("src/big_a.py", 3000), ("src/big_b.py", 3100)])  # lowered identically
        head = self.commit_all("shrink and lower")
        self.git("checkout", "main")

        report = self.parse_json(
            self.run_classifier(
                [{"number": 11, "title": "clean shrink", "head_ref": "pr-clean-shrink", "head_sha": head, "commits": [head]}]
            )
        )
        pr = report["prs"][0]
        self.assertEqual(pr["classification"], "clean")
        self.assertEqual(pr["net_listed_growth"], 0)

    def test_listed_growth_reports_per_file_deltas_and_net_growth(self):
        self.make_base()
        self.git("checkout", "-b", "pr-growth")
        self.write("src/big_a.py", 3205)  # +5
        self.write("src/big_b.py", 3110)  # +10
        head = self.commit_all("grow listed")
        self.git("checkout", "main")

        report = self.parse_json(
            self.run_classifier(
                [{"number": 20, "title": "growth", "head_ref": "pr-growth", "head_sha": head, "commits": [head]}]
            )
        )
        pr = report["prs"][0]
        self.assertEqual(pr["classification"], "listed-growth")
        self.assertEqual(pr["net_listed_growth"], 15)
        growths = {g["path"]: g for g in pr["listed_growths"]}
        self.assertEqual(growths["src/big_a.py"]["baseline"], 3200)
        self.assertEqual(growths["src/big_a.py"]["head"], 3205)
        self.assertEqual(growths["src/big_a.py"]["delta"], 5)
        self.assertEqual(growths["src/big_b.py"]["delta"], 10)

    def test_unlowered_shrink_classified(self):
        self.make_base()
        self.git("checkout", "-b", "pr-unlowered")
        self.write("src/big_a.py", 3100)  # shrunk but baseline row NOT lowered
        head = self.commit_all("shrink without lowering baseline")
        self.git("checkout", "main")

        report = self.parse_json(
            self.run_classifier(
                [{"number": 30, "title": "unlowered", "head_ref": "pr-unlowered", "head_sha": head, "commits": [head]}]
            )
        )
        pr = report["prs"][0]
        self.assertEqual(pr["classification"], "unlowered-shrink")
        self.assertTrue(pr["unlowered_shrinks"])
        shrink = pr["unlowered_shrinks"][0]
        self.assertEqual(shrink["path"], "src/big_a.py")
        self.assertEqual(shrink["baseline"], 3200)
        self.assertEqual(shrink["head"], 3100)

    def test_new_oversize_classified(self):
        self.make_base()
        self.git("checkout", "-b", "pr-oversize")
        self.write("src/new_huge.py", CEILING)  # new file at ceiling, not in baseline
        head = self.commit_all("add oversize")
        self.git("checkout", "main")

        report = self.parse_json(
            self.run_classifier(
                [{"number": 40, "title": "oversize", "head_ref": "pr-oversize", "head_sha": head, "commits": [head]}]
            )
        )
        pr = report["prs"][0]
        self.assertEqual(pr["classification"], "new-oversize")
        overs = [o["path"] for o in pr["new_oversize_files"]]
        self.assertIn("src/new_huge.py", overs)

    # -- stacked dependency detection --------------------------------------

    def test_stacked_dependency_detected_by_commit_containment(self):
        self.make_base()
        # PR A: base off main
        self.git("checkout", "-b", "pr-a")
        self.write("src/small.py", 11)
        head_a = self.commit_all("pr a")
        # PR B: stacked on PR A (contains A's head)
        self.git("checkout", "-b", "pr-b")
        self.write("src/small.py", 12)
        head_b = self.commit_all("pr b")
        self.git("checkout", "main")

        report = self.parse_json(
            self.run_classifier(
                [
                    {"number": 100, "title": "A", "head_ref": "pr-a", "head_sha": head_a, "commits": [head_a]},
                    {"number": 101, "title": "B", "head_ref": "pr-b", "head_sha": head_b, "commits": [head_a, head_b]},
                ]
            )
        )
        by_num = {p["number"]: p for p in report["prs"]}
        self.assertIn(100, by_num[101]["depends_on"])
        self.assertEqual(by_num[100]["depends_on"], [])
        # wave ordering honors stack edge: A before B
        order = [p["number"] for p in report["wave_order"]]
        self.assertLess(order.index(100), order.index(101))

    # -- wave ordering -----------------------------------------------------

    def test_wave_ordering_clean_first_then_smallest_listed_growth(self):
        self.make_base()
        # clean PR
        self.git("checkout", "main")
        self.git("checkout", "-b", "pr-clean")
        self.write("src/small.py", 30)
        head_clean = self.commit_all("clean")
        # listed-growth big (net +20)
        self.git("checkout", "main")
        self.git("checkout", "-b", "pr-big")
        self.write("src/big_a.py", 3220)
        head_big = self.commit_all("big growth")
        # listed-growth small (net +2)
        self.git("checkout", "main")
        self.git("checkout", "-b", "pr-small")
        self.write("src/big_b.py", 3102)
        head_small = self.commit_all("small growth")
        self.git("checkout", "main")

        report = self.parse_json(
            self.run_classifier(
                [
                    {"number": 3, "title": "big", "head_ref": "pr-big", "head_sha": head_big, "commits": [head_big]},
                    {"number": 1, "title": "clean", "head_ref": "pr-clean", "head_sha": head_clean, "commits": [head_clean]},
                    {"number": 2, "title": "small", "head_ref": "pr-small", "head_sha": head_small, "commits": [head_small]},
                ]
            )
        )
        ordered = [p["number"] for p in report["wave_order"]]
        # clean first, then smallest growth (2) before bigger (20)
        self.assertEqual(ordered, [1, 2, 3])
        classes = {p["number"]: p["classification"] for p in report["prs"]}
        self.assertEqual(classes[1], "clean")
        self.assertEqual(classes[2], "listed-growth")
        self.assertEqual(classes[3], "listed-growth")

    # -- output formats ----------------------------------------------------

    def test_markdown_output_mode(self):
        self.make_base()
        self.git("checkout", "-b", "pr-md")
        self.write("src/small.py", 40)
        head = self.commit_all("clean")
        self.git("checkout", "main")

        result = self.run_classifier(
            [{"number": 5, "title": "md clean", "head_ref": "pr-md", "head_sha": head, "commits": [head]}],
            fmt="markdown",
        )
        self.assertOk(result)
        out = result.stdout
        self.assertIn("#", out)  # heading
        self.assertIn("5", out)
        self.assertIn("clean", out.lower())
        self.assertIn("|", out)  # table

    # -- fail-closed errors ------------------------------------------------

    def test_fail_closed_on_malformed_pr_json(self):
        self.make_base()
        self.prs_json.write_text("{not json")
        result = self.invoke(
            "--root", str(self.repo),
            "--baseline", str(self.baseline),
            "--base-ref", "main",
            "--prs-json", str(self.prs_json),
        )
        self.assertFailClosed(result)
        self.assertIn("FAIL", self.output(result))

    def test_fail_closed_on_missing_repo(self):
        self.make_base()
        self.write_prs([])
        result = self.invoke(
            "--root", str(self.root / "nope"),
            "--baseline", str(self.baseline),
            "--base-ref", "main",
            "--prs-json", str(self.prs_json),
        )
        self.assertFailClosed(result)

    def test_fail_closed_on_missing_ref(self):
        self.make_base()
        self.write_prs([{"number": 1, "title": "x", "head_ref": "no-such-branch", "head_sha": "deadbeef"}])
        result = self.invoke(
            "--root", str(self.repo),
            "--baseline", str(self.baseline),
            "--base-ref", "main",
            "--prs-json", str(self.prs_json),
        )
        self.assertFailClosed(result)

    def test_fail_closed_on_invalid_baseline(self):
        self.make_base()
        bad = self.root / "bad.tsv"
        bad.write_text("not-a-valid-baseline-line\n")
        self.write_prs([])
        result = self.invoke(
            "--root", str(self.repo),
            "--baseline", str(bad),
            "--base-ref", "main",
            "--prs-json", str(self.prs_json),
        )
        self.assertFailClosed(result)


if __name__ == "__main__":
    unittest.main()
