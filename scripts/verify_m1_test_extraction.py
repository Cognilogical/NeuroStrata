#!/usr/bin/env python3
"""M1 test-module extraction evals for the ladybug store split (issue #876).

Implements checks S1, S2, S3, S4, S6 and S7 of
``docs/superpowers/plans/2026-12-22-ladybug-m1-test-module-extraction.md``:

S1  ``cargo test --list`` names and ignored state are identical base vs head.
S2  ``verify-store-split.py verify --approved-delta`` passes with no move map.
S3  Every batch module is declared exactly once as ``#[cfg(test)] mod <name>;``
    at the root, resolves to a direct child file, and keeps ``pub(crate)`` on
    ``managed_projection_probe``.
S4  The root line count shrank by at least the extracted lines minus a
    tolerance.
S6  The production module-tree text (``#[cfg(test)]`` subtrees excluded) hashes
    identically at base and head.
S7  No moved file contains a location-dependent macro (``file!``, ``line!``,
    ``column!``, ``module_path!``, ``include*!``).

Each check prints PASS or FAIL and the process exits non-zero when any check
fails. A check fails closed when one of its inputs is missing or unreadable.
"""
from __future__ import annotations

import argparse
import importlib.util
import re
import subprocess
import sys
from pathlib import Path

M0_HEAD_COMMIT = "5922473425f300f459eb86adda3898b9f5a525c9"
ROOT_REL = "src/store/ladybug.rs"
CHILD_DIR_REL = "src/store/ladybug"

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent

DEFAULT_BATCH = (
    "store_limits_tests",
    "checkpoint_latch_tests",
    "fault_injection",
    "alias_race_hook",
    "managed_projection_probe",
    "valid_to_tests",
    "tests",
    "turn_holder_tests",
    "wal_zero_record",
    "wal_semantic_loss",
    "wal_preservation",
    "store_migration",
    "store_identity",
    "ontology_projection_tx_tests",
)

CHECKS = ("S1", "S2", "S3", "S4", "S6", "S7")

_VERIFIER = None


class EvalError(Exception):
    """A deterministic, user-facing evaluation failure."""


def load_verifier():
    """Import ``verify-store-split.py`` from this script's directory."""
    global _VERIFIER
    if _VERIFIER is not None:
        return _VERIFIER
    path = SCRIPT_DIR / "verify-store-split.py"
    if not path.is_file():
        raise EvalError(f"missing verifier: {path}")
    spec = importlib.util.spec_from_file_location("verify_store_split", path)
    if spec is None or spec.loader is None:  # pragma: no cover - defensive
        raise EvalError(f"cannot import verifier: {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules["verify_store_split"] = module
    spec.loader.exec_module(module)
    _VERIFIER = module
    return module


# ---------------------------------------------------------------------------
# Token helpers shared by the source-text checks
# ---------------------------------------------------------------------------


def _normalize_ident(text: str) -> str:
    return text[2:] if text.startswith("r#") else text


def _match_open(tokens: list, close_idx: int) -> int:
    """Index of the opener matching ``tokens[close_idx]``, scanning backwards."""
    pairs = {")": "(", "]": "[", "}": "{"}
    close = tokens[close_idx].text
    if close not in pairs:
        raise EvalError(f"token {close!r} at line {tokens[close_idx].line} is not a closer")
    opener = pairs[close]
    depth = 0
    for idx in range(close_idx, -1, -1):
        text = tokens[idx].text
        if text == close:
            depth += 1
        elif text == opener:
            depth -= 1
            if depth == 0:
                return idx
    raise EvalError(f"unbalanced {close!r} at line {tokens[close_idx].line}")


def _visibility_before(tokens: list, idx: int) -> tuple[str, int | None]:
    """Return ``(visibility, index of first visibility token)`` before ``idx``."""
    j = idx - 1
    if j >= 0 and tokens[j].text == ")":
        open_idx = _match_open(tokens, j)
        if open_idx > 0 and tokens[open_idx - 1].text == "pub":
            vis = "pub" + "".join(tok.text for tok in tokens[open_idx : j + 1])
            return vis, open_idx - 1
    return "", None


def _leading_attrs(tokens: list, idx: int) -> tuple[list[list], int]:
    """Attributes immediately before ``idx`` and the start of the leading run."""
    attrs: list[list] = []
    j = idx - 1
    while j >= 0:
        tok = tokens[j]
        if tok.kind == "doc":
            j -= 1
            continue
        if tok.text == "]":
            open_idx = _match_open(tokens, j)
            if open_idx > 0 and tokens[open_idx - 1].text == "#":
                attrs.append(tokens[open_idx - 1 : j + 1])
                j = open_idx - 2
                continue
        break
    attrs.reverse()
    return attrs, j + 1


def _attr_meta(attr: list) -> list[str] | None:
    texts = [tok.text for tok in attr]
    if len(texts) >= 3 and texts[0] == "#" and texts[1] == "[" and texts[-1] == "]":
        return texts[2:-1]
    return None


def _is_cfg_attr(attr: list) -> bool:
    meta = _attr_meta(attr)
    return bool(meta) and meta[0] == "cfg" and len(meta) >= 2 and meta[1] == "("


def _is_exact_cfg_test(attr: list) -> bool:
    return _attr_meta(attr) == ["cfg", "(", "test", ")"]


_TRUE, _FALSE, _UNKNOWN = "true", "false", "unknown"


def _match_delim_text(tokens: list[str], open_idx: int) -> int:
    pairs = {"(": ")", "[": "]", "{": "}"}
    opener = tokens[open_idx]
    closer = pairs[opener]
    depth = 0
    for idx in range(open_idx, len(tokens)):
        if tokens[idx] == opener:
            depth += 1
        elif tokens[idx] == closer:
            depth -= 1
            if depth == 0:
                return idx
    raise EvalError(f"unbalanced {opener!r} in cfg attribute")


def _split_commas(tokens: list[str], start: int, end: int) -> list[list[str]]:
    groups: list[list[str]] = []
    current: list[str] = []
    depth = 0
    for idx in range(start, end):
        text = tokens[idx]
        if text in ("(", "[", "{"):
            depth += 1
        elif text in (")", "]", "}"):
            depth -= 1
        if text == "," and depth == 0:
            groups.append(current)
            current = []
            continue
        current.append(text)
    groups.append(current)
    return [group for group in groups if group]


def _eval_cfg_expr(tokens: list[str], i: int) -> tuple[str, int]:
    """Evaluate a cfg predicate with ``test`` false and every other atom unknown."""
    if i >= len(tokens):
        return _FALSE, i
    name = _normalize_ident(tokens[i])
    if name in ("all", "any", "not") and i + 1 < len(tokens) and tokens[i + 1] == "(":
        close = _match_delim_text(tokens, i + 1)
        args = _split_commas(tokens, i + 2, close)
        values = [_eval_cfg_expr(arg, 0)[0] for arg in args]
        if name == "not":
            value = values[0] if values else _FALSE
            result = {_TRUE: _FALSE, _FALSE: _TRUE, _UNKNOWN: _UNKNOWN}[value]
        elif name == "all":
            if _FALSE in values:
                result = _FALSE
            elif _UNKNOWN in values:
                result = _UNKNOWN
            else:
                result = _TRUE
        else:  # any
            if _TRUE in values:
                result = _TRUE
            elif _UNKNOWN in values:
                result = _UNKNOWN
            else:
                result = _FALSE
        return result, close + 1
    j = i + 1
    if j < len(tokens) and tokens[j] == "=":
        j += 2
    base = _FALSE if name == "test" else _UNKNOWN
    return base, j


def _cfg_value(attr: list) -> str:
    meta = _attr_meta(attr)
    if not meta or meta[0] != "cfg" or len(meta) < 4 or meta[1] != "(" or meta[-1] != ")":
        return _UNKNOWN
    value, consumed = _eval_cfg_expr(meta[2:-1], 0)
    return value if consumed == len(meta[2:-1]) else _UNKNOWN


def _is_test_only(attrs: list[list]) -> bool:
    """True when some cfg attribute makes the item impossible outside test builds."""
    return any(_is_cfg_attr(attr) and _cfg_value(attr) == _FALSE for attr in attrs)


def top_level_mods(tokens: list) -> list[dict]:
    """Depth-0 ``mod`` items with their leading attributes and visibility."""
    mods: list[dict] = []
    depth = 0
    i = 0
    total = len(tokens)
    while i < total:
        tok = tokens[i]
        if tok.kind == "punct" and tok.text in "([{":
            depth += 1
            i += 1
            continue
        if tok.kind == "punct" and tok.text in ")]}":
            depth -= 1
            i += 1
            continue
        if (
            depth == 0
            and tok.text == "mod"
            and i + 1 < total
            and tokens[i + 1].kind == "ident"
        ):
            nxt = tokens[i + 2] if i + 2 < total else None
            if nxt is not None and nxt.text in (";", "{"):
                vis, vis_start = _visibility_before(tokens, i)
                attr_idx = vis_start if vis_start is not None else i
                attrs, attrs_start = _leading_attrs(tokens, attr_idx)
                end = i + 2 if nxt.text == ";" else load_verifier().match_delim(tokens, i + 2) - 1
                mods.append(
                    {
                        "name": _normalize_ident(tokens[i + 1].text),
                        "form": "decl" if nxt.text == ";" else "inline",
                        "vis": vis,
                        "attrs": attrs,
                        "line": tok.line,
                        "start": attrs_start,
                        "end": end,
                    }
                )
                i = end + 1
                continue
        i += 1
    return mods


# ---------------------------------------------------------------------------
# S1 - test names and ignored state
# ---------------------------------------------------------------------------


def parse_test_list(path: Path) -> dict[str, bool]:
    """Parse ``cargo test -- --list`` output into ``{name: ignored}``."""
    if not path.is_file():
        raise EvalError(f"missing test list: {path}")
    try:
        text = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        raise EvalError(f"cannot read test list {path}: {exc}") from exc
    entries: dict[str, bool] = {}
    for raw in text.splitlines():
        line = raw.strip()
        if not line or ": " not in line:
            continue
        name, _, meta = line.rpartition(": ")
        parts = [part.strip() for part in meta.split(",")]
        if not parts or parts[0] != "test":
            continue
        if not name:
            raise EvalError(f"empty test name in {path}: {raw!r}")
        ignored = "ignored" in parts[1:]
        if name in entries and entries[name] != ignored:
            raise EvalError(f"conflicting ignored state for duplicate test {name} in {path}")
        entries[name] = ignored
    if not entries:
        raise EvalError(f"no test entries found in {path}")
    return entries


def apply_ignored_list(entries: dict[str, bool], ignored_path: Path) -> dict[str, bool]:
    """Set each test's ignored state from a ``-- --list --ignored`` listing.

    libtest prints ``name: test`` for ignored tests in a plain ``--list``, so
    the ignored state can only come from the ``--ignored`` listing. A name in
    that listing that the plain listing lacks is a malformed input.
    """
    ignored = set(parse_test_list(ignored_path)) if _has_entries(ignored_path) else set()
    unknown = sorted(ignored - set(entries))
    if unknown:
        raise EvalError(f"ignored list {ignored_path} names unknown test(s): {_preview(unknown)}")
    return {name: name in ignored for name in entries}


def _has_entries(path: Path) -> bool:
    """True when an ignored-only listing names at least one test.

    An empty ``--ignored`` listing is valid (no ignored tests); ``parse_test_list``
    rejects it, so the check is made here first.
    """
    try:
        text = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        raise EvalError(f"cannot read ignored list {path}: {exc}") from exc
    lines = text.splitlines()
    # A real listing ends with libtest's "N test(s), M benchmark(s)" summary.
    # Without it the capture failed or was cut short; it is not "nothing ignored".
    if not any(re.fullmatch(r"\d+ tests?, \d+ benchmarks?", line.strip()) for line in lines):
        raise EvalError(f"ignored list {path} has no libtest summary line (failed capture?)")
    return any(": test" in line for line in lines)


def _preview(names: list[str], limit: int = 5) -> str:
    shown = ", ".join(names[:limit])
    return shown + (f" (+{len(names) - limit} more)" if len(names) > limit else "")


def check_s1(
    base_test_list: Path | None,
    head_test_list: Path | None,
    approved_new_tests: tuple[str, ...] = (),
    base_ignored_list: Path | None = None,
    head_ignored_list: Path | None = None,
) -> list[str]:
    failures: list[str] = []
    if (base_ignored_list is None) != (head_ignored_list is None):
        failures.append("S1: give both --base-ignored-list and --head-ignored-list, or neither")
    if base_test_list is None:
        failures.append("S1: missing --base-test-list")
    if head_test_list is None:
        failures.append("S1: missing --head-test-list")
    if failures:
        return failures
    try:
        base = parse_test_list(base_test_list)
        head = parse_test_list(head_test_list)
        if base_ignored_list is not None and head_ignored_list is not None:
            base = apply_ignored_list(base, base_ignored_list)
            head = apply_ignored_list(head, head_ignored_list)
    except EvalError as exc:
        return [f"S1: {exc}"]
    dropped = sorted(set(base) - set(head))
    added = sorted(set(head) - set(base))
    # An approved new test must really be new: naming one that already exists
    # or is missing would let the allowance hide a drop or a rename.
    for name in approved_new_tests:
        if name in base:
            failures.append(f"S1: approved new test already exists at base: {name}")
        elif name not in head:
            failures.append(f"S1: approved new test is missing at head: {name}")
    added = [name for name in added if name not in approved_new_tests]
    state_changed = sorted(name for name in set(base) & set(head) if base[name] != head[name])
    if dropped:
        failures.append(f"S1: {len(dropped)} test(s) dropped: {_preview(dropped)}")
    if added:
        failures.append(f"S1: {len(added)} test(s) added or renamed: {_preview(added)}")
    for name in state_changed:
        failures.append(
            f"S1: ignored state changed for {name}: "
            f"{'ignored' if base[name] else 'run'} -> {'ignored' if head[name] else 'run'}"
        )
    if len(state_changed) > 10:
        failures.append(f"S1: ... {len(state_changed) - 10} more ignored-state changes")
    return failures


# ---------------------------------------------------------------------------
# S2 - mechanical verifier against the base manifest
# ---------------------------------------------------------------------------


def check_s2(
    root: Path,
    base_manifest: Path | None,
    approved_delta: Path | None,
) -> list[str]:
    failures: list[str] = []
    if base_manifest is None:
        failures.append("S2: missing --base-manifest")
    if approved_delta is None:
        failures.append("S2: missing --approved-delta")
    if failures:
        return failures
    verifier = SCRIPT_DIR / "verify-store-split.py"
    if not verifier.is_file():
        return [f"S2: missing verifier: {verifier}"]
    cmd = [
        sys.executable,
        str(verifier),
        "verify",
        "--base",
        str(base_manifest),
        "--root",
        str(root),
        "--approved-delta",
        str(approved_delta),
    ]
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    except OSError as exc:
        return [f"S2: cannot run verifier: {exc}"]
    if proc.returncode == 0:
        return []
    errors = [line for line in proc.stderr.strip().splitlines() if line]
    shown = errors[:20]
    failures.append(f"S2: verify failed (exit {proc.returncode})")
    failures.extend(f"  {line}" for line in shown)
    if len(errors) > len(shown):
        failures.append(f"  ... {len(errors) - len(shown)} more verifier error(s)")
    return failures


# ---------------------------------------------------------------------------
# S3 - root declarations, child files, preserved visibility
# ---------------------------------------------------------------------------


def check_s3(root: Path, batch: list[str]) -> list[str]:
    failures: list[str] = []
    root_file = root / ROOT_REL
    if not root_file.is_file():
        return [f"S3: missing {root_file}"]
    try:
        tokens = load_verifier().tokenize(root_file.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError) as exc:
        return [f"S3: cannot read {root_file}: {exc}"]
    mods = top_level_mods(tokens)
    by_name: dict[str, list[dict]] = {}
    for entry in mods:
        by_name.setdefault(entry["name"], []).append(entry)
    for name in batch:
        found = by_name.get(name, [])
        if len(found) != 1:
            forms = ", ".join(f"{entry['form']}@{entry['line']}" for entry in found) or "none"
            failures.append(
                f"S3: {name}: expected exactly one top-level module item, "
                f"found {len(found)} ({forms})"
            )
            continue
        entry = found[0]
        if entry["form"] != "decl":
            failures.append(
                f"S3: {name}: module is still inline at line {entry['line']}; "
                f"expected `mod {name};`"
            )
        cfg_attrs = [attr for attr in entry["attrs"] if _is_cfg_attr(attr)]
        if len(cfg_attrs) != 1 or not _is_exact_cfg_test(cfg_attrs[0]):
            rendered = "; ".join(" ".join(tok.text for tok in attr) for attr in cfg_attrs)
            failures.append(
                f"S3: {name}: expected exactly one `#[cfg(test)]` attribute, "
                f"found {rendered or 'none'}"
            )
        expected_vis = "pub(crate)" if name == "managed_projection_probe" else ""
        if entry["vis"] != expected_vis:
            failures.append(
                f"S3: {name}: visibility {entry['vis'] or 'private'} != "
                f"expected {expected_vis or 'private'}"
            )
        child = root / CHILD_DIR_REL / f"{name}.rs"
        if child.is_symlink() or not child.is_file():
            failures.append(
                f"S3: {name}: missing direct child file {CHILD_DIR_REL}/{name}.rs"
            )
    # `fault_injected!` expands to `fault_injection::...` and is textually scoped,
    # so the module declaration has to stay above the macro definition.
    if "fault_injection" in batch and len(by_name.get("fault_injection", [])) == 1:
        macro_line = next(
            (
                tok.line
                for idx, tok in enumerate(tokens[:-2])
                if tok.text == "macro_rules"
                and tokens[idx + 1].text == "!"
                and tokens[idx + 2].text == "fault_injected"
            ),
            None,
        )
        declared = by_name["fault_injection"][0]["line"]
        if macro_line is not None and declared > macro_line:
            failures.append(
                f"S3: fault_injection is declared at line {declared}, after "
                f"`macro_rules! fault_injected` at line {macro_line}"
            )
    return failures


# ---------------------------------------------------------------------------
# S4 - root line-count shrink
# ---------------------------------------------------------------------------


def check_s4(
    root: Path,
    base_root_lines: int | None,
    extracted_lines: int | None,
    tolerance: int,
) -> list[str]:
    if base_root_lines is None:
        return ["S4: missing --base-root-lines"]
    if extracted_lines is None:
        return ["S4: missing --extracted-lines"]
    if base_root_lines <= 0 or extracted_lines <= 0:
        return ["S4: --base-root-lines and --extracted-lines must be positive"]
    root_file = root / ROOT_REL
    if not root_file.is_file():
        return [f"S4: missing {root_file}"]
    try:
        head_lines = len(root_file.read_text(encoding="utf-8").splitlines())
    except (OSError, UnicodeDecodeError) as exc:
        return [f"S4: cannot read {root_file}: {exc}"]
    shrink = base_root_lines - head_lines
    required = extracted_lines - tolerance
    if shrink < required:
        return [
            f"S4: root shrank {shrink} line(s) ({base_root_lines} -> {head_lines}); "
            f"expected at least {required} ({extracted_lines} extracted - "
            f"{tolerance} tolerance)"
        ]
    return []


# ---------------------------------------------------------------------------
# S6 - production module-tree text identity
# ---------------------------------------------------------------------------


def _module_dir_for_file(rel: str) -> str:
    parts = rel.split("/")
    filename = parts[-1]
    parent = "/".join(parts[:-1])
    if filename == "mod.rs":
        return parent
    stem = filename[:-3] if filename.endswith(".rs") else filename
    return f"{parent}/{stem}" if parent else stem


def _tree_contents_from_root(root: Path) -> dict[str, str]:
    verifier = load_verifier()
    main = root / ROOT_REL
    if not main.is_file():
        raise EvalError(f"missing {main}")
    try:
        contents = {ROOT_REL: main.read_text(encoding="utf-8")}
        child_dir = root / CHILD_DIR_REL
        if child_dir.exists():
            if child_dir.is_symlink() or not child_dir.is_dir():
                raise EvalError(f"module child path is not a directory: {child_dir}")
            for path in verifier._collect_child_rs_files(root, child_dir):
                rel = path.relative_to(root).as_posix()
                contents[rel] = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        raise EvalError(f"cannot read module tree under {root}: {exc}") from exc
    return contents


def _tree_contents_from_git(root: Path, ref: str) -> dict[str, str]:
    def git(*args: str) -> bytes:
        proc = subprocess.run(
            ["git", "-C", str(root), *args],
            capture_output=True,
            check=False,
        )
        if proc.returncode != 0:
            message = proc.stderr.decode("utf-8", "replace").strip()
            raise EvalError(f"git {' '.join(args)} failed: {message}")
        return proc.stdout

    listing = git("ls-tree", "-r", "--name-only", ref, "--", ROOT_REL, CHILD_DIR_REL)
    contents: dict[str, str] = {}
    for rel in listing.decode("utf-8").splitlines():
        if not rel.endswith(".rs"):
            continue
        try:
            contents[rel] = git("show", f"{ref}:{rel}").decode("utf-8")
        except UnicodeDecodeError as exc:
            raise EvalError(f"cannot decode {rel} at {ref}: {exc}") from exc
    if ROOT_REL not in contents:
        raise EvalError(f"missing {ROOT_REL} at {ref}")
    return contents


def _resolve_child(contents: dict[str, str], module_dir: str, name: str) -> str:
    for candidate in (f"{module_dir}/{name}.rs", f"{module_dir}/{name}/mod.rs"):
        if candidate in contents:
            return candidate
    raise EvalError(f"cannot resolve `mod {name};` under {module_dir}")


def _emit_production_file(
    contents: dict[str, str],
    rel: str,
    out: list,
    stack: tuple[str, ...],
) -> None:
    if rel in stack:
        raise EvalError(f"module cycle at {rel}: {' -> '.join(stack + (rel,))}")
    if rel not in contents:
        raise EvalError(f"missing module file: {rel}")
    verifier = load_verifier()
    tokens = verifier.tokenize(contents[rel])
    _emit_production_range(
        contents, tokens, 0, len(tokens), rel, _module_dir_for_file(rel), out, stack + (rel,)
    )


def _emit_production_range(
    contents: dict[str, str],
    tokens: list,
    start: int,
    end: int,
    rel: str,
    module_dir: str,
    out: list,
    stack: tuple[str, ...],
) -> None:
    verifier = load_verifier()
    depth = 0
    i = start
    last = start
    while i < end:
        tok = tokens[i]
        if tok.kind == "punct" and tok.text in "([{":
            depth += 1
            i += 1
            continue
        if tok.kind == "punct" and tok.text in ")]}":
            depth -= 1
            i += 1
            continue
        if (
            depth == 0
            and tok.text == "mod"
            and i + 1 < end
            and tokens[i + 1].kind == "ident"
        ):
            nxt = tokens[i + 2] if i + 2 < end else None
            if nxt is not None and nxt.text in (";", "{"):
                name = _normalize_ident(tokens[i + 1].text)
                vis, vis_start = _visibility_before(tokens, i)
                attr_idx = vis_start if vis_start is not None else i
                attrs, item_start = _leading_attrs(tokens, attr_idx)
                item_end = (
                    i + 2 if nxt.text == ";" else verifier.match_delim(tokens, i + 2) - 1
                )
                out.extend(tokens[last:item_start])
                if not _is_test_only(attrs):
                    out.extend(tokens[item_start : i + 2])
                    if nxt.text == "{":
                        out.append(tokens[i + 2])
                        _emit_production_range(
                            contents,
                            tokens,
                            i + 3,
                            item_end,
                            rel,
                            module_dir,
                            out,
                            stack,
                        )
                        out.append(tokens[item_end])
                    else:
                        child = _resolve_child(contents, module_dir, name)
                        out.append(verifier.Token("{", tok.line, "punct"))
                        _emit_production_file(contents, child, out, stack)
                        out.append(verifier.Token("}", tok.line, "punct"))
                last = item_end + 1
                i = item_end + 1
                continue
        i += 1
    out.extend(tokens[last:end])


def production_tree_hash(contents: dict[str, str]) -> str:
    verifier = load_verifier()
    out: list = []
    _emit_production_file(contents, ROOT_REL, out, ())
    return verifier.hash_tokens(out)


def check_s6(
    root: Path,
    base_ref: str | None,
    base_root: Path | None,
    base_production_hash: str | None,
) -> list[str]:
    try:
        head_hash = production_tree_hash(_tree_contents_from_root(root))
    except EvalError as exc:
        return [f"S6: cannot hash head tree: {exc}"]
    base_hash: str | None = None
    try:
        if base_production_hash:
            candidate = base_production_hash.strip().lower()
            if not re.fullmatch(r"[0-9a-f]{64}", candidate):
                return [f"S6: invalid --base-production-hash: {base_production_hash!r}"]
            base_hash = candidate
        elif base_root is not None:
            base_hash = production_tree_hash(_tree_contents_from_root(base_root))
        elif base_ref:
            base_hash = production_tree_hash(_tree_contents_from_git(root, base_ref))
        else:
            return ["S6: missing base input (--base-ref, --base-root or --base-production-hash)"]
    except EvalError as exc:
        return [f"S6: cannot hash base tree: {exc}"]
    if base_hash != head_hash:
        return [
            f"S6: production module-tree text changed: base {base_hash[:16]}... "
            f"!= head {head_hash[:16]}..."
        ]
    return []


# ---------------------------------------------------------------------------
# S7 - location-dependent macros in moved files
# ---------------------------------------------------------------------------


def _find_location_macros(tokens: list) -> list[tuple[int, str]]:
    names = ("include", "include_str", "include_bytes", "file", "module_path", "line", "column")
    found: list[tuple[int, str]] = []
    for idx in range(len(tokens) - 2):
        tok = tokens[idx]
        if tok.kind != "ident":
            continue
        name = _normalize_ident(tok.text)
        if (
            name in names
            and tokens[idx + 1].text == "!"
            and tokens[idx + 2].text in ("(", "[", "{")
        ):
            found.append((tok.line, name))
    return found


def check_s7(root: Path, batch: list[str]) -> list[str]:
    verifier = load_verifier()
    finder = getattr(verifier, "_find_location_macro_invocations", _find_location_macros)
    failures: list[str] = []
    for name in batch:
        path = root / CHILD_DIR_REL / f"{name}.rs"
        if path.is_symlink() or not path.is_file():
            failures.append(f"S7: {name}: missing moved file {CHILD_DIR_REL}/{name}.rs")
            continue
        try:
            tokens = verifier.tokenize(path.read_text(encoding="utf-8"))
        except (OSError, UnicodeDecodeError) as exc:
            failures.append(f"S7: {name}: cannot read {path}: {exc}")
            continue
        hits = finder(tokens)
        if name == "tests":  # the test module may name itself
            hits = [hit for hit in hits if hit[1] != "module_path"]
        if hits:
            rendered = ", ".join(f"{macro}! at line {line}" for line, macro in hits[:10])
            failures.append(
                f"S7: {name}: location-dependent macro(s) in moved file: {rendered}"
            )
    return failures


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def parse_batch(raw: list[str] | None) -> list[str]:
    if not raw:
        return list(DEFAULT_BATCH)
    names: list[str] = []
    for chunk in raw:
        for part in re.split(r"[\s,]+", chunk):
            if part and part not in names:
                names.append(part)
    return names or list(DEFAULT_BATCH)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="M1 ladybug test-module extraction evals (S1/S2/S3/S4/S6/S7)."
    )
    parser.add_argument("--root", default=str(REPO_ROOT), help="repository root")
    parser.add_argument(
        "--batch",
        nargs="+",
        default=None,
        help="module names to extract (space/comma separated); default all 14",
    )
    parser.add_argument("--base-test-list", default=None, help="cargo test --list at base")
    parser.add_argument("--head-test-list", default=None, help="cargo test --list at head")
    parser.add_argument(
        "--base-ignored-list",
        default=None,
        help="cargo test -- --list --ignored at base (real ignored state; "
        "a plain --list prints ignored tests as plain tests)",
    )
    parser.add_argument("--head-ignored-list", default=None, help="same, at head")
    parser.add_argument(
        "--approved-new-test",
        action="append",
        default=[],
        help="a test name that M1 is allowed to add (repeatable); must be new",
    )
    parser.add_argument("--base-manifest", default=None, help="base inventory manifest")
    parser.add_argument("--approved-delta", default=None, help="approved delta JSON")
    parser.add_argument("--base-root-lines", type=int, default=None, help="root lines at base")
    parser.add_argument(
        "--extracted-lines", type=int, default=None, help="lines expected to leave the root"
    )
    parser.add_argument(
        "--tolerance", type=int, default=50, help="line-count tolerance for S4 (default 50)"
    )
    parser.add_argument(
        "--base-ref",
        default=M0_HEAD_COMMIT,
        help="git ref for the S6 base module tree (default: the merged M0 head)",
    )
    parser.add_argument("--base-root", default=None, help="S6 base tree directory (overrides ref)")
    parser.add_argument(
        "--base-production-hash",
        default=None,
        help="S6 pinned base production-tree hash (overrides ref and root)",
    )
    parser.add_argument(
        "--checks",
        default=",".join(CHECKS),
        help=f"comma-separated checks to run (default {','.join(CHECKS)})",
    )
    return parser


def _path_or_none(value: str | None) -> Path | None:
    return Path(value) if value else None


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    root = Path(args.root)
    batch = parse_batch(args.batch)
    selected = [part.strip() for part in args.checks.split(",") if part.strip()]
    if not selected:
        print("no checks selected", file=sys.stderr)
        return 2
    unknown = [name for name in selected if name not in CHECKS]
    if unknown:
        print(f"unknown check(s): {', '.join(unknown)}", file=sys.stderr)
        return 2
    results: list[tuple[str, list[str]]] = []
    if "S1" in selected:
        s1_failures = check_s1(
            _path_or_none(args.base_test_list),
            _path_or_none(args.head_test_list),
            tuple(args.approved_new_test),
            _path_or_none(args.base_ignored_list),
            _path_or_none(args.head_ignored_list),
        )
        # A plain --list cannot see #[ignore], so the CLI never accepts S1
        # without the real ignored listings.
        if args.base_ignored_list is None and args.head_ignored_list is None:
            s1_failures.append(
                "S1: --base-ignored-list and --head-ignored-list are required "
                "(cargo test -- --list --ignored at each revision)"
            )
        results.append(("S1", s1_failures))
    if "S2" in selected:
        results.append(
            (
                "S2",
                check_s2(
                    root,
                    _path_or_none(args.base_manifest),
                    _path_or_none(args.approved_delta),
                ),
            )
        )
    if "S3" in selected:
        results.append(("S3", check_s3(root, batch)))
    if "S4" in selected:
        results.append(
            (
                "S4",
                check_s4(
                    root,
                    args.base_root_lines,
                    args.extracted_lines,
                    args.tolerance,
                ),
            )
        )
    if "S6" in selected:
        results.append(
            (
                "S6",
                check_s6(
                    root,
                    args.base_ref,
                    _path_or_none(args.base_root),
                    args.base_production_hash,
                ),
            )
        )
    if "S7" in selected:
        results.append(("S7", check_s7(root, batch)))
    failed = 0
    for name, failures in results:
        if failures:
            failed += 1
            print(f"{name}: FAIL")
            for failure in failures:
                for line in failure.splitlines():
                    print(f"  {line}")
        else:
            print(f"{name}: PASS")
    print(f"SUMMARY: {len(results) - failed}/{len(results)} checks passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
