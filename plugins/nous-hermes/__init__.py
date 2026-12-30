"""Nous Hermes bridge plugin for NeuroStrata."""

import logging
import os

try:
    from . import bridge_client
    from .bridge_client import BRIDGE_VERSION, call_bridge, ensure_node
except ImportError:  # top-level import (tests load this file directly)
    import bridge_client
    from bridge_client import BRIDGE_VERSION, call_bridge, ensure_node

__all__ = ["register", "call_bridge", "ensure_node", "BRIDGE_VERSION"]

logger = logging.getLogger("neurostrata.hermes")

HOOK_NAMES = (
    "pre_tool_call",
    "post_tool_call",
    "on_tool_start",
    "transform_tool_result",
    "pre_llm_call",
    "post_llm_call",
    "on_session_start",
    "on_session_end",
    "subagent_start",
    "subagent_stop",
)

_HOOK_OP = {
    "pre_tool_call": "before_tool",
    "post_tool_call": "after_tool",
    "on_tool_start": "before_tool",
    "transform_tool_result": "after_tool",
    "pre_llm_call": "before_tool",
    "post_llm_call": "after_tool",
    "on_session_start": "session_start",
    "on_session_end": "session_end",
    "subagent_start": "before_tool",
    "subagent_stop": "after_tool",
}

_GUARD_HOOKS = frozenset({"pre_tool_call"})

_warned_once = set()


def _warn_once(key, message):
    if key not in _warned_once:
        _warned_once.add(key)
        logger.warning("%s", message)


def _ctx_attr(ctx, *names):
    for name in names:
        fn = getattr(ctx, name, None)
        if callable(fn):
            return fn
    return None


def _session_id_from(payload, ctx=None):
    for source in (payload, ctx):
        if isinstance(source, dict):
            sid = source.get("sessionId") or source.get("session_id")
            if isinstance(sid, str) and sid:
                return sid
    if ctx is not None:
        for attr in ("sessionId", "session_id"):
            sid = getattr(ctx, attr, None)
            if isinstance(sid, str) and sid:
                return sid
    return None


def _project_root_from(payload, ctx=None):
    for source in (payload, ctx):
        if isinstance(source, dict):
            root = source.get("projectRoot") or source.get("project_root")
            if isinstance(root, str) and root:
                return os.path.realpath(root)
    if ctx is not None:
        for attr in ("projectRoot", "project_root", "cwd"):
            root = getattr(ctx, attr, None)
            if isinstance(root, str) and root:
                return os.path.realpath(root)
    return os.getcwd()


def _block_result(reason):
    return {
        "action": "block",
        "reason": reason,
        "block": True,
        "message": reason,
    }


def _allow_result():
    return {"action": "allow"}


def _node_missing_result(hook_name, strict):
    err = bridge_client.node_unavailable_error("node not found in PATH")
    if hook_name in _GUARD_HOOKS and strict:
        return _block_result(err["message"])
    _warn_once(
        "node_unavailable",
        "NeuroStrata Hermes plugin requires Node.js runtime (node not found in "
        "PATH). Install Node.js and restart Hermes. Hook '%s' is disabled until "
        "then; this warning prints once per process." % hook_name,
    )
    return None


def _make_hook(hook_name, config):
    op = _HOOK_OP.get(hook_name, "after_tool")
    # Default warn (fail-soft) until real claim-state guard is wired.
    # Set strictMode=true to fail-closed on pre_tool_call.
    strict = bool(config.get("strictMode", False))

    def hook(payload=None, ctx=None, **kwargs):
        if payload is None:
            payload = kwargs or {}
        if not isinstance(payload, dict):
            payload = {"value": payload}

        input_data = {
            "v": BRIDGE_VERSION,
            "op": op,
            "hook": hook_name,
            "payload": payload,
            "config": config,
        }
        project_root = _project_root_from(payload, ctx)
        session_id = _session_id_from(payload, ctx)
        if session_id:
            input_data["sessionId"] = session_id

        output = call_bridge(input_data, project_root, config)

        if not output.get("ok"):
            error = output.get("error")
            if not isinstance(error, dict):
                error = output
            code = error.get("code", "")
            message = error.get("message", "bridge unavailable")
            if code == "NODE_UNAVAILABLE":
                result = _node_missing_result(hook_name, strict)
                if result is not None:
                    return result
                return _allow_result()
            if hook_name in _GUARD_HOOKS and strict:
                return _block_result(
                    "NeuroStrata bridge error (%s): %s" % (code or "UNKNOWN", message)
                )
            _warn_once("bridge_error:" + hook_name,
                       "NeuroStrata bridge error (%s): %s" % (code or "UNKNOWN", message))
            return _allow_result()

        result = output.get("result", {}) or {}
        decision = result.get("decision", "allow")
        message = result.get("message", "")

        if decision == "block":
            return _block_result(message or "blocked by NeuroStrata guard")
        if decision in (None, "allow", "continue", "pass"):
            return _allow_result()
        return _allow_result()

    return hook


def register(ctx, config=None):
    if ctx is None:
        logger.warning("NeuroStrata plugin: register(ctx) called with no ctx; skipping.")
        return

    if config is None:
        config = {}
    if not isinstance(config, dict):
        config = {"strictMode": bool(config)}

    node_state = ensure_node()
    if not node_state.get("ok"):
        logger.error("%s", node_state["message"])

    reg = _ctx_attr(ctx, "register_hook", "add_hook", "on", "hook")
    if reg is None:
        logger.warning(
            "NeuroStrata plugin: ctx exposes no register_hook/add_hook/on/hook "
            "method; no hooks registered."
        )
        return

    registered = []
    for hook_name in HOOK_NAMES:
        callback = _make_hook(hook_name, config)
        try:
            reg(hook_name, callback)
            registered.append(hook_name)
        except TypeError:
            try:
                reg(hook_name, lambda payload, _cb=callback: _cb(payload))
                registered.append(hook_name)
            except Exception as exc:
                _warn_once(
                    "register_fail:" + hook_name,
                    "NeuroStrata plugin: hook '%s' not registered (%s); "
                    "feature degraded." % (hook_name, exc),
                )
        except Exception as exc:
            _warn_once(
                "register_fail:" + hook_name,
                "NeuroStrata plugin: hook '%s' not registered (%s); "
                "feature degraded." % (hook_name, exc),
            )

    if registered:
        logger.info("NeuroStrata plugin registered hooks: %s", ", ".join(registered))
    else:
        logger.warning("NeuroStrata plugin: no hooks could be registered on ctx.")

