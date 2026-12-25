#!/usr/bin/env python3
"""Classify open PRs by source-size ratchet risk and emit a merge-wave plan.

Offline: --root DIR --baseline FILE --base-ref REF --prs-json FILE [--format json|markdown]
Live:    --repo OWNER/NAME [--baseline FILE] [--base-ref REF] [--format json|markdown]

Reads PR head trees via git objects (no checkout mutation). Reuses canonical
rules from scripts/verify-source-size.py via importlib. Exit: 0 report, 2 error.
"""
import argparse
import importlib.util
import json
import subprocess
import sys
from pathlib import Path


def load_verifier():
    here = Path(__file__).resolve().parent
    target = here / "verify-source-size.py"
    spec = importlib.util.spec_from_file_location("verify_source_size", target)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load verifier: {target}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


V = load_verifier()
FailClosed = V.FailClosed
CEILING = V.CEILING


def git(root, *args):
    return V.git(root, *args)


def git_text(root, *args):
    return git(root, *args).decode("utf-8", "surrogateescape")


def ref_exists(root, ref):
    try:
        git(root, "rev-parse", "--verify", "--end-of-options", ref + "^{commit}")
        return True
    except FailClosed:
        return False


def resolve_head(root, pr):
    sha = pr.get("head_sha") or pr.get("headRefOid") or ""
    ref = pr.get("head_ref") or pr.get("headRefName") or ""
    for candidate in (sha, ref):
        if not candidate:
            continue
        try:
            out = git_text(root, "rev-parse", "--verify", "--end-of-options",
                           candidate + "^{commit}").strip()
            if out:
                return out
        except FailClosed:
            continue
    label = sha or ref or "<missing>"
    raise FailClosed(f"cannot resolve head for PR #{pr.get('number', '?')}: {label}")


def measure_ref(root, ref):
    listing = git_text(root, "ls-tree", "-r", "-z", "--name-only", ref)
    measured = {}
    for rel in listing.split("\0"):
        if not rel or not V.is_measured(rel):
            continue
        try:
            data = git(root, "show", f"{ref}:{rel}")
        except FailClosed as exc:
            raise FailClosed(f"cannot read {rel} at {ref}: {exc}")
        measured[rel] = V.count_lines(data)
    return measured


def read_baseline_at_ref(root, ref, baseline_rel, fallback_ref=None):
    refs_to_try = [ref] + ([fallback_ref] if fallback_ref else [])
    raw = None
    used = None
    for r in refs_to_try:
        try:
            raw = git(root, "show", f"{r}:{baseline_rel}")
            used = r
            break
        except FailClosed:
            continue
    if raw is None:
        raise FailClosed(f"baseline {baseline_rel} not found at {ref}" + (f" or {fallback_ref}" if fallback_ref else ""))
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise FailClosed(f"baseline at {used}:{baseline_rel} is not UTF-8: {exc}")
    return V.parse_baseline(text, f"{baseline_rel}@{used}")


def load_base_baseline_for_head(root, baseline_rel, base_ref, head):
    merge_base = git_text(root, "merge-base", base_ref, head).strip()
    if not merge_base:
        raise FailClosed(f"git merge-base {base_ref} {head} produced no output")
    if not git(root, "ls-tree", merge_base, "--", baseline_rel).strip():
        return None
    raw = git(root, "show", f"{merge_base}:{baseline_rel}")
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise FailClosed(f"baseline at {merge_base} is not UTF-8: {exc}")
    return V.parse_baseline(text, f"baseline at merge base {merge_base}")


def classify_pr(root, baseline_rel, base_ref, pr):
    number = pr.get("number")
    if number is None:
        raise FailClosed("PR entry missing 'number'")
    try:
        number = int(number)
    except (TypeError, ValueError):
        raise FailClosed(f"PR number is not an integer: {number!r}")
    head = resolve_head(root, pr)
    measured = measure_ref(root, head)
    head_baseline = read_baseline_at_ref(root, head, baseline_rel, fallback_ref=base_ref)
    base_baseline = load_base_baseline_for_head(root, baseline_rel, base_ref, head)
    violations, reminders = V.evaluate(measured, head_baseline, base_baseline)

    listed_growths, unlowered_shrinks = [], []
    for path, bsize in sorted(head_baseline.items()):
        hsize = measured.get(path)
        if hsize is None:
            continue
        delta = hsize - bsize
        if delta > 0:
            listed_growths.append({"path": path, "baseline": bsize, "head": hsize, "delta": delta})
        elif delta < 0 and base_baseline is not None:
            unlowered_shrinks.append({"path": path, "baseline": bsize, "head": hsize, "delta": delta})

    new_oversize = [
        {"path": p, "lines": n} for p, n in sorted(measured.items())
        if p not in head_baseline and n >= CEILING
    ]
    other_violations = [
        t for _, t in violations
        if not t.startswith("new oversize file:") and "grew to" not in t
        and not ("shrunk to" in t and "lower the row" in t)
    ]
    if new_oversize:
        classification = "new-oversize"
    elif listed_growths:
        classification = "listed-growth"
    elif unlowered_shrinks:
        classification = "unlowered-shrink"
    elif other_violations:
        classification = "policy-violation"
    else:
        classification = "clean"

    return {
        "number": number, "title": str(pr.get("title") or ""),
        "head_sha": head, "head_ref": pr.get("head_ref") or pr.get("headRefName") or "",
        "classification": classification,
        "net_listed_growth": sum(g["delta"] for g in listed_growths),
        "listed_growths": listed_growths, "unlowered_shrinks": unlowered_shrinks,
        "new_oversize_files": new_oversize,
        "violations": [t for _, t in violations], "reminders": [t for _, t in reminders],
        "depends_on": [], "commits": pr.get("commits") or [],
        "is_draft": bool(pr.get("is_draft") or pr.get("isDraft") or False),
        "mergeable": pr.get("mergeable") or pr.get("mergeable_state") or pr.get("mergeStateStatus") or "",
    }


def normalize_commits(pr):
    out = []
    for c in pr.get("commits") or []:
        if isinstance(c, str):
            out.append(c)
        elif isinstance(c, dict):
            sha = c.get("oid") or c.get("sha") or c.get("commit") or ""
            if isinstance(sha, dict):
                sha = sha.get("oid") or sha.get("sha") or ""
            if sha:
                out.append(str(sha))
    return out


def is_ancestor(root, ancestor, descendant):
    if not ancestor or not descendant or ancestor == descendant:
        return False
    proc = subprocess.run(
        ["git", "-C", str(root), "merge-base", "--is-ancestor", ancestor, descendant],
        capture_output=True,
    )
    if proc.returncode == 0:
        return True
    if proc.returncode == 1:
        return False
    raise FailClosed(f"git merge-base --is-ancestor failed: {proc.stderr.decode('utf-8','replace').strip()}")


def detect_dependencies(root, results):
    for b in results:
        b_commits = set(normalize_commits(b))
        for a in results:
            if a["number"] == b["number"]:
                continue
            if a["head_sha"] in b_commits or is_ancestor(root, a["head_sha"], b["head_sha"]):
                if a["number"] not in b["depends_on"]:
                    b["depends_on"].append(a["number"])
        b["depends_on"].sort()
    return results


def category_rank(classification):
    return {"clean": 0, "listed-growth": 1, "unlowered-shrink": 2, "new-oversize": 3, "policy-violation": 4}.get(classification, 9)


def blast_radius(pr):
    return (pr.get("net_listed_growth", 0), len(pr.get("listed_growths") or []))


def wave_order(results):
    by_num = {r["number"]: r for r in results}
    deps = {n: {d for d in r.get("depends_on", []) if d in by_num} for n, r in by_num.items()}
    rev = {n: set() for n in by_num}
    indeg = {n: len(deps[n]) for n in by_num}
    for n, ds in deps.items():
        for d in ds:
            rev[d].add(n)
    ready = [n for n, d in indeg.items() if d == 0]
    ordered = []
    def key(n):
        r = by_num[n]
        return (category_rank(r["classification"]), blast_radius(r), n)
    while ready:
        ready.sort(key=key)
        pick = ready.pop(0)
        ordered.append(by_num[pick])
        for nxt in sorted(rev[pick]):
            indeg[nxt] -= 1
            if indeg[nxt] == 0:
                ready.append(nxt)
    if len(ordered) != len(results):
        missing = [n for n in by_num if n not in {r["number"] for r in ordered}]
        raise FailClosed(f"dependency cycle detected among PRs: {sorted(missing)}")
    return ordered


def load_prs_json(path):
    p = Path(path)
    if not p.is_file():
        raise FailClosed(f"PR JSON file not found: {path}")
    try:
        data = json.loads(p.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise FailClosed(f"cannot read/parse PR JSON {path}: {exc}")
    if isinstance(data, dict):
        if "prs" not in data:
            raise FailClosed(f"PR JSON object must contain 'prs' list: {path}")
        data = data["prs"]
    if not isinstance(data, list) or any(not isinstance(x, dict) for x in data):
        raise FailClosed(f"PR JSON must be a list of objects: {path}")
    return data


def ensure_local_head(root, pr):
    head_sha = pr.get("head_sha") or pr.get("headRefOid") or ""
    head_ref = pr.get("head_ref") or pr.get("headRefName") or ""
    for candidate in (head_sha, head_ref):
        if candidate and ref_exists(root, candidate):
            return
    number = pr.get("number")
    for cmd in (
        ["git", "-C", str(root), "fetch", "-q", "origin", f"pull/{int(number)}/head"] if number is not None else None,
        ["git", "-C", str(root), "fetch", "-q", "origin", head_ref] if head_ref else None,
        ["git", "-C", str(root), "fetch", "-q", "origin", head_sha] if head_sha else None,
    ):
        if not cmd:
            continue
        proc = subprocess.run(cmd, capture_output=True)
        if proc.returncode == 0:
            for candidate in (head_sha, head_ref):
                if candidate and ref_exists(root, candidate):
                    return
    raise FailClosed(f"cannot fetch head for PR #{number} (head_sha={head_sha!r}, head_ref={head_ref!r})")


def gh_json(args):
    try:
        proc = subprocess.run(["gh"] + args, capture_output=True, text=True)
    except FileNotFoundError:
        raise FailClosed("gh not found")
    if proc.returncode != 0:
        raise FailClosed(f"gh {' '.join(args)} failed: {(proc.stderr or proc.stdout).strip()}")
    try:
        return json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise FailClosed(f"gh {' '.join(args)} returned invalid JSON: {exc}")


def load_prs_live(repo, root):
    prs = gh_json(["pr", "list", "--repo", repo, "--state", "open", "--limit", "200",
                   "--json", "number,title,headRefOid,headRefName,isDraft,mergeable,baseRefName"])
    if not isinstance(prs, list):
        raise FailClosed("gh pr list returned non-list")
    out = []
    for pr in prs:
        if not isinstance(pr, dict):
            raise FailClosed("gh pr list returned malformed entry")
        number = pr.get("number")
        detail = gh_json(["pr", "view", str(number), "--repo", repo,
                          "--json", "number,title,headRefOid,headRefName,isDraft,mergeable,commits,baseRefName"])
        if not isinstance(detail, dict):
            raise FailClosed(f"gh pr view {number} returned malformed data")
        out.append({
            "number": detail.get("number", number),
            "title": detail.get("title") or pr.get("title") or "",
            "head_sha": detail.get("headRefOid") or pr.get("headRefOid") or "",
            "head_ref": detail.get("headRefName") or pr.get("headRefName") or "",
            "is_draft": detail.get("isDraft", pr.get("isDraft", False)),
            "mergeable": detail.get("mergeable", pr.get("mergeable", "")),
            "baseRefName": detail.get("baseRefName") or pr.get("baseRefName") or "",
            "commits": normalize_commits(detail),
        })
    for pr in out:
        ensure_local_head(root, pr)
    return out


def render_json(report):
    return json.dumps(report, indent=2, sort_keys=False) + "\n"


def _esc(text):
    return str(text).replace("|", "\\|").replace("\n", " ")


def render_markdown(report):
    lines = [
        "# Source-Size Ratchet PR Classification", "",
        f"- base ref: `{report['base_ref']}`",
        f"- baseline: `{report['baseline']}`",
        f"- PRs classified: {len(report['prs'])}", "",
        "## Wave Order", "",
        "| wave | PR | class | net listed growth | depends_on | notes |",
        "| ---: | ---: | --- | ---: | --- | --- |",
    ]
    for i, pr in enumerate(report["wave_order"], 1):
        notes = [f"{g['path']} +{g['delta']} ({g['baseline']}->{g['head']})" for g in pr.get("listed_growths") or []]
        notes += [f"unlowered {s['path']} ({s['baseline']}->{s['head']})" for s in pr.get("unlowered_shrinks") or []]
        notes += [f"new oversize {o['path']} ({o['lines']})" for o in pr.get("new_oversize_files") or []]
        dep = ",".join(f"#{n}" for n in pr.get("depends_on") or []) or "-"
        lines.append(f"| {i} | #{pr['number']} {_esc(pr.get('title',''))} | {pr['classification']} | {pr.get('net_listed_growth',0)} | {dep} | {_esc('; '.join(notes) if notes else '-')} |")
    lines += ["", "## Details", ""]
    for pr in report["prs"]:
        dep = ",".join(f"#{n}" for n in pr.get("depends_on") or []) or "(none)"
        lines += [f"### PR #{pr['number']} — {_esc(pr.get('title',''))}", "",
                  f"- classification: **{pr['classification']}**",
                  f"- head: `{pr.get('head_sha','')}`",
                  f"- net listed growth: {pr.get('net_listed_growth',0)}",
                  f"- depends_on: {dep}"]
        if pr.get("listed_growths"):
            lines.append("- listed growths:")
            for g in pr["listed_growths"]:
                lines.append(f"  - `{g['path']}`: baseline {g['baseline']} -> head {g['head']} (delta +{g['delta']})")
        if pr.get("unlowered_shrinks"):
            lines.append("- unlowered shrinks:")
            for s in pr["unlowered_shrinks"]:
                lines.append(f"  - `{s['path']}`: baseline {s['baseline']} -> head {s['head']} (delta {s['delta']}; lower row to {s['head']})")
        if pr.get("new_oversize_files"):
            lines.append("- new oversize files:")
            for o in pr["new_oversize_files"]:
                lines.append(f"  - `{o['path']}`: {o['lines']} lines (ceiling {CEILING})")
        if pr.get("violations"):
            lines.append("- violations:")
            for v in pr["violations"]:
                lines.append(f"  - {_esc(v)}")
        else:
            lines.append("- violations: (none)")
        lines.append("")
    return "\n".join(lines) + "\n"


def build_report(root, baseline_path, base_ref, prs):
    root = Path(root).resolve()
    baseline_path = Path(baseline_path).resolve()
    try:
        baseline_rel = baseline_path.relative_to(root).as_posix()
    except ValueError:
        raise FailClosed(f"--baseline {baseline_path} is outside --root {root}; cannot read it at PR heads")
    try:
        git(root, "rev-parse", "--verify", "--end-of-options", base_ref + "^{commit}")
    except FailClosed as exc:
        raise FailClosed(f"base ref not found: {base_ref}: {exc}")
    V.load_baseline(baseline_path)  # fail-closed early on malformed baseline

    results = [classify_pr(root, baseline_rel, base_ref, pr) for pr in prs]
    detect_dependencies(root, results)
    ordered = wave_order(results)
    pub = [{k: v for k, v in r.items() if k != "commits"} for r in results]
    pub_order = [{k: v for k, v in r.items() if k != "commits"} for r in ordered]
    return {"base_ref": base_ref, "baseline": baseline_rel, "prs": pub, "wave_order": pub_order}


def main(argv=None):
    parser = argparse.ArgumentParser(prog="classify-ratchet-prs.py",
                                     description="Classify PRs by source-size ratchet risk and emit merge waves.")
    parser.add_argument("--root", default=".", help="repository root (git worktree)")
    parser.add_argument("--baseline", default="docs/features-api/source-size-baseline.tsv")
    parser.add_argument("--base-ref", default="origin/main")
    parser.add_argument("--prs-json", help="offline mode: PR metadata JSON file")
    parser.add_argument("--repo", help="live mode: GitHub OWNER/NAME")
    parser.add_argument("--format", choices=["json", "markdown"], default="json")
    args = parser.parse_args(argv)
    try:
        root = Path(args.root).resolve()
        if not (root / ".git").exists():
            git(root, "rev-parse", "--git-dir")  # validates git repo (worktree .git file ok)
        baseline = Path(args.baseline)
        baseline = (root / baseline).resolve() if not baseline.is_absolute() else baseline.resolve()
        if args.prs_json and args.repo:
            raise FailClosed("use either --prs-json (offline) or --repo (live), not both")
        if args.repo:
            prs = load_prs_live(args.repo, root)
        elif args.prs_json:
            prs = load_prs_json(args.prs_json)
        else:
            raise FailClosed("provide --prs-json (offline mode) or --repo (live mode)")
        report = build_report(root, baseline, args.base_ref, prs)
    except FailClosed as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 2
    sys.stdout.write(render_markdown(report) if args.format == "markdown" else render_json(report))
    return 0


if __name__ == "__main__":
    sys.exit(main())
