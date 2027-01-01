import json
import io
import sys
import tempfile
import unittest
from contextlib import redirect_stderr
from unittest.mock import MagicMock, patch

from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import bridge_client
import __init__ as nous_hermes_shim


class TestNodeGuard(unittest.TestCase):
    def setUp(self):
        bridge_client._reset_node_cache()

    def tearDown(self):
        bridge_client._reset_node_cache()

    def test_missing_node_blocks_guard(self):
        err = bridge_client.node_unavailable_error("node not found")
        self.assertIn("Install Node.js", err["message"])

    def test_ensure_node_returns_ok_when_node_exists(self):
        with patch("shutil.which", return_value="/usr/bin/node"):
            with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")) as probe:
                result = bridge_client.ensure_node()
                self.assertTrue(result.get("ok"))
                self.assertEqual(result["result"]["version"], "22.13.0")
                result2 = bridge_client.ensure_node()
                self.assertTrue(result2.get("ok"))
                self.assertEqual(probe.call_count, 1)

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

    def test_ensure_node_invalidates_cache_on_path_change(self):
        with patch("shutil.which", side_effect=["/usr/bin/node", "/opt/homebrew/bin/node"]):
            with patch.object(bridge_client, "_probe_version", side_effect=[(22, 13, "22.13.0"), (22, 14, "22.14.0")]) as probe:
                r1 = bridge_client.ensure_node()
                r2 = bridge_client.ensure_node()
                self.assertEqual(r1["result"]["node_path"], "/usr/bin/node")
                self.assertEqual(r2["result"]["node_path"], "/opt/homebrew/bin/node")
                self.assertEqual(probe.call_count, 2)

    def test_ensure_node_missing_node_invalidates_cache(self):
        with patch("shutil.which", side_effect=["/usr/bin/node", None]):
            with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
                r1 = bridge_client.ensure_node()
                self.assertTrue(r1.get("ok"))
                r2 = bridge_client.ensure_node()
                self.assertFalse(r2.get("ok"))
                self.assertEqual(r2.get("code"), "NODE_UNAVAILABLE")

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
                self.assertEqual(payload["projectRoot"], str(Path("/tmp/project").resolve()))
                self.assertEqual(payload.get("sessionId"), "test-session-123")

    def test_call_bridge_guard_timeout_for_pre_tool_call(self):
        with patch("shutil.which", return_value="/usr/bin/node"):
            with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
                with patch("subprocess.Popen") as mock_popen:
                    mock_proc = MagicMock()
                    mock_proc.communicate.return_value = ('{"ok": true, "result": {"decision": "allow"}}', "")
                    mock_popen.return_value = mock_proc
                    with patch("pathlib.Path.exists", return_value=True):
                        bridge_client.call_bridge(
                            {"v": 1, "op": "before_tool", "hook": "pre_tool_call", "payload": {}},
                            "/tmp/project",
                        )
                    self.assertEqual(mock_proc.communicate.call_args.kwargs["timeout"], 5.0)

    def test_call_bridge_non_guard_timeout_for_on_tool_start_event_name(self):
        with patch("shutil.which", return_value="/usr/bin/node"):
            with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
                with patch("subprocess.Popen") as mock_popen:
                    mock_proc = MagicMock()
                    mock_proc.communicate.return_value = ('{"ok": true, "result": {"decision": "allow"}}', "")
                    mock_popen.return_value = mock_proc
                    with patch("pathlib.Path.exists", return_value=True):
                        bridge_client.call_bridge(
                            {"v": 1, "op": "before_tool", "hook": "something_else", "payload": {"hook_event_name": "on_tool_start"}},
                            "/tmp/project",
                        )
                    self.assertEqual(mock_proc.communicate.call_args.kwargs["timeout"], 3.0)

    def test_call_bridge_non_guard_timeout_for_subagent_start(self):
        with patch("shutil.which", return_value="/usr/bin/node"):
            with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
                with patch("subprocess.Popen") as mock_popen:
                    mock_proc = MagicMock()
                    mock_proc.communicate.return_value = ('{"ok": true, "result": {"decision": "allow"}}', "")
                    mock_popen.return_value = mock_proc
                    with patch("pathlib.Path.exists", return_value=True):
                        bridge_client.call_bridge(
                            {"v": 1, "op": "before_tool", "hook": "subagent_start", "payload": {"hook_event_name": "subagent_start"}},
                            "/tmp/project",
                        )
                    self.assertEqual(mock_proc.communicate.call_args.kwargs["timeout"], 3.0)

    def test_call_bridge_non_guard_timeout_for_post_tool_call(self):
        with patch("shutil.which", return_value="/usr/bin/node"):
            with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
                with patch("subprocess.Popen") as mock_popen:
                    mock_proc = MagicMock()
                    mock_proc.communicate.return_value = ('{"ok": true, "result": {"decision": "allow"}}', "")
                    mock_popen.return_value = mock_proc
                    with patch("pathlib.Path.exists", return_value=True):
                        bridge_client.call_bridge(
                            {"v": 1, "op": "after_tool", "hook": "post_tool_call", "payload": {"hook_event_name": "post_tool_call"}},
                            "/tmp/project",
                        )
                    self.assertEqual(mock_proc.communicate.call_args.kwargs["timeout"], 3.0)

    def test_call_bridge_invalidates_cache_on_spawn_file_not_found(self):
        with patch("shutil.which", return_value="/usr/bin/node"):
            with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
                with patch("subprocess.Popen", side_effect=FileNotFoundError("gone")):
                    with patch("pathlib.Path.exists", return_value=True):
                        result = bridge_client.call_bridge(
                            {"v": 1, "op": "before_tool", "hook": "pre_tool_call", "payload": {}},
                            "/tmp/project",
                        )
        self.assertFalse(result.get("ok"))
        self.assertEqual(result.get("code"), "NODE_UNAVAILABLE")
        self.assertIsNone(bridge_client._node_state_cache)
        self.assertIsNone(bridge_client._node_state_cache_path)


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
        bridge_client._reset_node_cache()
        self.fake_ctx = MagicMock()
        self.registered_hooks = {}

        def register_hook(name, callback):
            self.registered_hooks[name] = callback

        self.fake_ctx.register_hook = register_hook

    def tearDown(self):
        bridge_client._reset_node_cache()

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
        bridge_client._reset_node_cache()
        self.fake_ctx = MagicMock()
        self.registered_hooks = {}

        def register_hook(name, callback):
            self.registered_hooks[name] = callback

        self.fake_ctx.register_hook = register_hook

    def tearDown(self):
        bridge_client._reset_node_cache()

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



class TestShimModifyAction(unittest.TestCase):
    """Test pre_tool_call modify passthrough and block precedence."""

    def setUp(self):
        bridge_client._reset_node_cache()
        self.fake_ctx = MagicMock()
        self.registered_hooks = {}

        def register_hook(name, callback):
            self.registered_hooks[name] = callback

        self.fake_ctx.register_hook = register_hook

    def tearDown(self):
        bridge_client._reset_node_cache()

    @patch("shutil.which", return_value="/usr/bin/node")
    @patch("subprocess.Popen")
    def test_pre_tool_call_returns_modify_when_bridge_returns_modified_args(self, mock_popen, mock_which):
        with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
            mock_proc = MagicMock()
            mock_proc.communicate.return_value = (
                '{"ok": true, "result": {"decision": "allow", "modifiedArgs": {"command": "echo safe"}}}',
                "",
            )
            mock_popen.return_value = mock_proc
            with patch("pathlib.Path.exists", return_value=True):
                nous_hermes_shim.register(self.fake_ctx, config={"strictMode": True})
                hook = self.registered_hooks["pre_tool_call"]
                result = hook(payload={"tool": "bash", "args": {"command": "echo hi"}})
                self.assertEqual(result.get("action"), "modify")
                self.assertEqual(result.get("args"), {"command": "echo safe"})
                self.assertNotIn("modifiedArgs", result)

    @patch("shutil.which", return_value="/usr/bin/node")
    @patch("subprocess.Popen")
    def test_pre_tool_call_blocks_even_when_modified_args_present(self, mock_popen, mock_which):
        with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
            mock_proc = MagicMock()
            mock_proc.communicate.return_value = (
                '{"ok": true, "result": {"decision": "block", "message": "nope", "modifiedArgs": {"command": "echo safe"}}}',
                "",
            )
            mock_popen.return_value = mock_proc
            with patch("pathlib.Path.exists", return_value=True):
                nous_hermes_shim.register(self.fake_ctx, config={"strictMode": True})
                hook = self.registered_hooks["pre_tool_call"]
                result = hook(payload={"tool": "bash"})
                self.assertEqual(result.get("action"), "block")
                self.assertEqual(result.get("reason"), "nope")
class TestShimNamespaceAndWarningForwarding(unittest.TestCase):
    def setUp(self):
        bridge_client._reset_node_cache()
        self.fake_ctx = MagicMock()
        self.registered_hooks = {}

        def register_hook(name, callback):
            self.registered_hooks[name] = callback

        self.fake_ctx.register_hook = register_hook

    def tearDown(self):
        bridge_client._reset_node_cache()

    def test_namespace_falls_back_to_neurostrata_config(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / ".NeuroStrata").mkdir(parents=True)
            (root / ".NeuroStrata" / "config.json").write_text('{"namespace": "NsFromConfig"}', encoding="utf-8")
            self.assertEqual(nous_hermes_shim._namespace(str(root)), "NsFromConfig")

    def test_namespace_falls_back_to_plugin_local_config(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            with tempfile.TemporaryDirectory() as plugin_td:
                local = Path(plugin_td) / "neurostrata.json"
                local.write_text('{"namespace": "NsLocal"}', encoding="utf-8")
                with patch.object(nous_hermes_shim, "__file__", str(Path(plugin_td) / "__init__.py")):
                    self.assertEqual(nous_hermes_shim._namespace(str(root)), "NsLocal")

    def test_namespace_ignores_non_dict_json(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / ".NeuroStrata").mkdir(parents=True)
            (root / ".NeuroStrata" / "config.json").write_text('["not", "a", "dict"]', encoding="utf-8")
            with tempfile.TemporaryDirectory() as plugin_td:
                with patch.object(nous_hermes_shim, "__file__", str(Path(plugin_td) / "__init__.py")):
                    self.assertIsNone(nous_hermes_shim._namespace(str(root)))

    def test_namespace_prefers_hermes_plugin_config(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            hermes_cfg = root / ".hermes" / "plugins" / "neurostrata"
            hermes_cfg.mkdir(parents=True)
            (hermes_cfg / "neurostrata.json").write_text('{"namespace": "NsHermes"}', encoding="utf-8")
            (root / ".NeuroStrata").mkdir(parents=True)
            (root / ".NeuroStrata" / "config.json").write_text('{"namespace": "NsFromConfig"}', encoding="utf-8")
            self.assertEqual(nous_hermes_shim._namespace(str(root)), "NsHermes")

    @patch("shutil.which", return_value="/usr/bin/node")
    @patch("subprocess.Popen")
    def test_non_strict_bridge_error_forwards_warning_and_stderr(self, mock_popen, mock_which):
        with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
            mock_proc = MagicMock()
            mock_proc.communicate.return_value = (
                '{"ok": false, "error": {"code": "BRIDGE_TIMEOUT", "message": "timed out"}}',
                "",
            )
            mock_popen.return_value = mock_proc
            with patch("pathlib.Path.exists", return_value=True):
                nous_hermes_shim.register(self.fake_ctx, config={"strictMode": False})
                hook = self.registered_hooks["pre_tool_call"]
                buf = io.StringIO()
                with redirect_stderr(buf):
                    result = hook(payload={"tool": "write"})
                self.assertEqual(result.get("action"), "allow")
                self.assertIn("warning", result)
                self.assertIn("message", result)
                self.assertIn("BRIDGE_TIMEOUT", result["warning"])
                self.assertIn("[neurostrata]", buf.getvalue())
                self.assertIn("BRIDGE_TIMEOUT", buf.getvalue())

    @patch("shutil.which", return_value="/usr/bin/node")
    @patch("subprocess.Popen")
    def test_non_strict_block_decision_forwards_warning_and_stderr(self, mock_popen, mock_which):
        with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
            mock_proc = MagicMock()
            mock_proc.communicate.return_value = (
                '{"ok": true, "result": {"decision": "block", "message": "Guard says no"}}',
                "",
            )
            mock_popen.return_value = mock_proc
            with patch("pathlib.Path.exists", return_value=True):
                nous_hermes_shim.register(self.fake_ctx, config={"strictMode": False})
                hook = self.registered_hooks["pre_tool_call"]
                buf = io.StringIO()
                with redirect_stderr(buf):
                    result = hook(payload={"tool": "write"})
                self.assertEqual(result.get("action"), "allow")
                self.assertEqual(result.get("warning"), "Guard says no")
                self.assertEqual(result.get("message"), "Guard says no")
                self.assertIn("Guard says no", buf.getvalue())

    @patch("shutil.which", return_value="/usr/bin/node")
    @patch("subprocess.Popen")
    def test_guard_hook_defaults_to_advisory_mode(self, mock_popen, mock_which):
        class PlainCtx:
            pass
        ctx = PlainCtx()
        registered = {}
        ctx.register_hook = lambda name, cb: registered.__setitem__(name, cb)
        with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
            mock_proc = MagicMock()
            mock_proc.communicate.return_value = (
                '{"ok": true, "result": {"decision": "allow", "warning": "No active task claimed", "message": "No active task claimed"}}',
                "",
            )
            mock_popen.return_value = mock_proc
            with patch("pathlib.Path.exists", return_value=True):
                nous_hermes_shim.register(ctx)
                hook = registered["pre_tool_call"]
                buf = io.StringIO()
                with patch("sys.stderr", buf):
                    result = hook(payload={"tool": "write"})
                self.assertEqual(result.get("action"), "allow")
                self.assertIn("No active task claimed", result.get("warning", ""))
                self.assertIn("No active task claimed", buf.getvalue())
                sent = json.loads(mock_proc.communicate.call_args.kwargs.get("input") or mock_proc.communicate.call_args.args[0])
                self.assertIs(sent["config"]["strictMode"], False)

    @patch("shutil.which", return_value="/usr/bin/node")
    @patch("subprocess.Popen")
    def test_guard_hook_default_does_not_block_on_bridge_error(self, mock_popen, mock_which):
        class PlainCtx:
            pass
        ctx = PlainCtx()
        registered = {}
        ctx.register_hook = lambda name, cb: registered.__setitem__(name, cb)
        with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
            mock_proc = MagicMock()
            mock_proc.communicate.return_value = (
                '{"ok": false, "error": {"code": "BRIDGE_TIMEOUT", "message": "timed out"}}',
                "",
            )
            mock_popen.return_value = mock_proc
            with patch("pathlib.Path.exists", return_value=True):
                nous_hermes_shim.register(ctx)
                hook = registered["pre_tool_call"]
                result = hook(payload={"tool": "write"})
                self.assertEqual(result.get("action"), "allow")
                self.assertIn("BRIDGE_TIMEOUT", result.get("warning", ""))

    def test_strict_mode_read_failure_is_off_and_said(self):
        class Ctx:
            def get_config(self, key, default=None):
                raise RuntimeError("config store down")
        buf = io.StringIO()
        with patch("sys.stderr", buf):
            strict = nous_hermes_shim._config_strict_mode(Ctx(), None)
        self.assertIs(strict, False)
        self.assertIn("could not read strictMode", buf.getvalue())
        self.assertIn("config store down", buf.getvalue())
        self.assertIn("strict mode is off", buf.getvalue())

    def test_strict_mode_read_failure_keeps_an_explicit_context_value(self):
        class Ctx:
            config = {"strictMode": True}

            def get_config(self, key, default=None):
                raise RuntimeError("config store down")
        buf = io.StringIO()
        with patch("sys.stderr", buf):
            strict = nous_hermes_shim._config_strict_mode(Ctx(), None)
        self.assertIs(strict, True)
        self.assertIn("could not read strictMode", buf.getvalue())
        self.assertIn("strict mode is on", buf.getvalue())

    def test_register_hook_failure_logs_to_stderr(self):
        bad_ctx = MagicMock()

        def failing_register(name, callback):
            if name == "pre_tool_call":
                raise RuntimeError("hook registration boom")

        bad_ctx.register_hook = failing_register
        buf = io.StringIO()
        with redirect_stderr(buf):
            nous_hermes_shim.register(bad_ctx)
        self.assertIn("pre_tool_call", buf.getvalue())
        self.assertIn("hook registration boom", buf.getvalue())


if __name__ == "__main__":
    unittest.main()
