import sys

import unittest
from unittest.mock import MagicMock, patch

from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import bridge_client
import __init__ as nous_hermes_shim


class TestNodeGuard(unittest.TestCase):
    def test_missing_node_blocks_guard(self):
        err = bridge_client.node_unavailable_error("node not found")
        self.assertIn("Install Node.js", err["message"])

    def test_ensure_node_returns_ok_when_node_exists(self):
        with patch("shutil.which", return_value="/usr/bin/node"):
            with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
                result = bridge_client.ensure_node()
                self.assertTrue(result.get("ok"))
                self.assertEqual(result["result"]["version"], "22.13.0")

    def test_ensure_node_fails_on_old_version(self):
        with patch("shutil.which", return_value="/usr/bin/node"):
            with patch.object(bridge_client, "_probe_version", return_value=(20, 0, "20.0.0")):
                result = bridge_client.ensure_node()
                self.assertFalse(result.get("ok"))
                self.assertEqual(result.get("code"), "NODE_UNAVAILABLE")
                self.assertIn("too old", result.get("message", ""))

    def test_ensure_node_fails_on_missing(self):
        with patch("shutil.which", return_value=None):
            result = bridge_client.ensure_node()
            self.assertFalse(result.get("ok"))
            self.assertEqual(result.get("code"), "NODE_UNAVAILABLE")
            self.assertIn("Install Node.js", result.get("message", ""))

    def test_call_bridge_includes_project_root_and_session_id(self):
        with patch("shutil.which", return_value="/usr/bin/node"):
            with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
                with patch("subprocess.Popen") as mock_popen:
                    mock_proc = MagicMock()
                    mock_proc.communicate.return_value = (
                        '{"ok": true, "result": {"decision": "allow"}}',
                        "",
                    )
                    mock_popen.return_value = mock_proc

                    with patch("pathlib.Path.exists", return_value=True):
                        bridge_client.call_bridge(
                            {"v": 1, "op": "before_tool", "hook": "pre_tool_call", "payload": {"sessionId": "test-session-123"}},
                            "/tmp/project",
                            config={"strictMode": True, "sessionId": "test-session-123"},
                        )

                input_json = mock_proc.communicate.call_args[1]["input"]
                import json
                payload = json.loads(input_json)
                self.assertEqual(payload["projectRoot"], "/tmp/project")
                self.assertEqual(payload.get("sessionId"), "test-session-123")


class TestShimHookRegistration(unittest.TestCase):
    """Test register(ctx) hook wiring with a fake ctx."""

    def setUp(self):
        self.fake_ctx = MagicMock()
        self.registered_hooks = {}

        def register_hook(name, callback):
            self.registered_hooks[name] = callback

        self.fake_ctx.register_hook = register_hook

    def test_register_hooks_all_available(self):
        """All expected hook names should be registered on a compatible ctx."""
        nous_hermes_shim.register(self.fake_ctx, config={"strictMode": True})
        expected = {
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
        }
        self.assertEqual(set(self.registered_hooks.keys()), expected)

    def test_register_fails_gracefully_on_missing_register_method(self):
        """register() should log a warning and not crash when ctx has no hook method."""
        bad_ctx = MagicMock()
        del bad_ctx.register_hook
        del bad_ctx.add_hook
        del bad_ctx.on
        del bad_ctx.hook
        nous_hermes_shim.register(bad_ctx, config={"strictMode": True})
        self.assertEqual(len(bad_ctx.method_calls), 0)

    def test_register_with_add_hook_alias(self):
        """register() should work with add_hook alias."""
        class PlainCtx:
            pass
        ctx = PlainCtx()
        registered = {}

        def add_hook(name, callback):
            registered[name] = callback

        ctx.add_hook = add_hook
        ctx.register_hook = None
        nous_hermes_shim.register(ctx, config={"strictMode": True})
        self.assertEqual(set(registered.keys()), {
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
        })


class TestShimNodeMissingBehavior(unittest.TestCase):
    """Test fail-closed for guard hooks and fail-soft for non-guard hooks."""

    def setUp(self):
        self.fake_ctx = MagicMock()
        self.registered_hooks = {}

        def register_hook(name, callback):
            self.registered_hooks[name] = callback

        self.fake_ctx.register_hook = register_hook

    @patch("shutil.which", return_value=None)
    def test_guard_hook_blocks_when_strict_and_node_missing(self, mock_which):
        """pre_tool_call (guard hook) should return block with actionable message in strict mode."""
        nous_hermes_shim.register(self.fake_ctx, config={"strictMode": True})
        hook = self.registered_hooks["pre_tool_call"]
        result = hook(payload={"tool": "write"})
        self.assertEqual(result.get("action"), "block")
        self.assertIn("Install Node.js", result.get("reason", ""))
        self.assertTrue(result.get("block"))

    @patch("shutil.which", return_value=None)
    def test_non_guard_hook_allows_when_node_missing(self, mock_which):
        """post_tool_call (non-guard hook) should fail-soft with one-time warning and allow."""
        nous_hermes_shim.register(self.fake_ctx, config={"strictMode": True})
        hook = self.registered_hooks["post_tool_call"]
        result = hook(payload={})
        self.assertEqual(result.get("action"), "allow")
        self.assertNotIn("block", result)

    @patch("shutil.which", return_value=None)
    def test_guard_hook_allows_when_not_strict(self, mock_which):
        """pre_tool_call in non-strict mode should fail-soft and allow."""
        nous_hermes_shim.register(self.fake_ctx, config={"strictMode": False})
        hook = self.registered_hooks["pre_tool_call"]
        result = hook(payload={"tool": "write"})
        self.assertEqual(result.get("action"), "allow")

    @patch("shutil.which", return_value=None)
    def test_subagent_start_is_non_guard(self, mock_which):
        """subagent_start maps to before_tool -> non-guard path -> fail-soft allow."""
        nous_hermes_shim.register(self.fake_ctx, config={"strictMode": True})
        hook = self.registered_hooks["subagent_start"]
        result = hook(payload={})
        self.assertEqual(result.get("action"), "allow")

    @patch("shutil.which", return_value=None)
    def test_on_session_start_is_non_guard(self, mock_which):
        """on_session_start is non-guard; should fail-soft and allow."""
        nous_hermes_shim.register(self.fake_ctx, config={"strictMode": True})
        hook = self.registered_hooks["on_session_start"]
        result = hook(payload={})
        self.assertEqual(result.get("action"), "allow")


class TestShimBridgeErrorBehavior(unittest.TestCase):
    """Test behavior when bridge returns error (not node-missing)."""

    def setUp(self):
        self.fake_ctx = MagicMock()
        self.registered_hooks = {}

        def register_hook(name, callback):
            self.registered_hooks[name] = callback

        self.fake_ctx.register_hook = register_hook

    @patch("shutil.which", return_value="/usr/bin/node")
    @patch("subprocess.Popen")
    def test_guard_hook_blocks_on_bridge_error_when_strict(self, mock_popen, mock_which):
        """pre_tool_call should block when bridge returns error in strict mode."""
        with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
            mock_proc = MagicMock()
            mock_proc.communicate.return_value = (
                '{"ok": false, "error": {"code": "BRIDGE_NOT_BUILT", "message": "bridge not found"}}',
                "",
            )
            mock_popen.return_value = mock_proc

            with patch("pathlib.Path.exists", return_value=False):
                nous_hermes_shim.register(self.fake_ctx, config={"strictMode": True})
                hook = self.registered_hooks["pre_tool_call"]
                result = hook(payload={"tool": "write"})
                self.assertEqual(result.get("action"), "block")
                self.assertIn("bridge error", result.get("reason", "").lower())

    @patch("shutil.which", return_value="/usr/bin/node")
    @patch("subprocess.Popen")
    def test_non_guard_hook_allows_on_bridge_error(self, mock_popen, mock_which):
        """post_tool_call should allow (fail-soft) when bridge returns error."""
        with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
            mock_proc = MagicMock()
            mock_proc.communicate.return_value = (
                '{"ok": false, "error": {"code": "BRIDGE_TIMEOUT", "message": "timed out"}}',
                "",
            )
            mock_popen.return_value = mock_proc

            with patch("pathlib.Path.exists", return_value=True):
                nous_hermes_shim.register(self.fake_ctx, config={"strictMode": True})
                hook = self.registered_hooks["post_tool_call"]
                result = hook(payload={})
                self.assertEqual(result.get("action"), "allow")


if __name__ == "__main__":
    unittest.main()

