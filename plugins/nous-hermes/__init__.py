"""Nous Hermes (hermesagent.com) plugin shim for NeuroStrata.

Thin adapter only: hook events are normalized and delegated to the canonical
Node bridge (`dist/bridge.mjs`). No NeuroStrata business logic lives here.
"""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path
from typing import Any

try:
    from .bridge_client import call_bridge
except ImportError:  # pragma: no cover - test/standalone import path
    from bridge_client import call_bridge

_HOOK_SPECS = [
    ("pre_tool_call", "before_tool", "pre_tool_call", True),
    ("post_tool_call", "after_tool", "post_tool_call", False),
    ("pre_llm_call", "before_tool", "pre_llm_call", False),
    ("post_llm_call", "after_tool", "post_llm_call", False),
    ("on_session_start", "session_start", "session_start", False),
    # Not on_session_end: Hermes calls that after every prompt.
    ("on_session_finalize", "session_end", "session_end", False),
    # After a compaction the rules are due again. Not every version has it.
    ("post_compaction", "session_end", "post_compaction", False),
    ("subagent_start", "before_tool", "subagent_start", False),
    ("subagent_stop", "after_tool", "subagent_stop", False),
]

# What is remembered per session, for the newest ones: Hermes may never report
# an end. A dropped session counts as resumed at its next prompt; that report
# keeps the daemon's record of the rules it was sent.
_MAX_SESSIONS = 1000


def _remember(sessions: dict[str, str], session_id: str, folder: str) -> None:
    sessions.pop(session_id, None)
    sessions[session_id] = folder
    while len(sessions) > _MAX_SESSIONS:
        del sessions[next(iter(sessions))]


_FOLDER_HOOKS = ("on_session_start", "pre_llm_call")


def _folder(value: Any) -> str | None:
    if isinstance(value, str) and value.strip():
        return os.path.realpath(os.path.abspath(value))
    return None


def _event_folder(event: dict[str, Any]) -> str | None:
    for key in ("project_root", "projectRoot", "cwd", "working_dir", "workingDir"):
        folder = _folder(event.get(key))
        if folder:
            return folder
    return None


def _session_cwd(ctx: Any) -> str | None:
    """The session's project, where Hermes has `session_cwd` (1.1.2)."""
    try:
        return _folder(ctx.session_cwd())
    except Exception:
        return None


def _session_id(event: dict[str, Any]) -> str | None:
    for key in ("session_id", "sessionId"):
        value = event.get(key)
        if isinstance(value, str) and value.strip():
            return value
    return None


def _agent_id(event: dict[str, Any]) -> str | None:
    for key in ("agent_id", "agentId"):
        value = event.get(key)
        if isinstance(value, str) and value.strip():
            return value
    return None


def _config_strict_mode(ctx: Any, config: dict[str, Any] | None) -> bool:
    if isinstance(config, dict) and "strictMode" in config:
        return bool(config.get("strictMode"))
    getter = getattr(ctx, "get_config", None)
    if callable(getter):
        try:
            return bool(getter("strictMode", True))
        except Exception:
            return True
    cfg = getattr(ctx, "config", None)
    if isinstance(cfg, dict):
        return bool(cfg.get("strictMode", True))
    return True


def _namespace(project_root: str) -> str | None:
    plugin = Path(__file__).resolve().parent
    root = Path(project_root).resolve()
    candidates = [
        Path(project_root) / ".hermes" / "plugins" / "neurostrata" / "neurostrata.json",
        Path(project_root) / ".NeuroStrata" / "config.json",
    ]
    # A copy in a project's .hermes says nothing about another project.
    in_project = plugin.parts[-3:] == (".hermes", "plugins", "neurostrata")
    if not in_project or plugin.parents[2] in (root, *root.parents):
        candidates.append(plugin / "neurostrata.json")
    for cfg in candidates:
        try:
            data = json.loads(cfg.read_text("utf-8"))
        except Exception:
            continue
        if not isinstance(data, dict):
            continue
        ns = data.get("namespace")
        if isinstance(ns, str) and ns.strip():
            return ns
    return None


def _register_fn(ctx: Any):
    for name in ("register_hook", "add_hook", "on", "hook"):
        fn = getattr(ctx, name, None)
        if callable(fn):
            return fn
    return None


def _block(reason: str) -> dict[str, Any]:
    return {"action": "block", "message": reason, "reason": reason, "block": True}


def _allow(extra: dict[str, Any] | None = None) -> dict[str, Any]:
    out: dict[str, Any] = {"action": "allow"}
    if extra:
        out.update(extra)
    return out


def _warn(message: str) -> dict[str, Any]:
    """Prints a warning; the fields that carry it in a reply."""
    print(f"[neurostrata] {message}", file=sys.stderr)
    return {"warning": message, "message": message}


def register(ctx: Any, config: dict[str, Any] | None = None) -> None:
    register_hook = _register_fn(ctx)
    if register_hook is None:
        return

    strict_mode = _config_strict_mode(ctx, config)
    # Hermes ignores the reply of on_session_start: its text waits here for the
    # session's first pre_llm_call.
    held: dict[str | None, tuple[str, str]] = {}
    # Sessions whose start was reported. Hermes calls no on_session_start when a
    # session is resumed, so its first prompt here reports that.
    started: dict[str, str] = {}
    # The project of each session. One Hermes program runs the sessions of
    # several projects, its own folder is none of them, and session_cwd() gives
    # the project in the hooks of _FOLDER_HOOKS but not in on_session_finalize.
    folders: dict[str, str] = {}

    def project_root_of(hook_name: str, event: dict[str, Any]) -> str:
        session_id = _session_id(event) or ""
        known = folders.get(session_id)
        named = _event_folder(event)
        if named is None and (known is None or hook_name in _FOLDER_HOOKS):
            named = _session_cwd(ctx)
        if named and session_id and hook_name in _FOLDER_HOOKS:
            _remember(folders, session_id, named)
        return named or known or os.path.realpath(os.getcwd())

    def make_handler(hook_name: str, op: str, bridge_hook: str, is_guard: bool):
        def handler(event: dict[str, Any] | None = None, **kwargs: Any):
            payload = dict(event or {})
            nested = kwargs.pop("payload", None)
            if isinstance(nested, dict):
                payload.update(nested)
            payload.update(kwargs)
            payload.setdefault("hook_event_name", hook_name)
            payload.setdefault("hookEventName", hook_name)
            project_root = project_root_of(hook_name, payload)
            session_id = _session_id(payload)
            agent_id = _agent_id(payload)
            tool_name = (
                payload.get("tool_name")
                or payload.get("toolName")
                or payload.get("tool")
                or payload.get("name")
            )
            tool_input = (
                payload.get("tool_input")
                or payload.get("toolInput")
                or payload.get("args")
                or payload.get("input")
                or {}
            )
            bridge_payload = {
                "v": 1,
                "op": op,
                "hook": bridge_hook,
                "payload": {
                    "hook_event_name": hook_name,
                    "tool_name": tool_name,
                    "toolName": tool_name,
                    "tool_input": tool_input,
                    "toolInput": tool_input,
                    "tool_response": payload.get("tool_response") or payload.get("result"),
                    "is_error": bool(payload.get("is_error") or payload.get("isError")),
                    "session_id": session_id,
                    "sessionId": session_id,
                    "agent_id": agent_id,
                    "agentId": agent_id,
                    "namespace": _namespace(project_root),
                    "event": payload,
                },
                "config": {"strictMode": strict_mode},
                "projectRoot": project_root,
                "sessionId": session_id,
            }
            start = held.pop(session_id, None) if hook_name == "pre_llm_call" else None
            if start is not None and start[0] == project_root:
                bridge_payload["payload"]["start_context"] = start[1]
            resumed = (
                hook_name == "pre_llm_call"
                and session_id is not None
                and started.get(session_id) != project_root
            )
            if resumed:
                bridge_payload["payload"]["resumed"] = True
            if session_id and hook_name in _FOLDER_HOOKS:
                _remember(started, session_id, project_root)
            if hook_name == "on_session_start":
                held[session_id] = (project_root, "")
            elif hook_name == "on_session_finalize":
                held.pop(session_id, None)
                started.pop(session_id or "", None)
                folders.pop(session_id or "", None)
            result = call_bridge(
                bridge_payload,
                project_root,
                config={"strictMode": strict_mode, "sessionId": session_id},
            )
            if not result.get("ok"):
                if start is not None:
                    held[session_id] = start
                if resumed:
                    started.pop(session_id, None)
                err = result.get("error") or {}
                code = str(err.get("code") or result.get("code") or "BRIDGE_ERROR")
                message = str(err.get("message") or result.get("message") or "bridge error")
                msg = f"NeuroStrata bridge error ({code}): {message}"
                if is_guard and strict_mode:
                    return _block(msg)
                return _allow(_warn(msg))

            bridge_result = result.get("result") or {}
            decision = bridge_result.get("decision")
            if decision == "block":
                reason = str(bridge_result.get("message") or "Blocked by NeuroStrata guard.")
                if is_guard and strict_mode:
                    return _block(reason)
                return _allow(_warn(reason))

            # Without strict mode the bridge allows what the guard denied.
            warning = bridge_result.get("warning")
            extra: dict[str, Any] = _warn(str(warning)) if warning else {}
            if isinstance(bridge_result.get("context"), str) and bridge_result["context"]:
                if hook_name == "on_session_start":
                    held[session_id] = (project_root, bridge_result["context"])
                extra["additionalContext"] = bridge_result["context"]
                extra["context"] = bridge_result["context"]
            if isinstance(bridge_result.get("modifiedArgs"), dict):
                modified = bridge_result["modifiedArgs"]
                out: dict[str, Any] = {"action": "modify", "args": modified}
                out.update(extra)
                return out
            return _allow(extra)

        return handler

    for hook_name, op, bridge_hook, is_guard in _HOOK_SPECS:
        try:
            register_hook(hook_name, make_handler(hook_name, op, bridge_hook, is_guard))
        except Exception as exc:
            print(
                f"[neurostrata] failed to register hook '{hook_name}': {exc}",
                file=sys.stderr,
            )
