# SPDX-License-Identifier: BSD-3-Clause
# Shared from DeckyKit (shared/tests/test_dk_rpc.py): change it there, then `kit sync`.
import asyncio
import inspect
import json
import logging
import unittest

import _harness  # noqa: F401
import dk_rpc

# Its own logger: a plugin may filter decky.logger (Ayaneo3Companion strips tracebacks of paths), which is not
# what these tests are about.
LOG = logging.getLogger("dk_rpc-test")
LOG.addHandler(logging.NullHandler())
LOG.propagate = False


class RpcTest(unittest.TestCase):
    def test_answers_follow_the_contract(self):
        self.assertEqual(dk_rpc.ok(), {"ok": True})
        self.assertEqual(dk_rpc.ok({"a": 1}), {"ok": True, "state": {"a": 1}})
        self.assertEqual(dk_rpc.fail("No.", {"a": 1}), {"ok": False, "error": "No.", "state": {"a": 1}})

    def test_an_unexpected_exception_is_logged_and_never_reaches_the_panel(self):
        rpc = dk_rpc.boundary(LOG)

        class Plugin:
            @rpc
            async def broken(self, value):
                raise KeyError(value)

        with self.assertLogs(LOG, "ERROR") as logs:
            result = asyncio.run(Plugin().broken("x"))
        self.assertFalse(result["ok"])
        self.assertIn("KeyError", result["error"])
        self.assertNotIn("Traceback", result["error"])
        self.assertIn("Traceback", logs.output[0], "the log keeps the traceback")

    def test_the_panel_never_sees_a_path(self):
        rpc = dk_rpc.boundary(LOG)

        class Plugin:
            @rpc
            async def save(self):
                raise PermissionError(13, "Permission denied", "/home/alice/.config/x.json")

        with self.assertLogs(LOG, "ERROR") as logs:
            result = asyncio.run(Plugin().save())
        self.assertNotIn("alice", result["error"])
        self.assertIn("PermissionError", result["error"])
        self.assertIn("alice", logs.output[0], "the log keeps the details")

    def test_a_plugin_that_never_gets_ready_answers_instead_of_hanging(self):
        async def scenario():
            rpc = dk_rpc.boundary(LOG, asyncio.Event(), wait=0.05)

            class Plugin:
                @rpc
                async def get(self):
                    return dk_rpc.ok("state")

            return await Plugin().get()

        with self.assertLogs(LOG, "ERROR"):
            result = asyncio.run(scenario())
        self.assertFalse(result["ok"])
        self.assertIn("starting", result["error"])

    def test_a_shown_refusal_reaches_the_panel_as_it_is_without_a_traceback(self):
        rpc = dk_rpc.boundary(LOG, shown=(RuntimeError,))

        class Plugin:
            @rpc
            async def write(self, kind):
                raise RuntimeError("This device is not an AYANEO 3") if kind == "refusal" else KeyError("k")

        with self.assertLogs(LOG, "WARNING") as logs:
            result = asyncio.run(Plugin().write("refusal"))
        self.assertEqual(result, {"ok": False, "error": "This device is not an AYANEO 3"})
        self.assertEqual(len(logs.records), 1)
        self.assertEqual(logs.records[0].levelname, "WARNING")
        self.assertIsNone(logs.records[0].exc_info, "a refusal is not a bug: no traceback")
        with self.assertLogs(LOG, "ERROR"):
            self.assertIn("Unexpected error (KeyError)", asyncio.run(Plugin().write("bug"))["error"])

    def test_only_the_plugins_own_subclasses_of_a_shown_type_are_refusals(self):
        class Busy(RuntimeError):  # the plugin's own refusal
            pass

        rpc = dk_rpc.boundary(LOG, shown=(RuntimeError, ValueError))

        class Plugin:
            @rpc
            async def call(self, error):
                raise error

        with self.assertLogs(LOG, "WARNING"):
            self.assertEqual(asyncio.run(Plugin().call(Busy("Sound is playing"))),
                             {"ok": False, "error": "Sound is playing"})
        for bug in (json.JSONDecodeError("Expecting value", "x", 0), NotImplementedError("todo"),
                    UnicodeDecodeError("utf-8", b"\xff", 0, 1, "invalid start byte")):
            with self.subTest(bug=type(bug).__name__), self.assertLogs(LOG, "ERROR"):
                result = asyncio.run(Plugin().call(bug))
            self.assertEqual(result["error"],
                             f"Unexpected error ({type(bug).__name__}). Details are in the Decky log.")

    def test_a_method_that_keeps_failing_the_same_way_logs_once_until_it_succeeds(self):
        rpc = dk_rpc.boundary(LOG, shown=(RuntimeError,))
        answers = []

        class Plugin:
            @rpc
            async def get_state(self):
                answer = answers.pop(0)
                if isinstance(answer, Exception):
                    raise answer
                return dk_rpc.ok(answer)

        async def polls():
            return [await Plugin().get_state() for _ in range(len(answers))]

        answers[:] = [KeyError("a"), KeyError("a"), KeyError("a"), RuntimeError("busy"), RuntimeError("busy"),
                      "fine", KeyError("a")]
        with self.assertLogs(LOG, "WARNING") as logs:
            results = asyncio.run(polls())
        self.assertEqual([r["ok"] for r in results], [False] * 5 + [True, False])
        self.assertEqual([r.levelname for r in logs.records], ["ERROR", "WARNING", "ERROR"],
                         "each change of failure once; after a success the same failure is news again")
        self.assertIsNotNone(logs.records[0].exc_info, "an unexpected error keeps its traceback")

    def test_a_returned_fail_is_logged_as_a_refusal_once_until_it_succeeds(self):
        rpc = dk_rpc.boundary(LOG, log_fails=True)
        answers = [dk_rpc.fail("Busy.", {"a": 1}), dk_rpc.fail("Busy."), dk_rpc.ok(), dk_rpc.fail("Busy.")]

        class Plugin:
            @rpc
            async def set(self):
                return answers.pop(0)

        async def calls():
            return [await Plugin().set() for _ in range(len(answers))]

        with self.assertLogs(LOG, "WARNING") as logs:
            results = asyncio.run(calls())
        self.assertEqual(results[0], {"ok": False, "error": "Busy.", "state": {"a": 1}}, "the answer as it was")
        self.assertEqual([(r.levelname, r.getMessage()) for r in logs.records], [("WARNING", "set refused: Busy.")] * 2)
        self.assertIsNone(logs.records[0].exc_info)

        @dk_rpc.boundary(LOG)
        async def quiet(self):
            return dk_rpc.fail("Busy.")
        with self.assertNoLogs(LOG):  # by default the plugin logs its own refusals, as before
            self.assertFalse(asyncio.run(quiet(None))["ok"])

    def test_a_shown_refusal_carries_the_state_as_it_is(self):
        current = {"level": 3}

        async def read_async(plugin):
            return {**current, "plugin": type(plugin).__name__}

        def broken(plugin):
            raise KeyError("state")

        for reader, expected in ((lambda plugin: dict(current), {"level": 3}),
                                 (read_async, {"level": 3, "plugin": "Plugin"}), (broken, None)):
            rpc = dk_rpc.boundary(LOG, shown=(RuntimeError,), state=reader)

            class Plugin:
                @rpc
                async def set(self, kind):
                    raise RuntimeError("Out of range.") if kind == "refusal" else KeyError("k")

            with self.subTest(expected=expected), self.assertLogs(LOG, "WARNING") as logs:
                self.assertEqual(asyncio.run(Plugin().set("refusal")), dk_rpc.fail("Out of range.", expected))
                self.assertNotIn("state", asyncio.run(Plugin().set("bug")), "only refusals carry it, not bugs")
            if expected is None:
                self.assertIn("could not be read", logs.output[1], "a failing state is logged, not raised")

    def test_a_private_boundary_logs_no_message_cause_or_argument(self):
        def broken_state(plugin):
            raise KeyError("secret-state")

        def broken_extra(error):
            raise KeyError("secret-extra")

        rpc = dk_rpc.boundary(LOG, shown=(RuntimeError,), state=broken_state, extra=broken_extra, private=True)

        class Plugin:
            @rpc
            async def callback(self, url):
                if url == "refusal":
                    raise RuntimeError("Sign-in was cancelled.")
                try:
                    raise ValueError("secret-context")
                except ValueError:
                    raise KeyError("secret-message") from OSError("secret-cause")

        with self.assertLogs(LOG, "ERROR") as logs:
            result = asyncio.run(Plugin().callback("https://x/?code=secret-argument"))
        self.assertEqual(result["error"], "Unexpected error (KeyError). Details are in the Decky log.")
        self.assertNotIn("secret", "\n".join(logs.output))
        self.assertIn("callback failed (KeyError", logs.output[0])
        self.assertIn("in callback", logs.output[0], "the frames stay: where it failed is not private")
        self.assertIsNone(logs.records[0].exc_info)
        with self.assertLogs(LOG, "WARNING") as logs:
            self.assertEqual(asyncio.run(Plugin().callback("refusal")),
                             {"ok": False, "error": "Sign-in was cancelled."})
        self.assertEqual([r.levelname for r in logs.records], ["WARNING", "ERROR", "ERROR"])
        self.assertNotIn("secret", "\n".join(logs.output), "failing readers are private too")
        self.assertTrue(all(r.exc_info is None for r in logs.records))

    def test_a_refusal_carries_the_fields_of_extra_but_never_replaces_the_contract(self):
        class SpotifyError(Exception):  # SpotiDeck backend/spotify.py
            def __init__(self, message, code="spotify_error", retry_after=0):
                super().__init__(message)
                self.code, self.retry_after = code, retry_after

        rpc = dk_rpc.boundary(LOG, shown=(SpotifyError, RuntimeError), state=lambda _: {"a": 1},
                              extra=lambda e: {"code": e.code, "retry_after": e.retry_after,
                                               "ok": True, "error": "x", "state": "y"})

        class Plugin:
            @rpc
            async def snapshot(self, error):
                raise error

        with self.assertLogs(LOG, "WARNING") as logs:
            self.assertEqual(asyncio.run(Plugin().snapshot(SpotifyError("Too many requests.", "rate_limit", 30))),
                             {"ok": False, "error": "Too many requests.", "state": {"a": 1},
                              "code": "rate_limit", "retry_after": 30})
            self.assertEqual(asyncio.run(Plugin().snapshot(RuntimeError("Busy."))),
                             {"ok": False, "error": "Busy.", "state": {"a": 1}}, "a failing extra: no fields")
            self.assertNotIn("code", asyncio.run(Plugin().snapshot(KeyError("k"))), "only refusals carry them")
        self.assertIn("fields for a refusal could not be read", logs.output[2])
        self.assertIsNotNone(logs.records[2].exc_info, "not private: the traceback stays")

    def test_the_method_keeps_its_name_and_signature(self):
        rpc = dk_rpc.boundary(LOG)

        class Plugin:
            @rpc
            async def set_value(self, value: int, game: str = "") -> dict:
                return dk_rpc.ok()

        self.assertEqual(Plugin.set_value.__name__, "set_value")
        self.assertEqual(list(inspect.signature(Plugin.set_value).parameters), ["self", "value", "game"])
        self.assertTrue(inspect.iscoroutinefunction(Plugin.set_value))

    def test_cancellation_is_not_swallowed(self):
        rpc = dk_rpc.boundary(LOG)

        class Plugin:
            @rpc
            async def cancelled(self):
                raise asyncio.CancelledError

        with self.assertRaises(asyncio.CancelledError):
            asyncio.run(Plugin().cancelled())

    def test_calls_wait_until_the_plugin_is_ready(self):
        async def scenario():
            ready = asyncio.Event()
            rpc = dk_rpc.boundary(LOG, ready)

            class Plugin:
                @rpc
                async def get(self):
                    return dk_rpc.ok("state")

            call = asyncio.ensure_future(Plugin().get())
            await asyncio.sleep(0)
            self.assertFalse(call.done())
            ready.set()
            return await call

        self.assertEqual(asyncio.run(scenario()), {"ok": True, "state": "state"})


class ListenerAtEofTest(unittest.TestCase):
    class Socket:  # Decky 3.3.1 UnixSocket: _read_single_line and _listen_for_method_call, the spin bounded
        active = True

        async def _read_single_line(self, reader):
            try:
                return (await reader.readuntil()).decode()
            except asyncio.IncompleteReadError as err:
                return err.partial.decode()

        async def listen(self, reader, handled):
            for _ in range(10000):
                handled.append(await self._read_single_line(reader))
            return "spun"

    @staticmethod
    def decky(sandboxed):
        async def emit(event, *args):  # SandboxedPlugin.initialize's emit closes over the plugin
            await sandboxed._socket.write(event)
        logger = logging.getLogger("dk_rpc-test-listener")
        logger.propagate = False
        return type("decky", (), {"emit": staticmethod(emit), "logger": logger})

    def run_stop(self, socket):
        async def scenario():
            reader, handled = asyncio.StreamReader(), []
            reader.feed_data(b'{"id": 1}\n')
            reader.feed_eof()  # the loader closed the socket before the SIGTERM handler ran
            listener = asyncio.ensure_future(socket.listen(reader, handled))
            shutdown = asyncio.ensure_future(asyncio.sleep(0, "unloaded"))  # needs the loop to run again
            await asyncio.wait([listener, shutdown])
            return listener, shutdown, handled
        return asyncio.run(scenario())

    def test_without_the_patch_the_listener_spins_before_shutdown_runs(self):
        listener, shutdown, handled = self.run_stop(self.Socket())
        self.assertEqual(listener.result(), "spun")
        self.assertEqual(len(handled), 10000)

    def test_the_listener_ends_at_eof_so_shutdown_runs(self):
        socket = self.Socket()
        self.assertTrue(dk_rpc.end_listener_at_eof(self.decky(type("Sandboxed", (), {"_socket": socket}))))
        listener, shutdown, handled = self.run_stop(socket)
        self.assertTrue(listener.cancelled())
        self.assertEqual(handled, ['{"id": 1}\n'])
        self.assertEqual(shutdown.result(), "unloaded")

    def test_changed_decky_internals_are_reported(self):
        decky = self.decky(type("Sandboxed", (), {"_socket": None}))
        with self.assertLogs(decky.logger, "WARNING"):
            self.assertFalse(dk_rpc.end_listener_at_eof(decky))


if __name__ == "__main__":
    unittest.main()
