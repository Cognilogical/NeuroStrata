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

    def _run_single_pr(self, number, title, head_ref, head):
        """Run the classifier for one PR; return its result dict."""
        report = self.parse_json(
            self.run_classifier(
                [{"number": number, "title": title, "head_ref": head_ref,
                  "head_sha": head, "commits": [head]}]
            )
        )
        return report["prs"][0]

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

        pr = self._run_single_pr(10, "clean", "pr-clean", head)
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

        pr = self._run_single_pr(11, "clean shrink", "pr-clean-shrink", head)
        self.assertEqual(pr["classification"], "clean")
        self.assertEqual(pr["net_listed_growth"], 0)

    def test_listed_growth_reports_per_file_deltas_and_net_growth(self):
        self.make_base()
        self.git("checkout", "-b", "pr-growth")
        self.write("src/big_a.py", 3205)  # +5
        self.write("src/big_b.py", 3110)  # +10
        head = self.commit_all("grow listed")
        self.git("checkout", "main")

        pr = self._run_single_pr(20, "growth", "pr-growth", head)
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

        pr = self._run_single_pr(30, "unlowered", "pr-unlowered", head)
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

        pr = self._run_single_pr(40, "oversize", "pr-oversize", head)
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



    # -- stale-branch semantics (M3) --------------------------------------

    def _advance_main_shrink_big_a(self, new_size=3150):
        """Advance main: shrink big_a and lower its row (simulates landed cleanup)."""
        self.git("checkout", "main")
        self.write("src/big_a.py", new_size)
        self.write_baseline([("src/big_a.py", new_size), ("src/big_b.py", 3100)])
        sha = self.commit_all(f"main shrinks big_a to {new_size}")
        return sha

    def test_stale_pr_clean_when_main_shrunk_listed_file(self):
        # main shrinks big.py 3200 -> 3150 and lowers its row; pre-ratchet PR
        # touches only small.py => clean, no listed growths, needs_rebase: true.
        self.make_base()
        self.git("checkout", "-b", "pr-stale-clean")
        self.write("src/small.py", 20)
        head = self.commit_all("touch small only")
        self._advance_main_shrink_big_a(3150)

        report = self.parse_json(
            self.run_classifier(
                [{"number": 50, "title": "stale clean", "head_ref": "pr-stale-clean", "head_sha": head, "commits": [head]}]
            )
        )
        pr = report["prs"][0]
        self.assertEqual(pr["classification"], "clean")
        self.assertEqual(pr["listed_growths"], [])
        self.assertEqual(pr["net_listed_growth"], 0)
        self.assertTrue(pr["needs_rebase"])

    def test_stale_pr_listed_growth_uses_pr_authored_delta(self):
        # Merge base big.py = 3200; PR adds +20 (3220); main shrinks big.py to
        # 3150 => listed-growth, delta +20.
        self.make_base()
        self.git("checkout", "-b", "pr-stale-growth")
        self.write("src/big_a.py", 3220)  # +20 over merge-base
        head = self.commit_all("grow big_a")
        self._advance_main_shrink_big_a(3150)

        pr = self._run_single_pr(51, "stale growth", "pr-stale-growth", head)
        self.assertEqual(pr["classification"], "listed-growth")
        self.assertTrue(pr["needs_rebase"])
        self.assertEqual(pr["net_listed_growth"], 20)
        growths = {g["path"]: g for g in pr["listed_growths"]}
        self.assertEqual(growths["src/big_a.py"]["delta"], 20)

    def test_stale_pr_byte_identical_on_main_is_clean(self):
        # PR change is byte-identical on main => clean, delta 0.
        self.make_base()
        self.git("checkout", "-b", "pr-identical")
        self.write("src/big_a.py", 3250)
        head = self.commit_all("bump big_a")
        # main lands the exact same change (same content) and updates baseline
        self.git("checkout", "main")
        self.write("src/big_a.py", 3250)
        self.write_baseline([("src/big_a.py", 3250), ("src/big_b.py", 3100)])
        self.commit_all("main lands same change")
        pr = self._run_single_pr(52, "identical", "pr-identical", head)
        self.assertEqual(pr["classification"], "clean")
        self.assertEqual(pr["net_listed_growth"], 0)
        self.assertTrue(pr["needs_rebase"])

    def test_stale_pr_row_absent_from_merge_base_and_head_no_stale_violation(self):
        # Row on base absent from both merge base and head (e.g.
        # scripts/smoke-test.mjs case) => no stale-row violation.
        self.make_base()
        self.git("checkout", "-b", "pr-old")
        self.write("src/small.py", 21)
        head = self.commit_all("touch small")
        # main adds a new listed oversized file + row (did not exist at merge-base)
        self.git("checkout", "main")
        self.write("src/smoke-test.mjs", 3200)
        self.write_baseline(
            [("src/big_a.py", 3200), ("src/big_b.py", 3100), ("src/smoke-test.mjs", 3200)]
        )
        self.commit_all("main adds smoke-test")
        report = self.parse_json(
            self.run_classifier(
                [{"number": 53, "title": "base-only row", "head_ref": "pr-old", "head_sha": head, "commits": [head]}]
            )
        )
        pr = report["prs"][0]
        self.assertEqual(pr["classification"], "clean")
        self.assertFalse(any("stale" in v.lower() for v in pr.get("violations", [])))
        self.assertTrue(pr["needs_rebase"])

    def test_stale_pr_deleted_on_main_no_stale_row_false_positive(self):
        # Repro: PR touches only other.py; main shrank big.py from 3200 to 2900
        # and removed its row => clean (NOT new-oversize).
        self.make_base()
        self.git("checkout", "-b", "pr-pre-ratchet")
        self.write("src/other.py", 5)
        head = self.commit_all("touch other only")
        # main shrinks big_a below ceiling and removes its row
        self.git("checkout", "main")
        self.write("src/big_a.py", 2900)
        self.write_baseline([("src/big_b.py", 3100)])  # big_a row removed
        self.commit_all("main shrinks big_a below ceiling and removes row")
        report = self.parse_json(
            self.run_classifier(
                [{"number": 54, "title": "pre-ratchet", "head_ref": "pr-pre-ratchet", "head_sha": head, "commits": [head]}]
            )
        )
        pr = report["prs"][0]
        self.assertEqual(pr["classification"], "clean")
        self.assertNotEqual(pr["classification"], "new-oversize")
        self.assertFalse(any("stale" in v.lower() for v in pr.get("violations", [])))
        self.assertTrue(pr["needs_rebase"])

    # -- raised rows, ref resolution & live mode (M3) ----------------------

    def test_up_to_date_raised_row_reports_policy_violation_and_net_growth(self):
        # Up-to-date PR grows 3200 -> 3300 with a row raise => policy-violation
        # and net growth 100 (computed against ref_rows, NOT raised row).
        self.make_base()
        self.git("checkout", "-b", "pr-raised")
        self.write("src/big_a.py", 3300)
        # raise the row to match the new size (illegal in ci)
        self.write_baseline([("src/big_a.py", 3300), ("src/big_b.py", 3100)])
        head = self.commit_all("grow and raise row")
        self.git("checkout", "main")

        report = self.parse_json(
            self.run_classifier(
                [{"number": 60, "title": "raised", "head_ref": "pr-raised", "head_sha": head, "commits": [head]}]
            )
        )
        pr = report["prs"][0]
        self.assertEqual(pr["classification"], "policy-violation")
        self.assertFalse(pr.get("needs_rebase", False))
        self.assertEqual(pr["net_listed_growth"], 100)

    def test_head_sha_absent_same_named_local_branch_fails_closed(self):
        # Head SHA absent, same-named local branch present => exit 2 (NO
        # branch-name fallback!).
        self.make_base()
        self.git("checkout", "-b", "pr-name-only")
        self.write("src/small.py", 15)
        self.commit_all("local branch change")
        self.git("checkout", "main")

        # Pass head_ref that exists locally, but no head_sha.
        result = self.run_classifier(
            [{"number": 61, "title": "name only", "head_ref": "pr-name-only", "commits": []}]
        )
        self.assertFailClosed(result)
        out = self.output(result)
        self.assertIn("FAIL", out)

    def _init_fake_origin_repo(self):
        """Create a bare origin and a local clone with origin/main."""
        origin = self.root / "origin.git"
        subprocess.run(["git", "init", "--bare", "-q", str(origin)], check=True, capture_output=True)
        # Pin HEAD to refs/heads/main so clones check out main regardless of
        # init.defaultBranch (otherwise origin/HEAD points at master and
        # `git clone origin side` checks out nothing -> FileNotFoundError).
        subprocess.run(["git", "--git-dir", str(origin), "symbolic-ref", "HEAD", "refs/heads/main"],
                       check=True, capture_output=True)
        local = self.root / "local"
        subprocess.run(["git", "clone", "-q", str(origin), str(local)], check=True, capture_output=True)
        subprocess.run(["git", "-C", str(local), "config", "user.email", "fixture@example.invalid"], check=True)
        subprocess.run(["git", "-C", str(local), "config", "user.name", "fixture"], check=True)
        # seed main
        (local / "src").mkdir(parents=True, exist_ok=True)
        (local / "src" / "big_a.py").write_text("x\n" * 3200)
        (local / "src" / "big_b.py").write_text("x\n" * 3100)
        (local / "src" / "small.py").write_text("x\n" * 10)
        (local / "baseline.tsv").write_text("src/big_a.py\t3200\nsrc/big_b.py\t3100\n")
        subprocess.run(["git", "-C", str(local), "checkout", "-B", "main"], check=True, capture_output=True)
        subprocess.run(["git", "-C", str(local), "add", "-A"], check=True, capture_output=True)
        subprocess.run(["git", "-C", str(local), "commit", "-q", "-m", "base"], check=True, capture_output=True)
        subprocess.run(["git", "-C", str(local), "push", "-q", "-u", "origin", "main"], check=True, capture_output=True)
        base_sha = subprocess.run(["git", "-C", str(local), "rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()
        return origin, local, base_sha

    def _write_fake_gh(self, body):
        bindir = self.root / "bin"
        bindir.mkdir(exist_ok=True)
        gh = bindir / "gh"
        gh.write_text(body)
        gh.chmod(0o755)
        return bindir

    def test_live_mode_fetches_pr_head_to_namespaced_ref_and_leaves_origin_main(self):
        # Fake gh + bare origin repo where head exists only on origin => fetches
        # to refs/ratchet/pr/N, classifies, and leaves refs/remotes/origin/main unchanged.
        origin, local, base_sha = self._init_fake_origin_repo()
        # create a PR head commit on a side clone and push only the commit object to origin
        side = self.root / "side"
        subprocess.run(["git", "clone", "-q", "--branch", "main", str(origin), str(side)],
                       check=True, capture_output=True)
        subprocess.run(["git", "-C", str(side), "config", "user.email", "fixture@example.invalid"], check=True)
        subprocess.run(["git", "-C", str(side), "config", "user.name", "fixture"], check=True)
        (side / "src" / "small.py").write_text("x\n" * 20)
        subprocess.run(["git", "-C", str(side), "checkout", "-B", "feature"], check=True, capture_output=True)
        subprocess.run(["git", "-C", str(side), "add", "-A"], check=True, capture_output=True)
        subprocess.run(["git", "-C", str(side), "commit", "-q", "-m", "pr change"], check=True, capture_output=True)
        head_sha = subprocess.run(["git", "-C", str(side), "rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()
        # push to a non-standard ref so it's fetchable by sha but not as a branch name on local
        subprocess.run(["git", "-C", str(side), "push", "-q", "origin", f"HEAD:refs/pull/77/head"], check=True, capture_output=True)

        origin_main_before = subprocess.run(
            ["git", "-C", str(local), "rev-parse", "refs/remotes/origin/main"],
            check=True, capture_output=True, text=True).stdout.strip()

        gh = f"""#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
if args[:2] == ['pr', 'list']:
    print(json.dumps([{{"number": 77, "title": "live", "headRefOid": "{head_sha}", "headRefName": "feature", "isDraft": False, "mergeable": "MERGEABLE", "baseRefName": "main"}}]))
    sys.exit(0)
if args[:2] == ['pr', 'view']:
    print(json.dumps({{"number": 77, "title": "live", "headRefOid": "{head_sha}", "headRefName": "feature", "isDraft": False, "mergeable": "MERGEABLE", "baseRefName": "main", "commits": [{{"oid": "{head_sha}"}}]}}))
    sys.exit(0)
if args[:1] == ['api'] and 'git/ref/heads/main' in args[1]:
    print(json.dumps({{"object": {{"sha": "{base_sha}"}}}}))
    sys.exit(0)
print('unexpected', args, file=sys.stderr)
sys.exit(1)
"""
        bindir = self._write_fake_gh(gh)
        env = dict(__import__('os').environ)
        env["PATH"] = str(bindir) + ":" + env.get("PATH", "")
        result = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--root", str(local),
             "--baseline", "baseline.tsv", "--repo", "Fake/Repo", "--format", "json"],
            capture_output=True, text=True, env=env,
        )
        self.assertEqual(result.returncode, 0, f"expected exit 0, got:\n{result.stdout}\n{result.stderr}")
        # ref was fetched
        ref = subprocess.run(["git", "-C", str(local), "rev-parse", "refs/ratchet/pr/77"],
                             capture_output=True, text=True)
        self.assertEqual(ref.returncode, 0, f"missing refs/ratchet/pr/77:\n{ref.stderr}")
        self.assertEqual(ref.stdout.strip(), head_sha)
        # origin/main unchanged
        origin_main_after = subprocess.run(
            ["git", "-C", str(local), "rev-parse", "refs/remotes/origin/main"],
            check=True, capture_output=True, text=True).stdout.strip()
        self.assertEqual(origin_main_before, origin_main_after)

    def test_live_mode_fails_closed_when_api_base_tip_differs(self):
        # Live base tip from gh api repos/<r>/git/ref/heads/<base> != local ref => exit 2.
        origin, local, base_sha = self._init_fake_origin_repo()
        # local is at base_sha; report a different tip
        other_sha = "0" * 40
        gh = f"""#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
if args[:2] == ['pr', 'list']:
    print(json.dumps([]))
    sys.exit(0)
if args[:1] == ['api'] and 'git/ref/heads/main' in args[1]:
    print(json.dumps({{"object": {{"sha": "1111111111111111111111111111111111111111"}}}}))
    sys.exit(0)
print('unexpected', args, file=sys.stderr)
sys.exit(1)
"""
        bindir = self._write_fake_gh(gh)
        env = dict(__import__('os').environ)
        env["PATH"] = str(bindir) + ":" + env.get("PATH", "")
        result = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--root", str(local),
             "--baseline", "baseline.tsv", "--repo", "Fake/Repo", "--format", "json"],
            capture_output=True, text=True, env=env,
        )
        self.assertEqual(result.returncode, 2, f"expected exit 2, got:\n{result.stdout}\n{result.stderr}")
        self.assertIn("FAIL", result.stdout + result.stderr)

    def test_live_mode_fails_closed_on_pr_list_truncation(self):
        # gh pr list returns >= limit entries => exit 2 (no silent truncation!).
        # We exercise this by patching the module constant in-process.
        import importlib.util, os
        spec = importlib.util.spec_from_file_location("classify_ratchet_prs", SCRIPT)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        old_limit = getattr(mod, "PR_LIST_LIMIT", None)
        mod.PR_LIST_LIMIT = 2
        def fake_gh_json(args):
            if args[:2] == ["pr", "list"]:
                return [
                    {"number": 1, "title": "a", "headRefOid": "a"*40, "headRefName": "a", "isDraft": False, "mergeable": "MERGEABLE", "baseRefName": "main"},
                    {"number": 2, "title": "b", "headRefOid": "b"*40, "headRefName": "b", "isDraft": False, "mergeable": "MERGEABLE", "baseRefName": "main"},
                ]
            raise AssertionError(f"unexpected gh call: {args}")
        old_gh = mod.gh_json
        mod.gh_json = fake_gh_json
        try:
            with self.assertRaises(mod.FailClosed) as ctx:
                mod.load_prs_live("Fake/Repo", self.repo)
            self.assertRegex(str(ctx.exception).lower(), r"limit|truncat|>=|too many")
        finally:
            mod.gh_json = old_gh
            if old_limit is None:
                if hasattr(mod, "PR_LIST_LIMIT"):
                    delattr(mod, "PR_LIST_LIMIT")
            else:
                mod.PR_LIST_LIMIT = old_limit

    def test_gh_json_fails_closed_on_exit_1_and_invalid_json(self):
        # gh exits 1, and gh returns invalid JSON => exit 2 each time.
        import importlib.util
        spec = importlib.util.spec_from_file_location("classify_ratchet_prs", SCRIPT)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        # exit 1
        def fake_run_fail(cmd, capture_output=True, text=True):
            class P:
                returncode = 1
                stdout = ""
                stderr = "boom"
            return P()
        old_run = mod.subprocess.run
        mod.subprocess.run = fake_run_fail
        try:
            with self.assertRaises(mod.FailClosed):
                mod.gh_json(["pr", "list"])
        finally:
            mod.subprocess.run = old_run

        # invalid JSON
        def fake_run_badjson(cmd, capture_output=True, text=True):
            class P:
                returncode = 0
                stdout = "{not json"
                stderr = ""
            return P()
        mod.subprocess.run = fake_run_badjson
        try:
            with self.assertRaises(mod.FailClosed):
                mod.gh_json(["pr", "list"])
        finally:
            mod.subprocess.run = old_run

    # -- graph & ordering (M3) ---------------------------------------------

    def test_duplicate_head_sha_no_dependency_and_duplicate_of_set(self):
        # Two PRs with identical head SHA => exit 0, depends_on: [], duplicate_of set.
        self.make_base()
        self.git("checkout", "-b", "pr-dup")
        self.write("src/small.py", 20)
        head = self.commit_all("same change")
        self.git("checkout", "main")

        report = self.parse_json(
            self.run_classifier(
                [
                    {"number": 70, "title": "first", "head_ref": "pr-dup", "head_sha": head, "commits": [head]},
                    {"number": 71, "title": "second", "head_ref": "pr-dup", "head_sha": head, "commits": [head]},
                ]
            )
        )
        by_num = {p["number"]: p for p in report["prs"]}
        self.assertEqual(by_num[70]["depends_on"], [])
        self.assertEqual(by_num[71]["depends_on"], [])
        # one of them (the later) should be marked duplicate_of
        self.assertTrue(by_num[71].get("duplicate_of") == 70 or by_num[70].get("duplicate_of") == 71)
        # and duplicate_of is set on at least the later PR
        self.assertEqual(by_num[71].get("duplicate_of"), 70)

    def test_duplicate_pr_number_fails_closed(self):
        # Duplicate PR number: 7 => exit 2 naming #7.
        self.make_base()
        self.git("checkout", "-b", "pr-seven-a")
        self.write("src/small.py", 21)
        head_a = self.commit_all("a")
        self.git("checkout", "main")
        self.git("checkout", "-b", "pr-seven-b")
        self.write("src/small.py", 22)
        head_b = self.commit_all("b")
        self.git("checkout", "main")

        result = self.run_classifier(
            [
                {"number": 7, "title": "a", "head_ref": "pr-seven-a", "head_sha": head_a, "commits": [head_a]},
                {"number": 7, "title": "b", "head_ref": "pr-seven-b", "head_sha": head_b, "commits": [head_b]},
            ]
        )
        self.assertFailClosed(result)
        self.assertIn("#7", self.output(result))

    def test_wave_order_cycle_raises_fail_closed(self):
        # Direct unit test: wave_order on synthetic cycle A <-> B raises FailClosed.
        import importlib.util
        spec = importlib.util.spec_from_file_location("classify_ratchet_prs", SCRIPT)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        results = [
            {"number": 1, "classification": "clean", "net_listed_growth": 0, "listed_growths": [], "depends_on": [2]},
            {"number": 2, "classification": "clean", "net_listed_growth": 0, "listed_growths": [], "depends_on": [1]},
        ]
        with self.assertRaises(mod.FailClosed) as ctx:
            mod.wave_order(results)
        self.assertIn("cycle", str(ctx.exception).lower())

    def test_ancestor_of_base_not_a_dependency(self):
        # PR A's head is an ancestor of base (already landed) => B has depends_on: [].
        self.make_base()
        base_sha = self.git("rev-parse", "HEAD").stdout.strip()
        # A is an old commit that is ancestor of base (use the base itself as "landed")
        head_a = base_sha
        # B is a normal PR on top of main
        self.git("checkout", "-b", "pr-b-after-a")
        self.write("src/small.py", 33)
        head_b = self.commit_all("b")
        # advance main so A is ancestor of base but B is based on old main (stale) — easier:
        # make A be the original base commit, advance main, then B is from A
        # Simpler setup:
        self.git("checkout", "main")
        # create a new commit on main so base moves forward
        self.write("src/small.py", 5)
        self.commit_all("main moves forward")
        # Now A's head (base_sha) is ancestor of base (main tip). B was built on top of A.
        report = self.parse_json(
            self.run_classifier(
                [
                    {"number": 80, "title": "A landed", "head_ref": "main", "head_sha": head_a, "commits": [head_a]},
                    {"number": 81, "title": "B", "head_ref": "pr-b-after-a", "head_sha": head_b, "commits": [head_a, head_b]},
                ]
            )
        )
        by_num = {p["number"]: p for p in report["prs"]}
        self.assertEqual(by_num[81].get("depends_on", []), [])

    def test_ancestry_detected_even_when_commit_list_omits_base_sha(self):
        # B's head descends from A's head with A's SHA omitted from B's commits => depends_on: [A].
        self.make_base()
        self.git("checkout", "-b", "pr-a2")
        self.write("src/small.py", 44)
        head_a = self.commit_all("a2")
        self.git("checkout", "-b", "pr-b2")
        self.write("src/small.py", 45)
        head_b = self.commit_all("b2")
        self.git("checkout", "main")

        report = self.parse_json(
            self.run_classifier(
                [
                    {"number": 90, "title": "A2", "head_ref": "pr-a2", "head_sha": head_a, "commits": [head_a]},
                    # commits list intentionally omits A's SHA
                    {"number": 91, "title": "B2", "head_ref": "pr-b2", "head_sha": head_b, "commits": [head_b]},
                ]
            )
        )
        by_num = {p["number"]: p for p in report["prs"]}
        self.assertIn(90, by_num[91]["depends_on"])

    def test_wave_order_sorts_by_smallest_net_listed_growth(self):
        # #1 net growth +20, #2 net growth +2 => wave order [2, 1].
        self.make_base()
        self.git("checkout", "-b", "pr-g20")
        self.write("src/big_a.py", 3220)
        head_20 = self.commit_all("g20")
        self.git("checkout", "main")
        self.git("checkout", "-b", "pr-g2")
        self.write("src/big_b.py", 3102)
        head_2 = self.commit_all("g2")
        self.git("checkout", "main")

        report = self.parse_json(
            self.run_classifier(
                [
                    {"number": 1, "title": "big", "head_ref": "pr-g20", "head_sha": head_20, "commits": [head_20]},
                    {"number": 2, "title": "small", "head_ref": "pr-g2", "head_sha": head_2, "commits": [head_2]},
                ]
            )
        )
        self.assertEqual([p["number"] for p in report["wave_order"]], [2, 1])

    # -- exit contract & verifier parity (M3) ------------------------------

    def test_malformed_field_types_fail_closed_not_typeerror(self):
        # commits: 5 and head_sha: 123 => exit 2 with FAIL: on stderr (never TypeError exit 1).
        self.make_base()
        self.git("checkout", "-b", "pr-badtypes")
        self.write("src/small.py", 11)
        head = self.commit_all("ok")
        self.git("checkout", "main")

        result = self.run_classifier(
            [{"number": 200, "title": "bad", "head_ref": "pr-badtypes", "head_sha": 123, "commits": 5}]
        )
        self.assertFailClosed(result)
        self.assertIn("FAIL:", result.stderr)
        self.assertNotIn("Traceback", result.stderr)

    def test_measure_ref_matches_verifier_for_symlink_crlf_and_no_final_newline(self):
        # Fixture with symlink (120000), CRLF, and no final newline => measure_ref(HEAD)
        # keys and sizes equal V.measure (symlink skipped, byte-level line count exact).
        import importlib.util, os
        self.make_base()
        # add a CRLF file and a no-final-newline file (tracked source files)
        p_crlf = self.repo / "src" / "crlf.py"
        p_crlf.write_bytes(b"line1\r\nline2\r\n")  # 2 lines
        p_nonl = self.repo / "src" / "nonl.py"
        p_nonl.write_bytes(b"line1\nline2")  # 2 lines, no final newline
        # symlink to a source file
        link = self.repo / "src" / "link.py"
        os.symlink("crlf.py", link)
        self.git("add", "-A")
        self.commit("add fixtures")
        # load verifier and classifier
        spec_v = importlib.util.spec_from_file_location("verify_source_size", Path(__file__).with_name("verify-source-size.py"))
        vmod = importlib.util.module_from_spec(spec_v)
        spec_v.loader.exec_module(vmod)
        spec_c = importlib.util.spec_from_file_location("classify_ratchet_prs", SCRIPT)
        cmod = importlib.util.module_from_spec(spec_c)
        spec_c.loader.exec_module(cmod)

        v_measured = vmod.measure(self.repo)
        c_measured = cmod.measure_ref(self.repo, "HEAD")
        # same keys
        self.assertEqual(set(v_measured.keys()), set(c_measured.keys()))
        # same sizes for all keys (esp. crlf and nonl)
        for k in v_measured:
            self.assertEqual(v_measured[k], c_measured[k], f"size mismatch for {k}")
        # symlink must be absent
        self.assertNotIn("src/link.py", c_measured)
        # exact counts
        self.assertEqual(c_measured["src/crlf.py"], 2)
        self.assertEqual(c_measured["src/nonl.py"], 2)

    def test_up_to_date_parity_with_verify_source_size_ci(self):
        # Up-to-date fixtures covering rules 1,2,3,6,7,8 => violation sets equal
        # verify-source-size.py ci (parity oracle).
        import importlib.util
        spec_v = importlib.util.spec_from_file_location("verify_source_size", Path(__file__).with_name("verify-source-size.py"))
        vmod = importlib.util.module_from_spec(spec_v)
        spec_v.loader.exec_module(vmod)

        def run_verifier_ci(root, baseline, base_ref):
            r = subprocess.run(
                [sys.executable, "-I", str(Path(__file__).with_name("verify-source-size.py")),
                 "ci", "--root", str(root), "--baseline", str(baseline), "--base-ref", base_ref],
                capture_output=True, text=True,
            )
            return r

        def classifier_violations(pr_entry):
            res = self.run_classifier([pr_entry])
            # classifier should report (may be ok/fail depending); parse json if ok, else none
            if res.returncode == 0:
                report = json.loads(res.stdout)
                return report["prs"][0]
            return None

        # Rule 1: new oversize file
        self.make_base()
        self.git("checkout", "-b", "r1")
        self.write("src/newbig.py", CEILING)
        h1 = self.commit_all("new oversize")
        self.git("checkout", "main")
        v1 = run_verifier_ci(self.repo, self.baseline, "main")
        # run verifier from the PR's perspective: check out PR branch content in a work context
        # easier: run ci on a repo state where HEAD is the PR head and base-ref is main
        self.git("checkout", "r1")
        v1 = run_verifier_ci(self.repo, self.baseline, "main")
        c1 = self.parse_json(self.run_classifier(
            [{"number": 301, "title": "r1", "head_ref": "r1", "head_sha": h1, "commits": [h1]}]
        ))["prs"][0]
        self.git("checkout", "main")
        self.assertEqual(c1["classification"], "new-oversize")
        v1_texts = [line for line in (v1.stdout + v1.stderr).splitlines() if line.startswith("FAIL:")]
        self.assertTrue(any("new oversize file: src/newbig.py" in t for t in v1_texts))
        self.assertTrue(any(o["path"] == "src/newbig.py" for o in c1["new_oversize_files"]))

        # Rule 2: listed file grew
        self.git("checkout", "-b", "r2")
        self.write("src/big_a.py", 3205)
        h2 = self.commit_all("grow")
        v2 = run_verifier_ci(self.repo, self.baseline, "main")
        c2 = self.parse_json(self.run_classifier(
            [{"number": 302, "title": "r2", "head_ref": "r2", "head_sha": h2, "commits": [h2]}]
        ))["prs"][0]
        self.git("checkout", "main")
        self.assertEqual(c2["classification"], "listed-growth")
        v2_texts = [line for line in (v2.stdout + v2.stderr).splitlines() if line.startswith("FAIL:")]
        self.assertTrue(any("src/big_a.py grew to 3205" in t for t in v2_texts))
        self.assertTrue(any(g["path"] == "src/big_a.py" and g["delta"] == 5 for g in c2["listed_growths"]))

        # Rule 3/7: shrunk without lowering row
        self.git("checkout", "-b", "r7")
        self.write("src/big_a.py", 3100)
        h7 = self.commit_all("shrink no lower")
        v7 = run_verifier_ci(self.repo, self.baseline, "main")
        c7 = self.parse_json(self.run_classifier(
            [{"number": 307, "title": "r7", "head_ref": "r7", "head_sha": h7, "commits": [h7]}]
        ))["prs"][0]
        self.git("checkout", "main")
        self.assertEqual(c7["classification"], "unlowered-shrink")
        v7_out = v7.stdout + v7.stderr
        self.assertIn("src/big_a.py shrank to 3100", v7_out)
        self.assertIn("lower the row", v7_out)

        # Rule 6: raised row
        self.git("checkout", "-b", "r6")
        self.write("src/big_a.py", 3300)
        self.write_baseline([("src/big_a.py", 3300), ("src/big_b.py", 3100)])
        h6 = self.commit_all("raise row")
        v6 = run_verifier_ci(self.repo, self.baseline, "main")
        c6 = self.parse_json(self.run_classifier(
            [{"number": 306, "title": "r6", "head_ref": "r6", "head_sha": h6, "commits": [h6]}]
        ))["prs"][0]
        self.git("checkout", "main")
        self.assertEqual(c6["classification"], "policy-violation")
        v6_out = v6.stdout + v6.stderr
        self.assertIn("raised from 3200 to 3300", v6_out)
        self.assertTrue(any("raised from 3200 to 3300" in t for t in c6["violations"]))

        # Rule 8: new row not a valid rename
        self.git("checkout", "-b", "r8")
        self.write("src/new_a.py", 3200)
        self.write_baseline([("src/big_a.py", 3200), ("src/big_b.py", 3100), ("src/new_a.py", 3200)])
        h8 = self.commit_all("bad new row")
        v8 = run_verifier_ci(self.repo, self.baseline, "main")
        c8 = self.parse_json(self.run_classifier(
            [{"number": 308, "title": "r8", "head_ref": "r8", "head_sha": h8, "commits": [h8]}]
        ))["prs"][0]
        self.git("checkout", "main")
        self.assertEqual(c8["classification"], "policy-violation")
        v8_out = v8.stdout + v8.stderr
        self.assertIn("new baseline row for src/new_a.py", v8_out)
        self.assertTrue(any("new baseline row for src/new_a.py" in t for t in c8["violations"]))

    def test_markdown_table_row_exact(self):
        # Exact markdown table row assertion (not substring "#"/"5"/"|").
        self.make_base()
        self.git("checkout", "-b", "pr-exact")
        self.write("src/small.py", 40)
        head = self.commit_all("clean")
        self.git("checkout", "main")

        result = self.run_classifier(
            [{"number": 5, "title": "md clean", "head_ref": "pr-exact", "head_sha": head, "commits": [head]}],
            fmt="markdown",
        )
        self.assertOk(result)
        out = result.stdout
        # exact row present
        self.assertIn("| 1 | #5 md clean | clean | 0 | - | - |", out)
        # header present
        self.assertIn("| wave | PR | class | net listed growth | depends_on | notes |", out)

    # -- Lane B-fix2: 5 surgical fixes from Re-check B3 -------------------

    def test_stale_pr_rename_without_baseline_update_reports_stale_row(self):
        # N1: git diff --name-only uses rename detection, so `git mv a.py b.py`
        # omits a.py from `changed`, leaving a.py projected at base size so
        # rule 4 (stale row) never fires => false "clean".
        # Fix: pass --no-renames so both a.py and b.py appear in changed.
        self.git("checkout", "-B", "main")
        self.write("src/a.py", 500)
        self.write_baseline([("src/a.py", 500)])
        self.track("src/a.py", "baseline.tsv")
        self.commit("base with a.py listed at 500")

        # PR renames a.py -> b.py without updating the baseline
        self.git("checkout", "-b", "pr-rename")
        self.git("mv", "src/a.py", "src/b.py")
        head = self.commit("rename a.py to b.py without baseline update")

        # Main advances with an unrelated commit (forces needs_rebase path)
        self.git("checkout", "main")
        self.write("src/unrelated.py", 10)
        self.track("src/unrelated.py")
        self.commit("main advances with unrelated commit")

        report = self.parse_json(
            self.run_classifier(
                [{"number": 500, "title": "rename", "head_ref": "pr-rename",
                  "head_sha": head, "commits": [head]}]
            )
        )
        pr = report["prs"][0]
        self.assertEqual(pr["classification"], "policy-violation")
        self.assertTrue(
            any("stale baseline row" in v and "a.py" in v for v in pr.get("violations", [])),
            f"expected stale baseline row violation naming a.py, got: {pr.get('violations')}",
        )
        self.assertNotEqual(pr["classification"], "clean")

    def test_pr_head_equal_to_base_tip_is_not_a_dependency(self):
        # N2: is_ancestor returns False for equal SHAs, so if PR #2's head ==
        # base_sha and PR #3 sits on top, #3 gets a false depends_on: [2].
        # Fix: also skip `a` when a.head == base_sha.
        self.make_base()
        base_sha = self.git("rev-parse", "HEAD").stdout.strip()

        # PR #3: one commit on top of the base tip
        self.git("checkout", "-b", "pr-3-on-top")
        self.write("src/small.py", 99)
        head_3 = self.commit_all("pr 3 on top of base tip")
        self.git("checkout", "main")

        report = self.parse_json(
            self.run_classifier(
                [
                    {"number": 2, "title": "at base tip", "head_ref": "main",
                     "head_sha": base_sha, "commits": [base_sha]},
                    {"number": 3, "title": "on top", "head_ref": "pr-3-on-top",
                     "head_sha": head_3, "commits": [base_sha, head_3]},
                ]
            )
        )
        by_num = {p["number"]: p for p in report["prs"]}
        self.assertEqual(by_num[3]["depends_on"], [])

    def test_live_mode_mixed_base_branches_fail_closed(self):
        # N3: the elif re-assigns the value already set, so nothing fails closed
        # when PRs target different base branches.
        # Fix: collect all baseRefName values; raise FailClosed if > 1 distinct
        # or if any differs from the pinned base branch name.
        # This test uses in-process mocking so the ONLY failure mode is the
        # mixed-base check itself (no git fetch or gh api involved).
        import importlib.util
        spec = importlib.util.spec_from_file_location("classify_ratchet_prs", SCRIPT)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        call_log = []

        def fake_gh_json(args):
            call_log.append(args)
            if args[:2] == ["pr", "list"]:
                return [
                    {"number": 1, "title": "a", "headRefOid": "a" * 40, "headRefName": "fa",
                     "isDraft": False, "mergeable": "MERGEABLE", "baseRefName": "main"},
                    {"number": 2, "title": "b", "headRefOid": "b" * 40, "headRefName": "fb",
                     "isDraft": False, "mergeable": "MERGEABLE", "baseRefName": "release"},
                ]
            if args[:2] == ["pr", "view"]:
                num = args[2]
                base = "main" if num == "1" else "release"
                oid = ("a" if num == "1" else "b") * 40
                return {"number": int(num), "title": num, "headRefOid": oid,
                        "headRefName": f"f{num}", "isDraft": False,
                        "mergeable": "MERGEABLE", "baseRefName": base, "commits": []}
            raise AssertionError(f"unexpected gh call (should have failed before this): {args}")

        old_gh = mod.gh_json
        mod.gh_json = fake_gh_json
        try:
            with self.assertRaises(mod.FailClosed) as ctx:
                mod.load_prs_live("Fake/Repo", self.repo, "origin/main")
            err = str(ctx.exception).lower()
            # The error must be about mixed/divergent base branches, not about
            # fetch/api/gh failures. With the bug, no FailClosed is raised here
            # at all — execution proceeds to fetch which raises AssertionError.
            self.assertTrue(
                "base" in err and ("mixed" in err or "differ" in err or "diverg" in err
                                   or "multiple" in err or "match" in err),
                f"expected mixed-base error, got: {ctx.exception}",
            )
            # Verify we never reached the fetch/api stage
            self.assertFalse(any(a[:1] == ["api"] for a in call_log),
                             "should fail before any gh api call")
        finally:
            mod.gh_json = old_gh

    def test_classification_is_structural_not_substring_dependent(self):
        # B2-P3: replace fragile substring checks ("grew to", "shrank to" +
        # "lower the row", "new oversize file:") with structural classification
        # computed from (measured, rows, ref_rows, violations).
        # Each case mocks V.evaluate with DELIBERATELY MISLEADING wording that
        # would cause the old substring-based code to misclassify.
        import importlib.util
        spec = importlib.util.spec_from_file_location("classify_ratchet_prs", SCRIPT)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        original_evaluate = mod.V.evaluate
        try:
            self.make_base()
            base_sha = self.git("rev-parse", "main").stdout.strip()

            # Case 1: listed-growth. Mock returns a violation whose text does
            # NOT contain "grew to" — old code keeps it in other_violations and
            # misclassifies as "policy-violation". Structural code must ignore
            # the message text and return "listed-growth".
            self.git("checkout", "-b", "pr-slg")
            self.write("src/big_a.py", 3205)
            head_lg = self.commit_all("grow listed")
            self.git("checkout", "main")

            def mock_growth_opaque(measured, rows, ref_rows):
                return ([("src/big_a.py", "xyz opaque wording no keyword match")], [])

            mod.V.evaluate = mock_growth_opaque
            r = mod.classify_pr(
                self.repo, "baseline.tsv", "main", base_sha,
                {"number": 901, "title": "t", "head_sha": head_lg, "commits": [head_lg]},
            )
            self.assertEqual(r["classification"], "listed-growth",
                             f"case 1 (listed-growth): got {r['classification']}")

            # Case 2: policy-violation (rule 6 row raise). Mock returns a
            # violation whose text CONTAINS "grew to" — old code filters it out
            # of other_violations and misclassifies as "listed-growth".
            # Structural code must detect the row raise and return
            # "policy-violation".
            self.git("checkout", "-b", "pr-spv")
            self.write("src/big_a.py", 3300)
            self.write_baseline([("src/big_a.py", 3300), ("src/big_b.py", 3100)])
            head_pv = self.commit_all("grow and raise row")
            self.git("checkout", "main")

            def mock_policy_disguised_as_growth(measured, rows, ref_rows):
                return ([("src/big_a.py", "src/big_a.py grew to 3300 lines somehow")], [])

            mod.V.evaluate = mock_policy_disguised_as_growth
            r = mod.classify_pr(
                self.repo, "baseline.tsv", "main", base_sha,
                {"number": 902, "title": "t", "head_sha": head_pv, "commits": [head_pv]},
            )
            self.assertEqual(r["classification"], "policy-violation",
                             f"case 2 (policy-violation): got {r['classification']}")

            # Case 3: new-oversize. Mock returns opaque wording that does NOT
            # start with "new oversize file:" — old code would keep it in
            # other_violations, but new_oversize takes precedence anyway.
            # The structural path must also return "new-oversize".
            self.git("checkout", "-b", "pr-sno")
            self.write("src/struct_huge.py", CEILING)
            head_no = self.commit_all("add oversize")
            self.git("checkout", "main")

            mod.V.evaluate = lambda m, r_, rr: ([("zzz.py", "totally opaque")], [])
            r = mod.classify_pr(
                self.repo, "baseline.tsv", "main", base_sha,
                {"number": 903, "title": "t", "head_sha": head_no, "commits": [head_no]},
            )
            self.assertEqual(r["classification"], "new-oversize",
                             f"case 3 (new-oversize): got {r['classification']}")

            # Case 4: unlowered-shrink. Mock returns a violation whose text
            # contains "shrank to" but NOT "lower the row" — old code keeps it
            # in other_violations and misclassifies as "policy-violation".
            # Structural code must return "unlowered-shrink".
            self.git("checkout", "-b", "pr-sus")
            self.write("src/big_a.py", 3100)
            head_us = self.commit_all("shrink no lower")
            self.git("checkout", "main")

            def mock_shrink_partial_match(measured, rows, ref_rows):
                # Contains "shrank to" but not "lower the row" — old filter:
                # `"shrank to" in t and "lower the row" in t` is False, so this
                # stays in other_violations => old code says "policy-violation".
                return ([("src/big_a.py", "src/big_a.py shrank to 3100 lines")], [])

            mod.V.evaluate = mock_shrink_partial_match
            r = mod.classify_pr(
                self.repo, "baseline.tsv", "main", base_sha,
                {"number": 904, "title": "t", "head_sha": head_us, "commits": [head_us]},
            )
            self.assertEqual(r["classification"], "unlowered-shrink",
                             f"case 4 (unlowered-shrink): got {r['classification']}")

        finally:
            mod.V.evaluate = original_evaluate

    # -- Re-check B4: fail-closed violation backstop & baseRefName guard ----

    def test_over_lowered_row_below_actual_reports_policy_violation(self):
        # Repro S1: base lists big_a.rs at 3200; the PR lowers the row to 3100
        # while the file is 3150 (<= ref_rows 3200, > rows 3100). The verifier
        # rejects the tree (rule 2: file above its lowered row); the classifier
        # must report policy-violation, never "clean".
        self.git("checkout", "-B", "main")
        self.write("big_a.rs", 3200)
        self.write("small.rs", 10)
        self.write_baseline([("big_a.rs", 3200)])
        self.track("big_a.rs", "small.rs", "baseline.tsv")
        self.commit("base lists big_a.rs at 3200")

        self.git("checkout", "-b", "pr-over-lowered")
        self.write("big_a.rs", 3150)
        self.write_baseline([("big_a.rs", 3100)])  # row lowered below actual size
        head = self.commit_all("shrink to 3150 and lower row to 3100")

        # Evidence: the verifier rejects this tree (exit 1).
        verifier = Path(__file__).with_name("verify-source-size.py")
        v = subprocess.run(
            [sys.executable, "-I", str(verifier), "ci", "--root", str(self.repo),
             "--baseline", str(self.baseline), "--base-ref", "main"],
            capture_output=True, text=True,
        )
        self.assertEqual(
            v.returncode, 1,
            f"verifier should reject the S1 tree:\n{v.stdout}\n{v.stderr}",
        )
        self.git("checkout", "main")

        report = self.parse_json(
            self.run_classifier(
                [{"number": 930, "title": "over-lowered", "head_ref": "pr-over-lowered",
                  "head_sha": head, "commits": [head]}]
            )
        )
        pr = report["prs"][0]
        self.assertEqual(
            pr["classification"], "policy-violation",
            f"S1 must not classify clean; got {pr['classification']!r}",
        )
        self.assertNotEqual(pr["classification"], "clean")
        self.assertTrue(pr["violations"], "expected non-empty violations for S1")

    def test_ratchet_introducing_pr_exceeding_own_row_reports_policy_violation(self):
        # Repro S2: the merge base has no baseline (ref_rows is None) — this PR
        # introduces the ratchet — but its new row big_a.rs=3200 sits below the
        # file's actual 3205 lines. The verifier rejects (rule 2); the
        # classifier must report policy-violation, never "clean".
        self.git("checkout", "-B", "main")
        self.write("big_a.rs", 3205)
        self.write("small.rs", 10)
        self.track("big_a.rs", "small.rs")
        self.commit("pre-ratchet base (no baseline)")

        self.git("checkout", "-b", "pr-introduces-ratchet")
        self.write_baseline([("big_a.rs", 3200)])  # row below actual 3205
        self.track("baseline.tsv")
        head = self.commit("introduce ratchet with row under file size")

        # Evidence: the verifier rejects this tree (exit 1; the merge base has
        # no baseline, so rules 1-5 apply and rule 2 fires: 3205 > row 3200).
        verifier = Path(__file__).with_name("verify-source-size.py")
        v = subprocess.run(
            [sys.executable, "-I", str(verifier), "ci", "--root", str(self.repo),
             "--baseline", str(self.baseline), "--base-ref", "main"],
            capture_output=True, text=True,
        )
        self.assertEqual(
            v.returncode, 1,
            f"verifier should reject the S2 tree:\n{v.stdout}\n{v.stderr}",
        )

        # Stay on the PR branch: the working-tree baseline copy must exist for
        # the classifier's early load_baseline validation (main has none).
        report = self.parse_json(
            self.run_classifier(
                [{"number": 931, "title": "introduce ratchet",
                  "head_ref": "pr-introduces-ratchet",
                  "head_sha": head, "commits": [head]}]
            )
        )
        pr = report["prs"][0]
        self.assertEqual(
            pr["classification"], "policy-violation",
            f"S2 must not classify clean; got {pr['classification']!r}",
        )
        self.assertNotEqual(pr["classification"], "clean")
        self.assertTrue(pr["violations"], "expected non-empty violations for S2")

    def test_opaque_verifier_violation_fail_closed_backstop(self):
        # B4-P1 backstop: any V.evaluate violation beyond the structurally
        # explained categories (listed growth / unlowered shrink / new
        # oversize) forces policy-violation — never "clean" — with zero
        # substring coupling to violation text.
        import importlib.util
        spec = importlib.util.spec_from_file_location("classify_ratchet_prs", SCRIPT)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        original_evaluate = mod.V.evaluate
        try:
            self.git("checkout", "-B", "main")
            self.write("big_a.rs", 3200)
            self.write("small.rs", 10)
            self.write_baseline([("big_a.rs", 3200)])
            self.track("big_a.rs", "small.rs", "baseline.tsv")
            base_sha = self.commit("base lists big_a.rs at 3200")

            with self.subTest(case="A: opaque violation on structurally clean tree"):
                self.git("checkout", "-b", "pr-opaque-clean")
                self.write("small.rs", 20)
                head_a = self.commit_all("clean touch")
                self.git("checkout", "main")

                mod.V.evaluate = lambda m, r_, rr: (
                    [("src/foo.rs", "opaque future verifier rule")], []
                )
                r = mod.classify_pr(
                    self.repo, "baseline.tsv", "main", base_sha,
                    {"number": 940, "title": "t", "head_sha": head_a, "commits": [head_a]},
                )
                self.assertEqual(
                    r["classification"], "policy-violation",
                    f"case A: got {r['classification']!r}",
                )
                self.assertNotEqual(r["classification"], "clean")

            with self.subTest(case="B: two opaque violations vs one explained growth"):
                self.git("checkout", "-b", "pr-opaque-growth")
                self.write("big_a.rs", 3250)  # listed growth 3200 -> 3250
                head_b = self.commit_all("grow listed")
                self.git("checkout", "main")

                mod.V.evaluate = lambda m, r_, rr: (
                    [("big_a.rs", "opaque growth"),
                     ("big_a.rs", "opaque extra violation")], []
                )
                r = mod.classify_pr(
                    self.repo, "baseline.tsv", "main", base_sha,
                    {"number": 941, "title": "t", "head_sha": head_b, "commits": [head_b]},
                )
                self.assertEqual(
                    r["classification"], "policy-violation",
                    f"case B (2 actual vs 1 explained on big_a.rs): "
                    f"got {r['classification']!r}",
                )
        finally:
            mod.V.evaluate = original_evaluate

    def test_live_mode_non_string_base_ref_name_raises_fail_closed(self):
        # B4-P3: non-string baseRefName from gh JSON must raise FailClosed
        # naming baseRefName — never TypeError (unhashable list) and never a
        # misleading "differs from pinned base" error.
        import importlib.util
        spec = importlib.util.spec_from_file_location("classify_ratchet_prs", SCRIPT)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        for bad in (["main"], 123):
            with self.subTest(baseRefName=bad):
                def fake_gh_json(args, _bad=bad):
                    if args[:2] == ["pr", "list"]:
                        return [{"number": 1, "title": "a", "headRefOid": "a" * 40,
                                 "headRefName": "fa", "isDraft": False,
                                 "mergeable": "MERGEABLE", "baseRefName": _bad}]
                    if args[:2] == ["pr", "view"]:
                        return {"number": 1, "title": "a", "headRefOid": "a" * 40,
                                "headRefName": "fa", "isDraft": False,
                                "mergeable": "MERGEABLE", "baseRefName": _bad,
                                "commits": []}
                    raise AssertionError(f"unexpected gh call: {args}")

                old_gh = mod.gh_json
                mod.gh_json = fake_gh_json
                try:
                    with self.assertRaises(mod.FailClosed) as ctx:
                        mod.load_prs_live("Fake/Repo", self.repo, "origin/main")
                    self.assertNotIsInstance(ctx.exception, TypeError)
                    self.assertIn("baseRefName", str(ctx.exception))
                finally:
                    mod.gh_json = old_gh

    # -- Codex P2 findings (TDD red-first) ----------------------------------

    def test_stale_pr_emptied_listed_file_does_not_free_rename_slot(self):
        # P2 #1: the stale-PR projection does `if size > 0: measured[f] = size`,
        # which drops any tracked 0-line file. A stale PR that empties a listed
        # 3200-line a.py in place to 0 bytes (without deleting it) projects
        # a.py as absent, so rule 8 sees a.py as "removed row frees a slot" and
        # wrongly approves a new b.py row => false "clean" while the real
        # verifier rejects with rule 8.
        self.git("checkout", "-B", "main")
        self.write("src/a.py", 3200)
        self.write("src/empty.py", 0)  # 0-byte tracked file
        self.write_baseline([("src/a.py", 3200)])
        self.track("src/a.py", "src/empty.py", "baseline.tsv")
        self.commit("base: a.py listed at 3200, empty.py tracked at 0 bytes")

        # PR branch 1: empty a.py in place (still tracked, 0 bytes), create
        # b.py at 3200 lines, move the baseline row from a.py to b.py.
        self.git("checkout", "-b", "pr-emptied")
        (self.repo / "src" / "a.py").write_text("")  # empty in place, still tracked
        self.write("src/b.py", 3200)
        self.write_baseline([("src/b.py", 3200)])
        head = self.commit_all("empty a.py, add b.py, move baseline row")

        # PR branch 2 (from the same base): empty a.py in place WITHOUT
        # touching baseline.tsv. The row for a.py stays, and a.py is still a
        # tracked (0-line) file, so this is unlowered-shrink (rule 7), NOT a
        # stale-row policy-violation (rule 4).
        self.git("checkout", "main")
        self.git("checkout", "-b", "pr-emptied-no-baseline")
        (self.repo / "src" / "a.py").write_text("")
        head2 = self.commit_all("empty a.py without touching baseline")

        # Advance main on an unrelated file so needs_rebase=True for both PRs.
        self.git("checkout", "main")
        self.write("src/unrelated.py", 10)
        self.track("src/unrelated.py")
        self.commit("main advances unrelated")

        # Canonical oracle: the real verifier must reject the PR head (exit 1).
        self.git("checkout", "pr-emptied")
        verifier = Path(__file__).with_name("verify-source-size.py")
        v = subprocess.run(
            [sys.executable, "-I", str(verifier), "ci", "--root", str(self.repo),
             "--baseline", str(self.baseline), "--base-ref", "main"],
            capture_output=True, text=True,
        )
        self.assertEqual(
            v.returncode, 1,
            f"verifier should reject the emptied-a.py tree:\n{v.stdout}\n{v.stderr}",
        )
        self.git("checkout", "main")

        # The classifier must agree: policy-violation, never "clean".
        report = self.parse_json(
            self.run_classifier(
                [{"number": 950, "title": "emptied", "head_ref": "pr-emptied",
                  "head_sha": head, "commits": [head]}]
            )
        )
        pr = report["prs"][0]
        self.assertTrue(pr["needs_rebase"])
        self.assertEqual(
            pr["classification"], "policy-violation",
            f"emptied listed file must not free a rename slot; got {pr['classification']!r}",
        )
        self.assertNotEqual(pr["classification"], "clean")
        self.assertTrue(pr["violations"], "expected non-empty violations")

        # Sub-case: emptying without touching baseline.tsv is unlowered-shrink.
        report2 = self.parse_json(
            self.run_classifier(
                [{"number": 951, "title": "emptied no baseline", "head_ref": "pr-emptied-no-baseline",
                  "head_sha": head2, "commits": [head2]}]
            )
        )
        pr2 = report2["prs"][0]
        self.assertTrue(pr2["needs_rebase"])
        self.assertEqual(
            pr2["classification"], "unlowered-shrink",
            f"emptying a listed file without lowering its row is unlowered-shrink, "
            f"not stale-row policy-violation; got {pr2['classification']!r}",
        )
        self.assertTrue(pr2["unlowered_shrinks"])
        shrink = pr2["unlowered_shrinks"][0]
        self.assertEqual(shrink["path"], "src/a.py")
        self.assertEqual(shrink["head"], 0)

    def test_measure_ref_large_batch_does_not_deadlock(self):
        # P2 #2: measure_ref writes every OID to proc.stdin before reading
        # proc.stdout. With enough files both OS pipe buffers (~64 KiB) fill:
        # the parent blocks on stdin.write while git blocks on stdout.write.
        # Fix: interleave write+flush with reading each object's response.
        import importlib.util
        big_repo = self.root / "bigrepo"
        big_repo.mkdir()
        subprocess.run(["git", "init", "-q"], cwd=big_repo, check=True, capture_output=True)
        subprocess.run(["git", "config", "user.email", "fixture@example.invalid"],
                       cwd=big_repo, check=True, capture_output=True)
        subprocess.run(["git", "config", "user.name", "fixture"],
                       cwd=big_repo, check=True, capture_output=True)

        num_files = 3500  # ~143 KiB stdin OIDs; exceeds OS pipe buffer + Python buffer
        lines_per_file = 125  # 250 bytes each => ~1 MiB stdout blob data
        expected = {}
        for i in range(num_files):
            rel = f"src/file_{i:04d}.py"
            p = big_repo / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text("x\n" * lines_per_file)
            expected[rel] = lines_per_file
        subprocess.run(["git", "add", "-A"], cwd=big_repo, check=True, capture_output=True)
        subprocess.run(["git", "commit", "-q", "-m", "big batch"],
                       cwd=big_repo, check=True, capture_output=True)

        child_script = (
            "import importlib.util, json, sys\n"
            f"spec = importlib.util.spec_from_file_location('clr', {str(SCRIPT)!r})\n"
            "mod = importlib.util.module_from_spec(spec)\n"
            "spec.loader.exec_module(mod)\n"
            f"result = mod.measure_ref({str(big_repo)!r}, 'HEAD')\n"
            "sys.stdout.write(json.dumps(result))\n"
        )
        # Pre-fix this deadlocks and raises TimeoutExpired (RED).
        # Post-fix it completes well within the timeout (GREEN).
        proc = subprocess.run(
            [sys.executable, "-I", "-c", child_script],
            capture_output=True, text=True, timeout=15,
        )
        self.assertEqual(proc.returncode, 0, f"measure_ref child failed:\n{proc.stderr}")
        measured = json.loads(proc.stdout)
        self.assertEqual(len(measured), num_files,
                         f"expected {num_files} files, got {len(measured)}")
        for rel, count in expected.items():
            self.assertEqual(measured.get(rel), count, f"wrong line count for {rel}")

    def test_bare_origin_side_clone_works_under_init_default_branch_master(self):
        # P2 #3: when init.defaultBranch=master, `git init --bare` leaves
        # origin.git/HEAD pointing at refs/heads/master, so `git clone origin
        # side` checks out nothing and writing files raises FileNotFoundError.
        # Fix: pin origin HEAD to refs/heads/main and clone with --branch main.
        # This test runs the fixture setup under an env that forces master.
        import os
        env = dict(os.environ)
        env["GIT_CONFIG_COUNT"] = "1"
        env["GIT_CONFIG_KEY_0"] = "init.defaultBranch"
        env["GIT_CONFIG_VALUE_0"] = "master"

        origin = self.root / "origin_master.git"
        subprocess.run(["git", "init", "--bare", "-q", str(origin)],
                       check=True, capture_output=True, env=env)
        # Pin HEAD to main regardless of init.defaultBranch.
        subprocess.run(["git", "--git-dir", str(origin), "symbolic-ref", "HEAD", "refs/heads/main"],
                       check=True, capture_output=True, env=env)

        local = self.root / "local_master"
        subprocess.run(["git", "clone", "-q", str(origin), str(local)],
                       check=True, capture_output=True, env=env)
        subprocess.run(["git", "-C", str(local), "config", "user.email", "fixture@example.invalid"],
                       check=True, capture_output=True, env=env)
        subprocess.run(["git", "-C", str(local), "config", "user.name", "fixture"],
                       check=True, capture_output=True, env=env)
        (local / "src").mkdir(parents=True, exist_ok=True)
        (local / "src" / "big_a.py").write_text("x\n" * 3200)
        (local / "baseline.tsv").write_text("src/big_a.py\t3200\n")
        subprocess.run(["git", "-C", str(local), "checkout", "-B", "main"],
                       check=True, capture_output=True, env=env)
        subprocess.run(["git", "-C", str(local), "add", "-A"],
                       check=True, capture_output=True, env=env)
        subprocess.run(["git", "-C", str(local), "commit", "-q", "-m", "base"],
                       check=True, capture_output=True, env=env)
        subprocess.run(["git", "-C", str(local), "push", "-q", "-u", "origin", "main"],
                       check=True, capture_output=True, env=env)

        # Side clone must check out main's tree (not fail with FileNotFoundError).
        side = self.root / "side_master"
        subprocess.run(["git", "clone", "-q", "--branch", "main", str(origin), str(side)],
                       check=True, capture_output=True, env=env)
        # This write must succeed: src/ exists because main was checked out.
        (side / "src" / "small.py").write_text("x\n" * 20)
        self.assertTrue((side / "src" / "small.py").is_file())

    # -- Review findings (TDD red-first) -------------------------------------

    def test_self_test_flag_invokes_test_suite_and_fails_closed_if_missing(self):
        # #1022's eval-ratchet-governance.sh runs
        # `python3 -I scripts/classify-ratchet-prs.py --self-test`, which
        # currently exits 2 (unrecognized arguments). Add a --self-test flag
        # that invokes the test suite via subprocess and propagates its exit
        # code; fail closed (exit 2) if the test file is missing.
        import importlib.util
        import io
        from unittest import mock
        spec = importlib.util.spec_from_file_location("classify_ratchet_prs", SCRIPT)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        expected_cmd = [sys.executable, "-I",
                        str(SCRIPT.resolve().parent / "test_classify_ratchet_prs.py")]

        # Case 1: subprocess returns 0 -> main returns 0
        with mock.patch.object(mod.subprocess, "run") as mock_run:
            mock_run.return_value = mock.Mock(returncode=0)
            rc = mod.main(["--self-test"])
            self.assertEqual(rc, 0, "expected exit 0 when test suite passes")
            mock_run.assert_called_once_with(expected_cmd)

        # Case 2: subprocess returns 1 -> main returns 1 (propagated)
        with mock.patch.object(mod.subprocess, "run") as mock_run:
            mock_run.return_value = mock.Mock(returncode=1)
            rc = mod.main(["--self-test"])
            self.assertEqual(rc, 1, "expected exit 1 propagated from test suite")
            mock_run.assert_called_once_with(expected_cmd)

        # Case 3: test file missing -> fail closed exit 2 with FAIL on stderr
        stderr_buf = io.StringIO()
        with mock.patch.object(Path, "is_file", return_value=False):
            with mock.patch("sys.stderr", stderr_buf):
                rc = mod.main(["--self-test"])
        self.assertEqual(rc, 2, "expected fail-closed exit 2 when test file missing")
        self.assertIn("FAIL", stderr_buf.getvalue())

    def test_stale_pr_independent_shrinks_project_row_and_stay_clean(self):
        # When both main and a stale PR independently shrink the
        # same listed file, the row projection must match the measured
        # projection (base + head - merge_base) instead of copying the head
        # row verbatim, which falsely reports policy-violation.

        with self.subTest(case="A: independent shrinks project row linearly"):
            # big.rs 4000 (row 4000); main shrinks to 3800 (row 3800);
            # stale PR shrinks to 3900 (row 3900).
            # measured projects to 3800 + 3900 - 4000 = 3700.
            # rows must project to 3800 + 3900 - 4000 = 3700 (not head's 3900).
            self.git("checkout", "-B", "main")
            self.write("src/big.rs", 4000)
            self.write_baseline([("src/big.rs", 4000)])
            self.track("src/big.rs", "baseline.tsv")
            self.commit("base: big.rs at 4000, row 4000")

            self.git("checkout", "-b", "pr-shrink-3900")
            self.write("src/big.rs", 3900)
            self.write_baseline([("src/big.rs", 3900)])
            head = self.commit_all("PR shrinks big.rs to 3900, row 3900")

            self.git("checkout", "main")
            self.write("src/big.rs", 3800)
            self.write_baseline([("src/big.rs", 3800)])
            self.commit_all("main shrinks big.rs to 3800, row 3800")

            report = self.parse_json(
                self.run_classifier(
                    [{"number": 960, "title": "stale independent shrink",
                      "head_ref": "pr-shrink-3900", "head_sha": head,
                      "commits": [head]}]
                )
            )
            pr = report["prs"][0]
            self.assertTrue(pr["needs_rebase"])
            self.assertEqual(
                pr["classification"], "clean",
                f"independent shrinks must project row linearly; "
                f"got {pr['classification']!r} violations={pr['violations']}",
            )
            self.assertIn("src/big.rs", pr["approximate"])

        with self.subTest(case="B: byte-identical shrink on both sides"):
            # big.rs 4000 -> both main and PR shrink to identical 3800
            # content (row 3800). The row must NOT be double-subtracted
            # (3800 + 3800 - 4000 = 3600 would be wrong).
            self.git("checkout", "-B", "main")
            self.write("src/big.rs", 4000)
            self.write_baseline([("src/big.rs", 4000)])
            self.track("src/big.rs", "baseline.tsv")
            self.commit("base: big.rs at 4000, row 4000")

            self.git("checkout", "-b", "pr-shrink-identical")
            self.write("src/big.rs", 3800)
            self.write_baseline([("src/big.rs", 3800)])
            head = self.commit_all("PR shrinks to 3800")

            self.git("checkout", "main")
            self.write("src/big.rs", 3800)  # identical content
            self.write_baseline([("src/big.rs", 3800)])
            self.commit_all("main shrinks to identical 3800")

            report = self.parse_json(
                self.run_classifier(
                    [{"number": 961, "title": "byte-identical shrink",
                      "head_ref": "pr-shrink-identical", "head_sha": head,
                      "commits": [head]}]
                )
            )
            pr = report["prs"][0]
            self.assertTrue(pr["needs_rebase"])
            self.assertEqual(
                pr["classification"], "clean",
                f"byte-identical shrink must not double-subtract; "
                f"got {pr['classification']!r} violations={pr['violations']}",
            )

        with self.subTest(case="C: PR raises row while main shrinks"):
            # big.rs 4000 -> main shrinks to 3800 (row 3800);
            # PR grows to 4050 and raises row to 4050.
            # Rule 6 must still catch the raised row => policy-violation.
            self.git("checkout", "-B", "main")
            self.write("src/big.rs", 4000)
            self.write_baseline([("src/big.rs", 4000)])
            self.track("src/big.rs", "baseline.tsv")
            self.commit("base: big.rs at 4000, row 4000")

            self.git("checkout", "-b", "pr-grow-4050")
            self.write("src/big.rs", 4050)
            self.write_baseline([("src/big.rs", 4050)])
            head = self.commit_all("PR grows to 4050, raises row to 4050")

            self.git("checkout", "main")
            self.write("src/big.rs", 3800)
            self.write_baseline([("src/big.rs", 3800)])
            self.commit_all("main shrinks to 3800, row 3800")

            report = self.parse_json(
                self.run_classifier(
                    [{"number": 962, "title": "PR raises row while main shrinks",
                      "head_ref": "pr-grow-4050", "head_sha": head,
                      "commits": [head]}]
                )
            )
            pr = report["prs"][0]
            self.assertTrue(pr["needs_rebase"])
            self.assertEqual(
                pr["classification"], "policy-violation",
                f"Rule 6 must still catch raised row; "
                f"got {pr['classification']!r}",
            )

    def test_read_baseline_text_at_ref_fails_closed_on_git_error(self):
        # read_baseline_text_at_ref currently swallows real git
        # errors (rc != 0 from ls-tree, or FailClosed from git show) and
        # returns None, silently disabling rules 6-8. It must fail closed.
        import importlib.util
        from unittest import mock
        spec = importlib.util.spec_from_file_location("classify_ratchet_prs", SCRIPT)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        with self.subTest(case="A: git ls-tree fails (rc != 0)"):
            with mock.patch.object(
                mod, "git_optional",
                return_value=(128, b"", "fatal: bad object"),
            ):
                with self.assertRaises(mod.FailClosed) as ctx:
                    mod.read_baseline_text_at_ref(self.repo, "abc123", "baseline.tsv")
                self.assertIn("ls-tree", str(ctx.exception).lower())

        with self.subTest(case="B: ls-tree ok but git show fails"):
            with mock.patch.object(
                mod, "git_optional",
                return_value=(0, b"100644 blob deadbeef\tbaseline.tsv\0", ""),
            ):
                with mock.patch.object(
                    mod, "git",
                    side_effect=mod.FailClosed("corrupt blob"),
                ):
                    with self.assertRaises(mod.FailClosed):
                        mod.read_baseline_text_at_ref(self.repo, "abc123", "baseline.tsv")


    # -- Stale-rename wave-order fix (#1023, TDD red-first) ------------------

    def test_stale_pr_editing_file_renamed_on_main_reports_stale_base_path(self):
        # #1023: src/big.rs 4000 lines (row 4000); PR appends 50
        # lines (head 4050); main renames src/big.rs -> src/big2.rs and moves
        # the row. The stale PR edits a path that no longer exists on base,
        # so the rebased projection cannot be verified — must NOT be clean.
        self.git("checkout", "-B", "main")
        self.write("src/big.rs", 4000)
        self.write_baseline([("src/big.rs", 4000)])
        self.track("src/big.rs", "baseline.tsv")
        self.commit("base: big.rs at 4000, row 4000")

        self.git("checkout", "-b", "pr-stale-rename")
        self.write("src/big.rs", 4050)  # PR appends 50 lines
        head = self.commit_all("PR appends 50 lines to big.rs")

        self.git("checkout", "main")
        self.git("mv", "src/big.rs", "src/big2.rs")
        self.write_baseline([("src/big2.rs", 4000)])
        self.commit_all("main renames big.rs -> big2.rs, moves row")

        pr = self._run_single_pr(970, "stale rename", "pr-stale-rename", head)
        self.assertTrue(pr["needs_rebase"])
        self.assertNotEqual(
            pr["classification"], "clean",
            f"stale PR editing a file main renamed must NOT be clean; "
            f"got {pr['classification']!r} violations={pr['violations']}",
        )
        self.assertEqual(
            pr["classification"], "policy-violation",
            f"expected policy-violation, got {pr['classification']!r}",
        )
        self.assertTrue(
            any("stale base path" in v and "src/big.rs" in v
                for v in pr.get("violations", [])),
            f"expected 'stale base path' violation naming src/big.rs, "
            f"got: {pr.get('violations')}",
        )

    def test_stale_pr_deleting_file_renamed_on_main_stays_clean(self):
        # #1023 control: a stale PR that ALSO deletes the file main
        # renamed away remains clean — the post-rebase state has no big.rs
        # on either side, so there is nothing unverifiable.
        self.git("checkout", "-B", "main")
        self.write("src/big.rs", 4000)
        self.write_baseline([("src/big.rs", 4000)])
        self.track("src/big.rs", "baseline.tsv")
        self.commit("base: big.rs at 4000, row 4000")

        self.git("checkout", "-b", "pr-stale-delete")
        self.git("rm", "-q", "src/big.rs")
        self.write_baseline([])
        head = self.commit_all("PR deletes big.rs and removes row")

        self.git("checkout", "main")
        self.git("mv", "src/big.rs", "src/big2.rs")
        self.write_baseline([("src/big2.rs", 4000)])
        self.commit_all("main renames big.rs -> big2.rs, moves row")

        pr = self._run_single_pr(971, "stale delete", "pr-stale-delete", head)
        self.assertTrue(pr["needs_rebase"])
        self.assertEqual(
            pr["classification"], "clean",
            f"stale PR deleting the renamed file should stay clean; "
            f"got {pr['classification']!r} violations={pr['violations']}",
        )

    def test_stale_pr_leaving_deleted_on_main_file_untouched_stays_clean(self):
        # #1023 control: a stale PR that does NOT touch a file main
        # deleted remains clean — the file is not in `changed`, so it cannot
        # be a stale moved path.
        self.git("checkout", "-B", "main")
        self.write("src/big.rs", 4000)
        self.write("src/small.rs", 10)
        self.write_baseline([("src/big.rs", 4000)])
        self.track("src/big.rs", "src/small.rs", "baseline.tsv")
        self.commit("base: big.rs at 4000 (row 4000), small.rs at 10")

        self.git("checkout", "-b", "pr-stale-untouched")
        self.write("src/small.rs", 20)  # PR touches only small.rs
        head = self.commit_all("PR touches small.rs only")

        self.git("checkout", "main")
        self.git("rm", "-q", "src/big.rs")
        self.write_baseline([])
        self.commit_all("main deletes big.rs and removes row")

        pr = self._run_single_pr(972, "stale untouched", "pr-stale-untouched", head)
        self.assertTrue(pr["needs_rebase"])
        self.assertEqual(
            pr["classification"], "clean",
            f"stale PR not touching the deleted file should stay clean; "
            f"got {pr['classification']!r} violations={pr['violations']}",
        )

    def test_stale_pr_adding_brand_new_file_is_clean(self):
        # Case (c): a stale PR that adds a brand-new measured file
        # (absent at merge-base and on base) is NOT a stale base path — the
        # file never existed at merge-base, so there is nothing unverifiable.
        self.git("checkout", "-B", "main")
        self.write("src/existing.rs", 10)
        self.write_baseline([])
        self.track("src/existing.rs", "baseline.tsv")
        self.commit("base: existing.rs only")

        self.git("checkout", "-b", "pr-stale-newfile")
        self.write("src/brand_new.rs", 50)  # brand-new file, not at merge-base
        head = self.commit_all("PR adds brand_new.rs")

        self.git("checkout", "main")
        self.write("src/other.rs", 5)
        self.commit_all("main advances independently")

        pr = self._run_single_pr(973, "stale newfile", "pr-stale-newfile", head)
        self.assertTrue(pr["needs_rebase"])
        self.assertEqual(
            pr["classification"], "clean",
            f"stale PR adding a brand-new file should be clean; "
            f"got {pr['classification']!r} violations={pr['violations']}",
        )
        self.assertFalse(
            any("stale base path" in v for v in pr.get("violations", [])),
            f"brand-new file must NOT be flagged as stale base path; "
            f"got: {pr.get('violations')}",
        )

    def test_stale_pr_editing_non_measured_file_renamed_on_main_is_clean(self):
        # Case (d): a stale PR that edits a non-measured .md file
        # which main renamed away is NOT a stale base path — .md is not a
        # measured extension, so the ratchet never tracks it.
        self.git("checkout", "-B", "main")
        self.write("docs/guide.md", 20)
        self.write("src/app.rs", 10)
        self.write_baseline([])
        self.track("docs/guide.md", "src/app.rs", "baseline.tsv")
        self.commit("base: guide.md (non-measured) + app.rs")

        self.git("checkout", "-b", "pr-stale-md")
        self.write("docs/guide.md", 30)  # PR edits the .md file
        head = self.commit_all("PR edits guide.md")

        self.git("checkout", "main")
        self.git("mv", "docs/guide.md", "docs/manual.md")
        self.commit_all("main renames guide.md -> manual.md")

        pr = self._run_single_pr(974, "stale md", "pr-stale-md", head)
        self.assertTrue(pr["needs_rebase"])
        self.assertEqual(
            pr["classification"], "clean",
            f"stale PR editing a non-measured .md renamed on main should be clean; "
            f"got {pr['classification']!r} violations={pr['violations']}",
        )
        self.assertFalse(
            any("stale base path" in v for v in pr.get("violations", [])),
            f"non-measured .md must NOT be flagged as stale base path; "
            f"got: {pr.get('violations')}",
        )

    # -- Stale PR edits file whose merge-base baseline row main removed (#1026) --

    def test_stale_pr_removed_row_on_base_reports_stale_base_path(self):
        # (mb_files, mb_rows, pr_files, pr_rows, base_files, base_rows, expected, stale)
        split_base = ([("src/big.rs", 100), ("src/big_x.rs", 3900)], [("src/big_x.rs", 3900)])
        cases = [
            ([("src/big.rs", 4000)], [("src/big.rs", 4000)],
             [("src/big.rs", 4050)], None, *split_base, "policy-violation", True),
            ([("src/big.rs", 4000)], [("src/big.rs", 4000)],
             [("src/big.rs", 3900)], [("src/big.rs", 3900)], *split_base, "policy-violation", True),
            ([("src/big.rs", 4000), ("src/other.rs", 10)], [("src/big.rs", 4000)],
             [("src/other.rs", 20)], None, *split_base, "clean", False),
            ([("src/big.rs", 4000)], [("src/big.rs", 4000)],
             [("src/big.rs", 100), ("src/big_x.rs", 3900)], [("src/big_x.rs", 3900)],
             *split_base, "clean", False),
            ([("src/small.rs", 500)], [],
             [("src/small.rs", 550)], None, [("src/small.rs", 100)], [], "clean", False),
            # new-oversize precedence: mb has src/big.rs at 3050 (row 3050);
            # main shrinks to 2980 and removes the row; stale PR appends +50
            # (3100). Projected: 2980 + 3100 - 3050 = 3030 >= 3000, so the
            # classification is "new-oversize" (which takes precedence over
            # "policy-violation") while still emitting a stale base path
            # violation naming src/big.rs.
            ([("src/big.rs", 3050)], [("src/big.rs", 3050)],
             [("src/big.rs", 3100)], None, [("src/big.rs", 2980)], [],
             "new-oversize", True),
        ]
        for i, (mb, mb_r, pr_f, pr_r, base, base_r, expected, stale) in enumerate(cases):
            with self.subTest(case=i):
                # Fresh per-subtest repo directory eliminates the fixture
                # leak from `read-tree --empty` + `clean -fdxq`.
                self.repo = self.root / f"case{i}"
                self.repo.mkdir()
                self.baseline = self.repo / "baseline.tsv"
                self.git("init", "-q")
                self.git("config", "user.email", "fixture@example.invalid")
                self.git("config", "user.name", "fixture")
                self.git("checkout", "-B", "main")
                for f, n in mb: self.write(f, n)
                self.write_baseline(mb_r)
                self.git("add", "-A"); self.commit("mb")
                self.git("checkout", "-B", "pr")
                for f, n in pr_f: self.write(f, n)
                if pr_r is not None: self.write_baseline(pr_r)
                head = self.commit_all("pr")
                self.git("checkout", "main")
                for f, n in base: self.write(f, n)
                self.write_baseline(base_r)
                self.commit_all("base")
                pr = self._run_single_pr(980 + i, f"c{i}", "pr", head)
                self.assertTrue(pr["needs_rebase"])
                self.assertEqual(pr["classification"], expected)
                if stale:
                    self.assertTrue(any("stale base path" in v and "src/big.rs" in v for v in pr["violations"]))


if __name__ == "__main__":
    unittest.main()
