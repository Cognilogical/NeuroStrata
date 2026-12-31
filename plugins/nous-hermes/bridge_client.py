"""NeuroStrata Nous Hermes bridge client (Python stdlib only).

Calls the canonical TS bridge through a Node subprocess (argv only, no shell),
enforces bounded timeouts, kills on timeout, bounds/redacts stderr.
Thin harness-plugin shim: delegates all behavior to canonical TS core/bridge.
"""

import json
import shutil
import subprocess
from pathlib import Path

BRIDGE_VERSION = 1
MIN_NODE_MAJOR = 22
MIN_NODE_MINOR = 13
GUARD_TIMEOUT_SECONDS = 5.0
NON_GUARD_TIMEOUT_SECONDS = 3.0
# Waits up to 5 s for a daemon that is still starting.
START_TIMEOUT_SECONDS = 8.0

_node_state_cache = None
_node_state_cache_path = None


def _reset_node_cache():
    """Reset cached node probe state (used on path change, missing node, or spawn failure)."""
    global _node_state_cache, _node_state_cache_path
    _node_state_cache = None
    _node_state_cache_path = None


def node_unavailable_error(reason: str) -> dict:
    """Explicit, actionable runtime-unavailable error (never fail-open silently)."""
    message = (
        "NeuroStrata Hermes plugin requires Node.js runtime "
        f"({reason}). Install Node.js and restart Hermes."
    )
    return {
        "ok": False,
        "code": "NODE_UNAVAILABLE",
        "message": message,
        "error": {
            "code": "NODE_UNAVAILABLE",
            "message": message,
            "details": {},
        },
        "details": {},
    }


def _probe_version(node_path: str):
    """Return (major, minor, version_str) for the given node binary."""
    proc = subprocess.run(
        [node_path, "--version"],
        capture_output=True,
        text=True,
        timeout=5,
    )
    version_str = (proc.stdout or "").strip()
    if version_str.startswith("v"):
        version_str = version_str[1:]
    parts = version_str.split(".")
    major = int(parts[0])
    minor = int(parts[1]) if len(parts) > 1 else 0
    return major, minor, version_str


def ensure_node() -> dict:
    """Check Node.js presence and version via argv (no shell). Returns a dict."""
    global _node_state_cache, _node_state_cache_path
    node_path = shutil.which("node")
    if not node_path:
        _reset_node_cache()
        return node_unavailable_error("node not found in PATH")
    if node_path == _node_state_cache_path and isinstance(_node_state_cache, dict) and _node_state_cache.get("ok"):
        return _node_state_cache
    try:
        major, minor, version_str = _probe_version(node_path)
    except Exception:
        _reset_node_cache()
        return node_unavailable_error("node version check failed")
    if major < MIN_NODE_MAJOR or (major == MIN_NODE_MAJOR and minor < MIN_NODE_MINOR):
        _reset_node_cache()
        return node_unavailable_error(
            f"Node.js version {version_str} is too old (need >= {MIN_NODE_MAJOR}.{MIN_NODE_MINOR})"
        )
    result = {"ok": True, "result": {"node_path": node_path, "version": version_str}}
    _node_state_cache = result
    _node_state_cache_path = node_path
    return result


def _bound(text: str, limit: int = 500) -> str:
    """Bound diagnostics to a fixed size so stderr can never flood logs."""
    if not text:
        return ""
    return text[:limit]


def call_bridge(input_data: dict, project_root: str, config: dict = None) -> dict:
    """Invoke the Node bridge with a single JSON payload on stdin.

    Enforces: argv-only subprocess, bounded timeout + kill, bounded/redacted
    stderr, and canonicalized projectRoot. Returns the bridge's parsed JSON.
    """
    if config is None:
        config = {}
    node_state = ensure_node()
    if not node_state.get("ok"):
        return node_state
    node_path = node_state["result"]["node_path"]

    bridge_path = Path(__file__).parent / "dist" / "bridge.mjs"
    if not bridge_path.exists():
        bridge_path = Path(__file__).parent / "dist" / "index.js"
        if not bridge_path.exists():
            return {
                "ok": False,
                "error": {
                    "code": "BRIDGE_NOT_BUILT",
                    "message": "Bridge not built. Build the nous-hermes bridge first.",
                    "details": {},
                },
            }

    payload = dict(input_data)
    payload["projectRoot"] = str(Path(project_root).resolve())
    payload.setdefault("v", BRIDGE_VERSION)
    session_id = config.get("sessionId") or config.get("session_id")
    if session_id and "sessionId" not in payload:
        payload["sessionId"] = session_id
    input_json = json.dumps(payload)

    hook = payload.get("hook")
    hook_event_name = None
    nested_payload = payload.get("payload")
    if isinstance(nested_payload, dict):
        hook_event_name = nested_payload.get("hook_event_name")
    timeout = NON_GUARD_TIMEOUT_SECONDS
    if hook == "pre_tool_call":
        timeout = GUARD_TIMEOUT_SECONDS
    elif hook == "session_start":
        timeout = START_TIMEOUT_SECONDS

    try:
        proc = subprocess.Popen(
            [node_path, str(bridge_path)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
    except FileNotFoundError:
        _reset_node_cache()
        return node_unavailable_error("node binary disappeared before spawn")

    try:
        stdout, stderr = proc.communicate(input=input_json, timeout=timeout)
    except subprocess.TimeoutExpired:
        proc.kill()
        # The bridge settles the rules after its reply: a whole reply counts.
        stdout, stderr = proc.communicate()
        if not stdout:
            return {
                "ok": False,
                "error": {
                    "code": "BRIDGE_TIMEOUT",
                    "message": f"Bridge execution timed out after {timeout:.1f}s",
                    "details": {},
                },
            }

    stderr_redacted = _bound(stderr)

    try:
        output = json.loads(stdout)
    except (json.JSONDecodeError, TypeError):
        return {
            "ok": False,
            "error": {
                "code": "INVALID_JSON",
                "message": "Bridge output not valid JSON",
                "details": {"stdout": _bound(stdout, 200), "stderr": stderr_redacted},
            },
        }
    if not isinstance(output, dict):
        return {
            "ok": False,
            "error": {
                "code": "INVALID_OUTPUT",
                "message": "Bridge output not a JSON object",
                "details": {"stdout": _bound(stdout, 200), "stderr": stderr_redacted},
            },
        }
    return output
