import io
import json
import os
import subprocess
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

    def test_call_bridge_leaves_a_session_start_time_to_wait_for_the_daemon(self):
        with patch.object(bridge_client, "ensure_node", return_value={"ok": True, "result": {"node_path": "node"}}):
            with patch("subprocess.Popen") as mock_popen, patch("pathlib.Path.exists", return_value=True):
                communicate = mock_popen.return_value.communicate
                communicate.return_value = ('{"ok": true, "result": {}}', "")
                payload = {"v": 1, "op": "session_start", "hook": "session_start", "payload": {}}
                bridge_client.call_bridge(payload, "/tmp/project")
                self.assertEqual(communicate.call_args.kwargs["timeout"], 8.0)

    def test_call_bridge_uses_a_whole_reply_of_a_bridge_that_ran_out_of_time(self):
        # The daemon already counts its rules as shown.
        reply = {"ok": True, "result": {"context": "the rules"}}
        for stdout, code in ((json.dumps(reply), None), ('{"ok": tr', "INVALID_JSON"), ("", "BRIDGE_TIMEOUT")):
            with patch.object(bridge_client, "ensure_node", return_value={"ok": True, "result": {"node_path": "node"}}):
                with patch("subprocess.Popen") as mock_popen, patch("pathlib.Path.exists", return_value=True):
                    process = mock_popen.return_value
                    process.communicate.side_effect = [
                        subprocess.TimeoutExpired("node", 3.0),
                        (stdout, ""),
                    ]
                    payload = {"v": 1, "op": "before_tool", "hook": "pre_llm_call", "payload": {}}
                    result = bridge_client.call_bridge(payload, "/tmp/project")
                    process.kill.assert_called_once()
            if code is None:
                self.assertEqual(result, reply)
            else:
                self.assertEqual(result["error"]["code"], code)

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
            "on_session_finalize",
            "post_compaction",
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
            "on_session_finalize",
            "post_compaction",
            "subagent_start",
            "subagent_stop",
        })


class TestShimStartText(unittest.TestCase):
    """Hermes ignores on_session_start's reply, so its text goes elsewhere."""

    def test_first_prompt_gets_the_session_start_text_once(self):
        hooks = {}
        ctx = MagicMock()
        ctx.register_hook = lambda name, callback: hooks.__setitem__(name, callback)
        nous_hermes_shim.register(ctx, config={})
        sent = []

        def bridge(payload, *_, **__):
            sent.append(payload)
            return {"ok": True, "result": {"context": payload["hook"] + " text"}}

        with patch.object(nous_hermes_shim, "call_bridge", side_effect=bridge):
            hooks["on_session_start"](session_id="s1")
            hooks["pre_llm_call"](session_id="s2")
            hooks["pre_llm_call"](session_id="s1")
            hooks["pre_llm_call"](session_id="s1")
        starts = [item["payload"].get("start_context") for item in sent]
        self.assertEqual(starts, [None, None, "session_start text", None])


class TestShimResume(unittest.TestCase):
    """Hermes calls no on_session_start when a session goes on."""

    def test_first_prompt_without_a_start_is_marked_as_resumed_once(self):
        hooks = {}
        ctx = MagicMock()
        ctx.register_hook = lambda name, callback: hooks.__setitem__(name, callback)
        nous_hermes_shim.register(ctx, config={})
        marks = []
        replies = [{"ok": False}] + [{"ok": True, "result": {}}] * 9

        def bridge(payload, *_, **__):
            marks.append(payload["payload"].get("resumed"))
            return replies.pop(0)

        with patch.object(nous_hermes_shim, "call_bridge", side_effect=bridge):
            for _ in range(3):
                hooks["pre_llm_call"](session_id="old")
            hooks["on_session_start"](session_id="new")
            hooks["pre_llm_call"](session_id="new")
            hooks["on_session_finalize"](session_id="old")
            hooks["pre_llm_call"](session_id="old")
            hooks["pre_llm_call"]()
        # The first call failed, so the second is marked too.
        self.assertEqual(marks, [True, True, None, None, None, None, True, None])


class TestShimProject(unittest.TestCase):
    """Hermes 1.1.2 runs all sessions in one program with a folder of its own."""

    def setUp(self):
        self.hooks = {}
        self.sent = []
        self.ctx = MagicMock()
        self.ctx.register_hook = lambda name, cb: self.hooks.__setitem__(name, cb)
        nous_hermes_shim.register(self.ctx, config={})

    @staticmethod
    def cwd_of(folder):
        return lambda: folder

    def run_hook(self, name, session, folder, **event):
        def bridge(payload, project_root, **_):
            self.sent.append((payload, project_root))
            return {"ok": True, "result": {"context": f"note of {session}"}}

        self.ctx.session_cwd = self.cwd_of(folder)
        with patch.object(nous_hermes_shim, "call_bridge", side_effect=bridge):
            self.hooks[name](session_id=session, **event)
        payload, root = self.sent[-1]
        self.assertEqual(payload["projectRoot"], root)
        return Path(root), payload["payload"]

    def test_two_sessions_in_two_projects_keep_apart(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            home = str(base / "home")
            for name in ("one", "two", "home"):
                (base / name / ".NeuroStrata").mkdir(parents=True)
                config = json.dumps({"namespace": f"ns-{name}"})
                (base / name / ".NeuroStrata" / "config.json").write_text(config)
            for hook in ("on_session_start", "pre_llm_call"):
                for name in ("one", "two"):
                    root, payload = self.run_hook(hook, name, str(base / name))
                    self.assertEqual(root, base / name)
                    self.assertEqual(payload["namespace"], f"ns-{name}")
                    if hook == "pre_llm_call":
                        self.assertEqual(payload["start_context"], f"note of {name}")
            for hook in ("pre_tool_call", "post_compaction", "on_session_finalize"):
                for name in ("one", "two"):
                    root, payload = self.run_hook(hook, name, home)
                    self.assertEqual(root, base / name, hook)
                    self.assertEqual(payload["namespace"], f"ns-{name}")

    def test_a_start_text_stays_in_its_project(self):
        with tempfile.TemporaryDirectory() as one, tempfile.TemporaryDirectory() as two:
            self.run_hook("on_session_start", "s", one)
            _, payload = self.run_hook("pre_llm_call", "s", two)
            self.assertNotIn("start_context", payload)
            # The other project's daemon session starts, and brings its own note.
            self.assertTrue(payload["resumed"])
            _, payload = self.run_hook("pre_llm_call", "s", two)
            self.assertNotIn("resumed", payload)

    def test_without_session_cwd_the_remembered_folder_counts(self):
        with tempfile.TemporaryDirectory() as tmp:
            project = Path(tmp).resolve()

            def fails():
                raise RuntimeError("no session")

            for broken in (fails, lambda: None, lambda: "", None):
                self.assertEqual(self.run_hook("pre_llm_call", "s", tmp)[0], project)
                with patch.object(self, "cwd_of", lambda _: broken):
                    root, _ = self.run_hook("pre_llm_call", "s", None)
                    self.assertEqual(root, project)
                    root, _ = self.run_hook("pre_llm_call", "new", None)
                    self.assertEqual(root, Path(os.getcwd()).resolve())

    def test_only_the_newest_sessions_are_remembered(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(
            nous_hermes_shim, "_MAX_SESSIONS", 3, create=True
        ):
            self.run_hook("on_session_start", "busy", tmp)
            for k in range(5):
                self.run_hook("on_session_start", f"s{k}", tmp)
                # Each prompt makes a session the newest.
                _, payload = self.run_hook("pre_llm_call", "busy", tmp)
                self.assertNotIn("resumed", payload)
            root, _ = self.run_hook("pre_tool_call", "s4", None)
            self.assertEqual(root, Path(tmp).resolve())
            root, _ = self.run_hook("pre_tool_call", "s0", None)
            self.assertEqual(root, Path(os.getcwd()).resolve())
            # A dropped one counts as resumed, and its folder is asked again.
            root, payload = self.run_hook("pre_llm_call", "s0", tmp)
            self.assertEqual((root, payload["resumed"]), (Path(tmp).resolve(), True))

    def test_an_event_names_the_folder_first_and_the_program_last(self):
        root, _ = self.run_hook("pre_llm_call", "s", "/other", cwd=os.getcwd())
        self.assertEqual(root, Path(os.getcwd()).resolve())
        root, _ = self.run_hook("pre_llm_call", "s", os.path.dirname(os.getcwd()))
        self.assertEqual(root, Path(os.getcwd()).resolve().parent)
        root, _ = self.run_hook("pre_llm_call", "t", None)
        self.assertEqual(root, Path(os.getcwd()).resolve())

    def test_no_namespace_comes_from_another_projects_copy_of_the_plugin(self):
        with tempfile.TemporaryDirectory() as tmp:
            plugin = Path(tmp) / "one" / ".hermes" / "plugins" / "neurostrata"
            plugin.mkdir(parents=True)
            (plugin / "neurostrata.json").write_text('{"namespace": "other"}')
            with patch.object(nous_hermes_shim, "__file__", str(plugin / "x.py")):
                self.assertIsNone(nous_hermes_shim._namespace(str(Path(tmp) / "two")))
                inside = str(Path(tmp) / "one" / "src")
                self.assertEqual(nous_hermes_shim._namespace(inside), "other")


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

    def test_a_denial_that_only_warns_is_passed_on_and_printed(self):
        nous_hermes_shim.register(self.fake_ctx, config={"strictMode": False})
        denied = {"decision": "allow", "warning": "No active task", "message": "No active task"}
        cases = [
            ({}, {"action": "allow"}),
            ({"modifiedArgs": {"a": 1}}, {"action": "modify", "args": {"a": 1}}),
        ]
        for more, expected in cases:
            reply = {"ok": True, "result": {**denied, **more}}
            err = io.StringIO()
            with patch.object(nous_hermes_shim, "call_bridge", return_value=reply):
                with redirect_stderr(err):
                    out = self.registered_hooks["pre_tool_call"](tool_name="write_file")
            shown = {"warning": "No active task", "message": "No active task"}
            self.assertEqual(out, {**expected, **shown})
            self.assertEqual(err.getvalue(), "[neurostrata] No active task\n")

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
    def test_guard_hook_defaults_to_strict_mode_and_blocks_on_guard_deny(self, mock_popen, mock_which):
        class PlainCtx:
            pass
        ctx = PlainCtx()
        registered = {}
        ctx.register_hook = lambda name, cb: registered.__setitem__(name, cb)
        with patch.object(bridge_client, "_probe_version", return_value=(22, 13, "22.13.0")):
            mock_proc = MagicMock()
            mock_proc.communicate.return_value = (
                '{"ok": true, "result": {"decision": "block", "message": "No active task claimed"}}',
                "",
            )
            mock_popen.return_value = mock_proc
            with patch("pathlib.Path.exists", return_value=True):
                nous_hermes_shim.register(ctx)
                hook = registered["pre_tool_call"]
                result = hook(payload={"tool": "write"})
                self.assertEqual(result.get("action"), "block")
                self.assertTrue(result.get("block"))
                self.assertIn("No active task claimed", result.get("reason", ""))

    @patch("shutil.which", return_value="/usr/bin/node")
    @patch("subprocess.Popen")
    def test_guard_hook_defaults_to_strict_mode_and_blocks_on_bridge_error(self, mock_popen, mock_which):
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
                self.assertEqual(result.get("action"), "block")
                self.assertIn("BRIDGE_TIMEOUT", result.get("reason", ""))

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
