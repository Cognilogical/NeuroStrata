"""Nous Hermes (hermesagent.com) plugin shim for NeuroStrata.

Thin adapter only: hook events are normalized and delegated to the canonical
Node bridge (`dist/bridge.mjs`). No NeuroStrata business logic lives here.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
from typing import Any

from .bridge_client import call_bridge

_HOOKS = [
    "session_start",
    "session_end",
    "pre_tool_call",
    "post_tool_call",
    "user_prompt_submit",
    "pre_compact",
    "subagent_start",
    "subagent_stop",
]


def _project_root(event: dict[str, Any]) -> str:
    for key in ("project_root", "projectRoot", "cwd", "working_dir", "workingDir"):
        value = event.get(key)
        if isinstance(value, str) and value.strip():
            return os.path.realpath(os.path.abspath(value))
    return os.path.realpath(os.getcwd())


def _session_id(event: dict[str, Any]) -> str | None:
    for key in ("session_id", "sessionId"):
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
            return bool(getter("strictMode", False))
        except Exception:
            return False
    cfg = getattr(ctx, "config", None)
    if isinstance(cfg, dict):
        return bool(cfg.get("strictMode", False))
    return False


def _namespace(project_root: str) -> str | None:
    cfg = Path(project_root) / ".hermes" / "plugins" / "neurostrata" / "neurostrata.json"
    try:
        data = json.loads(cfg.read_text("utf-8"))
    except Exception:
        return None
    ns = data.get("namespace")
    return ns if isinstance(ns, str) and ns.strip() else None


def register(ctx: Any, config: dict[str, Any] | None = None) -> None:
    strict_mode = _config_strict_mode(ctx, config)

    def make_handler(hook_name: str):
        def handler(event: dict[str, Any] | None = None, **kwargs: Any):
            payload = dict(event or {})
            payload.update(kwargs)
            payload.setdefault("hook_event_name", hook_name)
            payload.setdefault("hookEventName", hook_name)
            project_root = _project_root(payload)
            bridge_payload = {
                "hook_event_name": hook_name,
                "session_id": _session_id(payload),
                "project_root": project_root,
                "namespace": _namespace(project_root),
                "strict_mode": strict_mode,
                "tool_name": payload.get("tool_name") or payload.get("toolName"),
                "tool_input": payload.get("tool_input")
                or payload.get("toolInput")
                or payload.get("input")
                or {},
                "event": payload,
            }
            result = call_bridge(bridge_payload, project_root=project_root)
            if hook_name == "pre_tool_call":
                decision = result.get("hookSpecificOutput", {}).get("permissionDecision")
                if decision == "deny":
                    reason = result.get("hookSpecificOutput", {}).get(
                        "permissionDecisionReason",
                        "Blocked by NeuroStrata guard.",
                    )
                    raise RuntimeError(reason)
            return result

        return handler

    for hook_name in _HOOKS:
        ctx.register_hook(hook_name, make_handler(hook_name))
