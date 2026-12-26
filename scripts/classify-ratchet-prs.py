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
from pathlib import Path, PurePosixPath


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
PR_LIST_LIMIT = 1000


def git(root, *args):
    return V.git(root, *args)


def git_text(root, *args):
    return git(root, *args).decode("utf-8", "surrogateescape")


def git_optional(root, *args):
    """Run git, returning (rc, stdout_bytes, stderr_text)."""
    try:
        proc = subprocess.run(["git", "-C", str(root), *args], capture_output=True)
    except FileNotFoundError:
        raise FailClosed("git not found")
    return proc.returncode, proc.stdout, proc.stderr.decode("utf-8", "replace").strip()


def ref_exists(root, ref):
    rc, _, _ = git_optional(root, "rev-parse", "--verify", "--end-of-options", ref + "^{commit}")
    return rc == 0


def resolve_ref(root, ref, label):
    try:
        out = git_text(root, "rev-parse", "--verify", "--end-of-options", ref + "^{commit}").strip()
    except FailClosed as exc:
        raise FailClosed(f"{label}: {exc}")
    if not out:
        raise FailClosed(f"{label}: empty SHA")
    return out


def parse_hex_sha(value, label):
    if not isinstance(value, str) or not value:
        raise FailClosed(f"{label}: missing or not a string")
    value = value.strip()
    if len(value) < 7 or len(value) > 40 or any(c not in "0123456789abcdefABCDEF" for c in value):
        raise FailClosed(f"{label}: not a hex SHA: {value!r}")
    return value.lower()


def resolve_head(root, pr):
    # Only head SHA / headRefOid is accepted (no branch-name fallback).
    raw = pr.get("head_sha") if pr.get("head_sha") not in (None, "") else pr.get("headRefOid")
    sha = parse_hex_sha(raw, f"PR #{pr.get('number', '?')} head SHA")
    # Resolve to a full commit SHA present locally.
    try:
        out = git_text(root, "rev-parse", "--verify", "--end-of-options", sha + "^{commit}").strip()
    except FailClosed as exc:
        raise FailClosed(f"cannot resolve head for PR #{pr.get('number', '?')}: {sha}: {exc}")
    if not out:
        raise FailClosed(f"cannot resolve head for PR #{pr.get('number', '?')}: {sha}")
    return out


def blob_oid(root, ref, path):
    """Return blob OID for path at ref, or None if missing/non-blob."""
    rc, out, _ = git_optional(root, "ls-tree", "-z", ref, "--", path)
    if rc != 0 or not out:
        return None
    # format: "<mode> SP <type> SP <oid>\t<name>\0"
    try:
        meta, _name = out.split(b"\t", 1)
        parts = meta.decode("utf-8", "replace").split()
        if len(parts) != 3:
            return None
        _mode, typ, oid = parts
        if typ != "blob":
            return None
        return oid
    except Exception:
        return None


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


def ls_tree_entries(root, ref):
    """Return list of (mode, typ, oid, path) for all tracked files at ref."""
    out = git(root, "ls-tree", "-r", "-z", ref)
    entries = []
    for chunk in out.split(b"\0"):
        if not chunk:
            continue
        # "<mode> SP <type> SP <oid>\t<name>"
        try:
            meta, name = chunk.split(b"\t", 1)
        except ValueError:
            raise FailClosed(f"malformed ls-tree entry at {ref}")
        parts = meta.decode("utf-8", "replace").split()
        if len(parts) != 3:
            raise FailClosed(f"malformed ls-tree metadata at {ref}: {meta!r}")
        mode, typ, oid = parts
        path = name.decode("utf-8", "surrogateescape")
        entries.append((mode, typ, oid, path))
    return entries


def measure_ref(root, ref):
    """{path: line_count} for measured source files at ref (parity with V.measure)."""
    entries = ls_tree_entries(root, ref)
    wanted = []  # (path, oid)
    for mode, typ, oid, path in entries:
        if not V.is_measured(path):
            continue
        if mode == "120000":
            # symlink: skip (never followed; parity with V.measure)
            continue
        if mode == "160000" or typ == "commit":
            raise FailClosed(f"gitlink/submodule at {ref}:{path} is not supported")
        if typ != "blob":
            raise FailClosed(f"unsupported tree entry type {typ!r} at {ref}:{path}")
        wanted.append((path, oid))

    measured = {}
    if not wanted:
        return measured

    # Batch blob reads via git cat-file --batch
    try:
        proc = subprocess.Popen(
            ["git", "-C", str(root), "cat-file", "--batch"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
    except FileNotFoundError:
        raise FailClosed("git not found")

    assert proc.stdin is not None and proc.stdout is not None
    try:
        for path, oid in wanted:
            # Interleave request and response in the same loop: write one OID,
            # flush, then drain that object's header + data + trailing newline
            # before sending the next OID. Writing all OIDs up front deadlocks
            # once both OS pipe buffers fill (parent blocks on stdin.write
            # while git blocks on stdout.write). git cat-file --batch without
            # --buffer flushes stdout after each object, so a 41-byte request
            # followed by an immediate response drain is deadlock-free.
            try:
                proc.stdin.write((oid + "\n").encode("ascii"))
                proc.stdin.flush()
            except BrokenPipeError:
                raise FailClosed(f"git cat-file --batch closed stdin unexpectedly at {ref}")
            header = proc.stdout.readline()
            if not header:
                raise FailClosed(f"unexpected EOF from git cat-file --batch for {path} at {ref}")
            # "<oid> SP <type> SP <size>\n" or "<oid> missing\n"
            header_str = header.decode("utf-8", "replace").rstrip("\n")
            if header_str.endswith(" missing"):
                raise FailClosed(f"missing blob {oid} for {path} at {ref}")
            parts = header_str.split()
            if len(parts) != 3:
                raise FailClosed(f"malformed cat-file header for {path} at {ref}: {header_str!r}")
            _oid2, typ2, size_s = parts
            if typ2 != "blob":
                raise FailClosed(f"unexpected object type {typ2!r} for {path} at {ref}")
            try:
                size = int(size_s)
            except ValueError:
                raise FailClosed(f"invalid blob size for {path} at {ref}: {size_s!r}")
            data = proc.stdout.read(size)
            if len(data) != size:
                raise FailClosed(f"short read for {path} at {ref}")
            nl = proc.stdout.read(1)
            if nl != b"\n":
                raise FailClosed(f"missing trailing newline after blob for {path} at {ref}")
            measured[path] = V.count_lines(data)
        proc.stdin.close()
        remainder = proc.stdout.read()
        if remainder:
            raise FailClosed(f"unexpected trailing output from git cat-file --batch at {ref}")
    finally:
        # Close both pipes before wait() so git cannot hang if an exception
        # broke out mid-loop: closing stdin signals EOF, closing stdout
        # delivers SIGPIPE on git's next write.
        try:
            proc.stdin.close()
        except Exception:
            pass
        try:
            proc.stdout.close()
        except Exception:
            pass
        stderr = proc.stderr.read().decode("utf-8", "replace").strip() if proc.stderr else ""
        rc = proc.wait()
        if proc.stderr:
            proc.stderr.close()
    if rc != 0:
        raise FailClosed(f"git cat-file --batch failed at {ref}: {stderr}")
    return measured


def read_baseline_text_at_ref(root, ref, baseline_rel):
    rc, out, err = git_optional(root, "ls-tree", "-z", ref, "--", baseline_rel)
    if rc != 0:
        raise FailClosed(
            f"git ls-tree failed reading baseline {baseline_rel} at {ref}: {err.strip()}"
        )
    if not out:
        return None
    raw = git(root, "show", f"{ref}:{baseline_rel}")
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise FailClosed(f"baseline at {ref}:{baseline_rel} is not UTF-8: {exc}")


def rows_at(root, ref, baseline_rel, required):
    text = read_baseline_text_at_ref(root, ref, baseline_rel)
    if text is None:
        if required:
            raise FailClosed(f"baseline {baseline_rel} not found at {ref}")
        return None
    return V.parse_baseline(text, f"{baseline_rel}@{ref}")


def merge_base(root, base_sha, head_sha):
    out = git_text(root, "merge-base", base_sha, head_sha).strip()
    if not out:
        raise FailClosed(f"git merge-base {base_sha} {head_sha} produced no output")
    return out


def changed_paths(root, mb, head):
    # files changed in mb..head; --no-renames so a renamed-away path still
    # appears (otherwise it is projected at base size and rule 4 never fires)
    out = git_text(root, "diff", "--name-only", "--no-renames", "-z", mb, head)
    paths = set()
    for p in out.split("\0"):
        if p:
            paths.add(p)
    return paths


def base_changed_since_mb(root, mb, base_sha, path):
    a = blob_oid(root, mb, path)
    b = blob_oid(root, base_sha, path)
    return a != b


def classify_pr(root, baseline_rel, base_ref, base_sha, pr):
    number = pr.get("number")
    if number is None:
        raise FailClosed("PR entry missing 'number'")
    if isinstance(number, bool) or not isinstance(number, int):
        # allow numeric strings? spec says "validate JSON field types (str/int/list) raising FailClosed"
        # but existing tests pass int. Be strict for non-int/bool.
        raise FailClosed(f"PR number is not an integer: {number!r}")
    title = pr.get("title")
    if title is None:
        title = ""
    if not isinstance(title, str):
        raise FailClosed(f"PR #{number} title is not a string")
    commits_raw = pr.get("commits")
    if commits_raw is None:
        commits_raw = []
    if not isinstance(commits_raw, list):
        raise FailClosed(f"PR #{number} commits is not a list")

    head = resolve_head(root, pr)
    mb = merge_base(root, base_sha, head)
    needs_rebase = (mb != base_sha)
    stale_moved_paths = []
    stale_removed_row_paths = []

    if not needs_rebase:
        measured = measure_ref(root, head)
        rows = rows_at(root, head, baseline_rel, required=True)
        ref_rows = rows_at(root, mb, baseline_rel, required=False)
        approximate = []
    else:
        base_measured = measure_ref(root, base_sha)
        head_measured = measure_ref(root, head)
        mb_measured = measure_ref(root, mb)
        changed = changed_paths(root, mb, head)
        head_rows = rows_at(root, head, baseline_rel, required=False)
        base_rows = rows_at(root, base_sha, baseline_rel, required=True)
        mb_rows = rows_at(root, mb, baseline_rel, required=False)

        # A stale PR that edits a measured file which existed at the merge
        # base but is no longer present on base (moved, renamed, or deleted
        # by main) cannot be verified by rebased projection. Flag each such
        # path so the PR is never ordered into the clean wave. See #1023.
        stale_moved_paths = sorted(
            f for f in changed
            if V.is_measured(f)
            and f in mb_measured
            and f not in base_measured
            and f in head_measured
        )

        # A stale PR that edits a measured file whose merge-base baseline
        # row was removed on base (split or shrunk below ceiling) also
        # cannot be verified by rebased projection — the file still exists
        # on base but its baseline row is gone, so the ratchet has no
        # reference size to check the PR's delta against. See #1026.
        stale_removed_row_paths = sorted(
            f for f in changed
            if V.is_measured(f)
            and f in mb_measured
            and f in base_measured
            and f in head_measured
            and mb_rows is not None
            and f in mb_rows
            and f not in base_rows
            and blob_oid(root, base_sha, f) != blob_oid(root, head, f)
        )

        measured = {}
        all_paths = set(base_measured.keys()) | set(head_measured.keys()) | set(mb_measured.keys())
        # Project the post-rebase measured set. Tracked 0-line files must be
        # preserved: dropping them makes rule 4 see a stale row and rule 8 see
        # a freed rename slot, producing false "clean" the verifier rejects.
        for f in all_paths:
            if not V.is_measured(f):
                continue
            if f not in changed or blob_oid(root, base_sha, f) == blob_oid(root, head, f):
                # Unchanged by the PR (or byte-identical on base): take base's
                # version. Only include when base actually tracks the file.
                if f in base_measured:
                    measured[f] = base_measured[f]
            elif f in head_measured:
                # Changed by the PR and present at head: apply the PR's delta
                # to base. Clamp at 0 (a file emptied in place projects to 0
                # lines but is still a tracked file, not a deletion).
                measured[f] = max(
                    0,
                    base_measured.get(f, 0) + head_measured[f] - mb_measured.get(f, 0),
                )

        if head_rows is None:
            rows = dict(base_rows)
        else:
            rows = dict(base_rows)
            # Take head row where PR edited baseline (comparing head baseline
            # vs mb baseline; else base row). When both main and the PR
            # independently changed a listed file, project the row linearly
            # (base + head - merge_base) to match the measured projection —
            # copying the head row verbatim would falsely report a raised row
            # and an unlowered shrink.
            mb_rows_cmp = mb_rows if mb_rows is not None else {}
            all_row_paths = set(head_rows.keys()) | set(mb_rows_cmp.keys())
            for rp in all_row_paths:
                head_val = head_rows.get(rp)
                mb_val = mb_rows_cmp.get(rp)
                if head_val != mb_val:
                    # PR edited this baseline entry
                    if head_val is None:
                        rows.pop(rp, None)
                    else:
                        base_val = base_rows.get(rp)
                        if blob_oid(root, base_sha, rp) == blob_oid(root, head, rp):
                            # Byte-identical file to base: do NOT double-subtract
                            # the shrink (base + head - mb would undercount).
                            rows[rp] = head_val
                        elif base_val is not None and mb_val is not None:
                            # Linear projection matching measured.
                            rows[rp] = max(1, base_val + head_val - mb_val)
                        elif (
                            mb_val is not None
                            and base_val is None
                            and head_val <= mb_val
                            and (rp not in measured or measured[rp] < CEILING)
                        ):
                            # main already removed the row (file below ceiling
                            # or deleted) and the PR only lowered it: leave the
                            # row omitted (rp is already absent from rows since
                            # base_val is None).
                            rows.pop(rp, None)
                        else:
                            rows[rp] = head_val
        ref_rows = base_rows
        approximate = sorted(f for f in changed if base_changed_since_mb(root, mb, base_sha, f))

    # Validate baseline rows are well-formed (V.evaluate assumes parsed baseline dict)
    # rows/ref_rows already parsed by V.parse_baseline.

    violations, reminders = V.evaluate(measured, rows, ref_rows)

    # Append a clear violation per stale moved path so the report names
    # exactly which paths need a rebase before the ratchet can be verified.
    # See #1023.
    for p in stale_moved_paths:
        violations.append((
            p,
            f"stale base path: {p} existed at merge base and was edited by the PR, "
            f"but is no longer present on base (moved, renamed, or deleted); "
            f"rebase required to verify ratchet",
        ))
    # Same for paths whose merge-base baseline row was removed on base
    # (split or shrunk below ceiling) with differing blobs. See #1026.
    for p in stale_removed_row_paths:
        violations.append((
            p,
            f"stale base path: {p} was listed in the merge-base baseline and was "
            f"edited by the PR, but its baseline row was removed on base (split "
            f"or shrunk below ceiling); rebase required to verify ratchet",
        ))
    if stale_moved_paths or stale_removed_row_paths:
        violations.sort(key=lambda item: item[0])

    # Compute net listed growth against ref_rows (not raised rows) so a raised row cannot hide growth.
    ref_for_growth = ref_rows if ref_rows is not None else {}
    listed_growths = []
    for path, bsize in sorted(ref_for_growth.items()):
        hsize = measured.get(path)
        if hsize is None:
            continue
        delta = hsize - bsize
        if delta > 0:
            listed_growths.append({"path": path, "baseline": bsize, "head": hsize, "delta": delta})

    # Unlowered shrinks reported against the rows being enforced (rows)
    unlowered_shrinks = []
    for path, bsize in sorted(rows.items()):
        hsize = measured.get(path)
        if hsize is None:
            continue
        delta = hsize - bsize
        if delta < 0 and ref_rows is not None:
            unlowered_shrinks.append({"path": path, "baseline": bsize, "head": hsize, "delta": delta})

    new_oversize = [
        {"path": p, "lines": n} for p, n in sorted(measured.items())
        if p not in rows and n >= CEILING
    ]

    # Structural policy-violation detection (rules 4, 6, 8) computed directly
    # from (measured, rows, ref_rows) — no substring matching on violation text.
    # Rule 4: stale row — path listed in rows but no longer a measured file.
    stale_row = any(path not in measured for path in rows)
    # Rule 6: row raised above its ref_rows (merge-base) size.
    raised_row = (
        ref_rows is not None
        and any(
            path in ref_rows and size > ref_rows[path]
            for path, size in rows.items()
        )
    )
    # Rule 8: unauthorized new row — path in rows but not in ref_rows, and not
    # a valid rename (a removed row of at least its size frees a slot).
    unauthorized_new_row = False
    if ref_rows is not None and not (stale_row or raised_row):
        freed = sorted(
            size
            for path, size in ref_rows.items()
            if path not in rows and path not in measured
        )
        added = sorted(
            ((size, path) for path, size in rows.items() if path not in ref_rows),
            reverse=True,
        )
        for size, path in added:
            if measured.get(path) == size and freed and freed[-1] >= size:
                freed.pop()
            else:
                unauthorized_new_row = True
                break

    has_policy_violation = (
        stale_row or raised_row or unauthorized_new_row
        or bool(stale_moved_paths) or bool(stale_removed_row_paths)
    )

    # Fail-closed backstop: per path, compare actual V.evaluate violations
    # against structurally explained non-policy categories. Any path with more
    # actual violations than explained entries means the verifier rejected
    # something the structural rules did not account for — never classify
    # that "clean". No substring coupling to violation text.
    explained_counts: dict[str, int] = {}
    for g in listed_growths:
        explained_counts[g["path"]] = explained_counts.get(g["path"], 0) + 1
    for u in unlowered_shrinks:
        explained_counts[u["path"]] = explained_counts.get(u["path"], 0) + 1
    for n in new_oversize:
        explained_counts[n["path"]] = explained_counts.get(n["path"], 0) + 1

    violation_counts: dict[str, int] = {}
    for vpath, _ in violations:
        violation_counts[vpath] = violation_counts.get(vpath, 0) + 1

    if any(
        count > explained_counts.get(vpath, 0)
        for vpath, count in violation_counts.items()
    ):
        has_policy_violation = True

    if new_oversize:
        classification = "new-oversize"
    elif has_policy_violation:
        classification = "policy-violation"
    elif listed_growths:
        classification = "listed-growth"
    elif unlowered_shrinks:
        classification = "unlowered-shrink"
    else:
        classification = "clean"

    return {
        "number": number,
        "title": title,
        "head_sha": head,
        "head_ref": str(pr.get("head_ref") or pr.get("headRefName") or ""),
        "classification": classification,
        "net_listed_growth": sum(g["delta"] for g in listed_growths),
        "listed_growths": listed_growths,
        "unlowered_shrinks": unlowered_shrinks,
        "new_oversize_files": new_oversize,
        "violations": [t for _, t in violations],
        "reminders": [t for _, t in reminders],
        "depends_on": [],
        "commits": commits_raw,
        "is_draft": bool(pr.get("is_draft") or pr.get("isDraft") or False),
        "mergeable": pr.get("mergeable") or pr.get("mergeable_state") or pr.get("mergeStateStatus") or "",
        "needs_rebase": needs_rebase,
        "merge_base": mb,
        "base_sha": base_sha,
        "approximate": approximate,
        "duplicate_of": None,
    }


def normalize_commits(pr):
    raw = pr.get("commits")
    if raw is None:
        return []
    if not isinstance(raw, list):
        raise FailClosed(f"PR #{pr.get('number', '?')} commits must be a list")
    out = []
    for c in raw:
        if isinstance(c, str):
            if not c:
                continue
            out.append(c)
        elif isinstance(c, dict):
            sha = c.get("oid") or c.get("sha") or c.get("commit") or ""
            if isinstance(sha, dict):
                sha = sha.get("oid") or sha.get("sha") or ""
            if sha:
                if not isinstance(sha, str):
                    raise FailClosed(f"PR #{pr.get('number', '?')} commit SHA is not a string")
                out.append(sha)
        else:
            raise FailClosed(f"PR #{pr.get('number', '?')} commit entry has invalid type")
    return out


def detect_dependencies(root, results, base_sha):
    # Validate duplicate PR numbers explicitly.
    seen = set()
    for r in results:
        n = r["number"]
        if n in seen:
            raise FailClosed(f"duplicate PR number: #{n}")
        seen.add(n)

    # Mark duplicates by identical head SHA (no dependency edge; later gets duplicate_of).
    by_sha = {}
    for r in results:
        sha = r["head_sha"]
        if sha in by_sha:
            r["duplicate_of"] = by_sha[sha]["number"]
        else:
            by_sha[sha] = r

    for b in results:
        b_commits = set(normalize_commits(b))
        for a in results:
            if a["number"] == b["number"]:
                continue
            if a["head_sha"] == b["head_sha"]:
                continue  # equal head SHAs: no dependency edge
            if a["head_sha"] == base_sha:
                continue  # head is exactly the base tip: already landed
            if is_ancestor(root, a["head_sha"], base_sha):
                continue  # already landed on base
            if a["head_sha"] in b_commits or is_ancestor(root, a["head_sha"], b["head_sha"]):
                if a["number"] not in b["depends_on"]:
                    b["depends_on"].append(a["number"])
        b["depends_on"].sort()
    return results


def category_rank(classification):
    return {
        "clean": 0,
        "listed-growth": 1,
        "unlowered-shrink": 2,
        "new-oversize": 3,
        "policy-violation": 4,
    }.get(classification, 9)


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
    if not isinstance(data, list):
        raise FailClosed(f"PR JSON must be a list of objects: {path}")
    for i, x in enumerate(data):
        if not isinstance(x, dict):
            raise FailClosed(f"PR JSON entry {i} is not an object")
    return data


def gh_json(args):
    try:
        proc = subprocess.run(["gh"] + list(args), capture_output=True, text=True)
    except FileNotFoundError:
        raise FailClosed("gh not found")
    if proc.returncode != 0:
        msg = (proc.stderr or proc.stdout).strip()
        raise FailClosed(f"gh {' '.join(args)} failed: {msg}")
    try:
        return json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise FailClosed(f"gh {' '.join(args)} returned invalid JSON: {exc}")


def ensure_local_head(root, pr):
    # Only fetch by PR head SHA to refs/ratchet/pr/<n>. Never by branch name.
    number = pr.get("number")
    raw = pr.get("head_sha") or pr.get("headRefOid") or ""
    sha = parse_hex_sha(raw, f"PR #{number} head SHA")
    if number is None or isinstance(number, bool) or not isinstance(number, int):
        raise FailClosed(f"PR number is not an integer: {number!r}")
    target_ref = f"refs/ratchet/pr/{number}"
    # Fetch only the pull ref
    cmd = ["git", "-C", str(root), "fetch", "-q", "origin",
           f"+refs/pull/{number}/head:{target_ref}"]
    proc = subprocess.run(cmd, capture_output=True, text=True)
    if proc.returncode != 0:
        raise FailClosed(f"cannot fetch head for PR #{number} ({sha}): {(proc.stderr or proc.stdout).strip()}")
    resolved = resolve_ref(root, target_ref, f"fetched head for PR #{number}")
    # verify matches expected SHA (allow prefix match if short sha given, but must match)
    if not resolved.lower().startswith(sha.lower()) and not sha.lower().startswith(resolved.lower()):
        raise FailClosed(f"fetched head for PR #{number} does not match expected SHA {sha} (got {resolved})")
    # also ensure the object is exactly the expected one when full SHA provided
    if len(sha) == 40 and resolved.lower() != sha.lower():
        raise FailClosed(f"fetched head for PR #{number} does not match expected SHA {sha} (got {resolved})")
    return resolved


def base_branch_name_from_ref(base_ref):
    if base_ref.startswith("refs/remotes/origin/"):
        return base_ref[len("refs/remotes/origin/"):]
    if base_ref.startswith("origin/"):
        return base_ref[len("origin/"):]
    if base_ref.startswith("refs/heads/"):
        return base_ref[len("refs/heads/"):]
    return base_ref


def load_prs_live(repo, root, base_ref="origin/main"):
    prs = gh_json(["pr", "list", "--repo", repo, "--state", "open",
                   "--limit", str(PR_LIST_LIMIT),
                   "--json", "number,title,headRefOid,headRefName,isDraft,mergeable,baseRefName"])
    if not isinstance(prs, list):
        raise FailClosed("gh pr list returned non-list")
    if len(prs) >= PR_LIST_LIMIT:
        raise FailClosed(f"gh pr list returned {len(prs)} PRs (>= limit {PR_LIST_LIMIT}); refusing to truncate")
    out = []
    for pr in prs:
        if not isinstance(pr, dict):
            raise FailClosed("gh pr list returned malformed entry")
        number = pr.get("number")
        if isinstance(number, bool) or not isinstance(number, int):
            raise FailClosed(f"gh pr list returned non-integer PR number: {number!r}")
        detail = gh_json(["pr", "view", str(number), "--repo", repo,
                          "--json", "number,title,headRefOid,headRefName,isDraft,mergeable,commits,baseRefName"])
        if not isinstance(detail, dict):
            raise FailClosed(f"gh pr view {number} returned malformed data")
        commits = detail.get("commits")
        if commits is None:
            commits = []
        if not isinstance(commits, list):
            raise FailClosed(f"gh pr view {number} returned malformed commits")
        out.append({
            "number": detail.get("number", number),
            "title": detail.get("title") or pr.get("title") or "",
            "head_sha": detail.get("headRefOid") or pr.get("headRefOid") or "",
            "head_ref": detail.get("headRefName") or pr.get("headRefName") or "",
            "is_draft": detail.get("isDraft", pr.get("isDraft", False)),
            "mergeable": detail.get("mergeable", pr.get("mergeable", "")),
            "baseRefName": detail.get("baseRefName") or pr.get("baseRefName") or "",
            "commits": normalize_commits({"number": number, "commits": commits}),
        })
    # pin base ref to refs/ratchet/base and verify against API
    base_branch = base_branch_name_from_ref(base_ref) or "main"
    # Fail closed on mixed or missing PR base branches: every PR must target
    # the same base branch, and it must match the pinned base ref's name.
    base_names = set()
    for p in out:
        bn = p.get("baseRefName")
        if not isinstance(bn, str) or not bn:
            raise FailClosed(
                f"PR #{p.get('number', '?')} has empty/missing or non-string "
                f"baseRefName ({bn!r}); cannot verify all PRs target the same "
                "base branch"
            )
        base_names.add(bn)
    if len(base_names) > 1:
        raise FailClosed(
            f"mixed PR base branches: {sorted(base_names)}; "
            f"all PRs must target the same base branch ({base_branch!r})"
        )
    if base_names:
        only_base = next(iter(base_names))
        if only_base != base_branch:
            raise FailClosed(
                f"PR base branch {only_base!r} differs from pinned base "
                f"branch {base_branch!r} (from --base-ref {base_ref!r})"
            )
        base_branch = only_base

    # Fetch base into refs/ratchet/base ONLY (never update refs/remotes/origin/*)
    fetch_cmd = ["git", "-C", str(root), "fetch", "-q", "origin",
                 f"+refs/heads/{base_branch}:refs/ratchet/base"]
    proc = subprocess.run(fetch_cmd, capture_output=True, text=True)
    if proc.returncode != 0:
        raise FailClosed(f"cannot fetch base {base_branch}: {(proc.stderr or proc.stdout).strip()}")
    local_base = resolve_ref(root, "refs/ratchet/base", f"base ref refs/ratchet/base")

    api = gh_json(["api", f"repos/{repo}/git/ref/heads/{base_branch}"])
    if not isinstance(api, dict):
        raise FailClosed(f"gh api base ref returned malformed data for {base_branch}")
    obj = api.get("object")
    if not isinstance(obj, dict) or not isinstance(obj.get("sha"), str):
        raise FailClosed(f"gh api base ref missing object.sha for {base_branch}")
    remote_tip = parse_hex_sha(obj["sha"], f"gh api base ref {base_branch}")
    if local_base.lower() != remote_tip.lower():
        raise FailClosed(
            f"base ref {base_branch} tip mismatch: local refs/ratchet/base={local_base} remote={remote_tip}"
        )

    for pr in out:
        resolved = ensure_local_head(root, pr)
        pr["head_sha"] = resolved
    return out, "refs/ratchet/base"


def render_json(report):
    return json.dumps(report, indent=2, sort_keys=False) + "\n"


def _esc(text):
    return str(text).replace("|", "\\|").replace("\n", " ")


def render_markdown(report):
    lines = [
        "# Source-Size Ratchet PR Classification", "",
        f"- base ref: `{report['base_ref']}`",
        f"- base sha: `{report.get('base_sha', '')}`",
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
        if pr.get("needs_rebase"):
            notes.append("needs_rebase")
        if pr.get("duplicate_of") is not None:
            notes.append(f"duplicate_of #{pr['duplicate_of']}")
        if pr.get("approximate"):
            notes.append("approximate: " + ",".join(pr["approximate"]))
        dep = ",".join(f"#{n}" for n in pr.get("depends_on") or []) or "-"
        lines.append(
            f"| {i} | #{pr['number']} {_esc(pr.get('title',''))} | {pr['classification']} | {pr.get('net_listed_growth',0)} | {dep} | {_esc('; '.join(notes) if notes else '-')} |"
        )
    lines += ["", "## Details", ""]
    for pr in report["prs"]:
        dep = ",".join(f"#{n}" for n in pr.get("depends_on") or []) or "(none)"
        lines += [f"### PR #{pr['number']} — {_esc(pr.get('title',''))}", "",
                  f"- classification: **{pr['classification']}**",
                  f"- head: `{pr.get('head_sha','')}`",
                  f"- merge_base: `{pr.get('merge_base','')}`",
                  f"- base_sha: `{pr.get('base_sha','')}`",
                  f"- needs_rebase: {str(bool(pr.get('needs_rebase'))).lower()}",
                  f"- duplicate_of: {('#' + str(pr['duplicate_of'])) if pr.get('duplicate_of') is not None else '(none)'}",
                  f"- net listed growth: {pr.get('net_listed_growth',0)}",
                  f"- depends_on: {dep}"]
        if pr.get("approximate"):
            lines.append(f"- approximate: {', '.join('`' + p + '`' for p in pr['approximate'])}")
        if pr.get("listed_growths"):
            lines.append("- listed growths:")
            for g in pr["listed_growths"]:
                lines.append(f"  - `{g['path']}`: baseline {g['baseline']} -> head {g['head']} (delta +{g['delta']})")
        if pr.get("unlowered_shrinks"):
            lines.append("- unlowered shrinks:")
            for s_ in pr["unlowered_shrinks"]:
                lines.append(f"  - `{s_['path']}`: baseline {s_['baseline']} -> head {s_['head']} (delta {s_['delta']}; lower row to {s_['head']})")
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
    base_sha = resolve_ref(root, base_ref, f"base ref not found: {base_ref}")
    V.load_baseline(baseline_path)  # fail-closed early on malformed baseline

    results = [classify_pr(root, baseline_rel, base_ref, base_sha, pr) for pr in prs]
    detect_dependencies(root, results, base_sha)
    ordered = wave_order(results)
    pub = [{k: v for k, v in r.items() if k != "commits"} for r in results]
    pub_order = [{k: v for k, v in r.items() if k != "commits"} for r in ordered]
    return {
        "base_ref": base_ref,
        "base_sha": base_sha,
        "baseline": baseline_rel,
        "prs": pub,
        "wave_order": pub_order,
    }


def main(argv=None):
    parser = argparse.ArgumentParser(
        prog="classify-ratchet-prs.py",
        description="Classify PRs by source-size ratchet risk and emit merge waves.",
    )
    parser.add_argument("--root", default=".", help="repository root (git worktree)")
    parser.add_argument("--baseline", default="docs/features-api/source-size-baseline.tsv")
    parser.add_argument("--base-ref", default="origin/main")
    parser.add_argument("--prs-json", help="offline mode: PR metadata JSON file")
    parser.add_argument("--repo", help="live mode: GitHub OWNER/NAME")
    parser.add_argument("--format", choices=["json", "markdown"], default="json")
    parser.add_argument("--self-test", action="store_true",
                        help="run the test suite and exit with its return code")
    args = parser.parse_args(argv)
    try:
        if args.self_test:
            test_file = Path(__file__).resolve().parent / "test_classify_ratchet_prs.py"
            if not test_file.is_file():
                raise FailClosed(f"--self-test: test file not found: {test_file}")
            proc = subprocess.run([sys.executable, "-I", str(test_file)])
            return proc.returncode
        root = Path(args.root).resolve()
        if not (root / ".git").exists():
            git(root, "rev-parse", "--git-dir")  # validates git repo (worktree .git file ok)
        baseline = Path(args.baseline)
        baseline = (root / baseline).resolve() if not baseline.is_absolute() else baseline.resolve()
        if args.prs_json and args.repo:
            raise FailClosed("use either --prs-json (offline) or --repo (live), not both")
        if args.repo:
            prs, pinned_base = load_prs_live(args.repo, root, args.base_ref)
            base_ref = pinned_base
        elif args.prs_json:
            prs = load_prs_json(args.prs_json)
            base_ref = args.base_ref
        else:
            raise FailClosed("provide --prs-json (offline mode) or --repo (live mode)")
        report = build_report(root, baseline, base_ref, prs)
    except FailClosed as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 2
    except Exception as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 2
    sys.stdout.write(render_markdown(report) if args.format == "markdown" else render_json(report))
    return 0


if __name__ == "__main__":
    sys.exit(main())
