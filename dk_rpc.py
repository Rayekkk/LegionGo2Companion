# SPDX-License-Identifier: BSD-3-Clause
# Shared from DeckyKit (shared/backend/dk_rpc.py): change it there, then `kit sync`.

"""The RPC contract (DeckyKit D2): every method the panel calls returns {"ok": bool, "error"?: str, "state"?: ...}
and no exception ever reaches the frontend.

    _ready = asyncio.Event()
    rpc = dk_rpc.boundary(decky.logger, _ready)

    class Plugin:
        async def _main(self):
            try: ...
            finally: _ready.set()   # also after a failure: calls then answer instead of waiting

        @rpc
        async def get_state(self): return dk_rpc.ok(state)

Sources: FSR4Injector/DeckyReshade main.py (every RPC waits for _ready), DeckyEQ deckyeq/storage.py (errors shown
to users name no path), DeckyLS (first version of the contract), Ayaneo3Companion quality_runtime.py (refusals
raised as exceptions whose text is for the user; a polled call that keeps failing logs once, not every few
seconds), SpotiDeck main.py (dispatch: a private log that omits what an error says; a refusal's code and
retry_after reach the panel, which pauses polling on a rate limit); the other plugins had three different error
shapes, which D2 replaces.
Guarantees: a decorated method runs only after `ready` is set, and answers fail() instead of hanging when it is not
set within `wait` seconds; an unexpected exception is logged with its traceback and becomes fail() with a short
message that carries only the exception's type (str(e) may hold a path, and so the user's name); an exception of
a `shown` type (the plugin's own refusals, written for users: e.g. RuntimeError("This device is not an AYANEO 3"))
or of the plugin's own subclass of one becomes fail(str(e)) and one warning line without a traceback, while
Python's own subclasses (JSONDecodeError, UnicodeDecodeError, NotImplementedError...) stay unexpected errors; with
`state` (a function of the plugin object, plain or async) a refusal carries the state as it is, so the panel shows
it beside the reason (a failing `state` is logged and the refusal answered without one); with log_fails=True a
fail() the method returns itself is logged as a refusal too (one warning line), so a plugin needs no local helper
that logs and answers (off by default: plugins that log their own refusals would log them twice); a method that keeps failing the same way logs it
once until it succeeds again (the panel polls); fail() and ok() build the only two shapes; asyncio.CancelledError is not swallowed (Decky's unload must still cancel); the method
keeps its name and signature for Decky's dispatch and for DeckyKit's overview.
With private=True (a plugin whose errors may hold tokens or callbacks) an unexpected exception, or a failing
`state`/`extra` reader, is logged with the method name, the exception's type and its frames only (file, line,
function; no source line): never its message, the messages of its __cause__/__context__ or the call's arguments
(a refusal still logs its text, which is written for users). With `extra` (a function of the refusal exception) a
refusal carries the fields it returns beside the error, e.g. extra=lambda e: {"retry_after": e.retry_after}; it
cannot replace ok, error or state, and a failing `extra` is logged and the refusal answered without them. A function rather than an attribute convention:
the plugin's exception classes stay as they are and the call site shows what reaches the panel.
Deliberately not here: argument validation (each method checks its own input), timeouts of the work itself (a
method that can hang uses dk_process/dk_net deadlines).
"""

import asyncio
import functools
import inspect
import sys
import traceback

WAIT = 60  # seconds a call waits for _main


def ok(state=None, **extra):
    """A successful answer, with the new state when there is one."""
    return {"ok": True, **({"state": state} if state is not None else {}), **extra}


def fail(error, state=None, **extra):
    """A refused or failed call; error is shown to the user (English, no traceback, no path)."""
    return {"ok": False, "error": str(error), **({"state": state} if state is not None else {}), **extra}


def _refusal(error, shown):
    """A shown type itself, or a subclass the plugin defined; a subclass from Python itself means a bug."""
    kind = type(error)
    return kind in shown or (isinstance(error, shown)
                             and kind.__module__.partition(".")[0] not in sys.stdlib_module_names)


def boundary(logger, ready=None, wait=WAIT, shown=(), state=None, log_fails=False, private=False, extra=None):
    """Decorator for the public RPC methods: waits for ready (an asyncio.Event set at the end of _main), then turns
    an unexpected exception into fail() and logs it with its traceback. shown: exception types whose message is
    written for the user (answered as it is, logged without a traceback). state: state(plugin) for those refusals'
    answers (may be async). log_fails: a returned fail() is logged as a refusal. private: errors are logged without
    their messages. extra: extra(e) gives more fields for a refusal's answer."""
    shown = tuple(shown)

    def report(text, error):
        """The log line and its arguments for an error: its traceback, or when private only its type and frames."""
        if not private:
            return text, {"exc_info": True}
        # file, line and function only: a source line may hold a literal the plugin wants kept out of logs
        frames = "".join(f"\n  {f.filename}:{f.lineno} in {f.name}" for f in traceback.extract_tb(error.__traceback__))
        return f"{text} ({type(error).__name__}; private details omitted){frames}", {}

    async def current(plugin, name):
        try:
            value = state(plugin)
            return await value if inspect.isawaitable(value) else value
        except Exception as e:  # the refusal still answers, without a state
            text, details = report(f"{name}: the state for a refusal could not be read", e)
            logger.error(text, **details)
            return None

    def fields(error, name):
        try:
            return {k: v for k, v in extra(error).items() if k not in ("ok", "error", "state")}
        except Exception as e:  # the refusal still answers, without them
            text, details = report(f"{name}: the fields for a refusal could not be read", e)
            logger.error(text, **details)
            return {}

    def wrap(method):
        last = [None]  # the failure logged last: a method that keeps failing the same way logs it once

        def log(level, text, key, **details):
            if last[0] != key:
                last[0] = key
                level(text, **details)

        @functools.wraps(method)
        async def call(self, *args, **kwargs):
            if ready is not None and not ready.is_set():
                try:
                    await asyncio.wait_for(ready.wait(), wait)
                except asyncio.TimeoutError:
                    logger.error(f"{method.__name__}: the plugin did not finish starting within {wait} s")
                    return fail("The plugin is still starting or failed to start. Details are in the Decky log.")
            try:
                result = await method(self, *args, **kwargs)
            except Exception as e:  # the RPC boundary: logged with its traceback, never sent on to the panel
                if _refusal(e, shown):
                    log(logger.warning, f"{method.__name__} refused: {e}", (type(e), str(e)))
                    return fail(e, await current(self, method.__name__) if state is not None else None,
                                **(fields(e, method.__name__) if extra is not None else {}))
                text, details = report(f"{method.__name__} failed", e)
                log(logger.error, text, (type(e), str(e)), **details)
                return fail(f"Unexpected error ({type(e).__name__}). Details are in the Decky log.")
            if log_fails and isinstance(result, dict) and result.get("ok") is False:
                log(logger.warning, f"{method.__name__} refused: {result.get('error')}", ("fail", result.get("error")))
            else:
                last[0] = None
            return result
        return call
    return wrap


def end_listener_at_eof(decky):
    """Keep Decky from SIGKILLing the plugin on stop; call once at import of main.py: dk_rpc.end_listener_at_eof(decky).

    Decky 3.3.1 stops a plugin with SIGTERM and closes its RPC socket a few ms later. If the closed socket is read
    before the SIGTERM handler runs (any plugin, more often just after start), the plugin's listener
    (localsocket._listen_for_method_call) re-reads "" at EOF in a loop that never yields: the main thread spins at
    100% CPU, _unload never starts and Decky SIGKILLs the process at 5 s (decky-loader#975; measured on Legion Go 2
    2026-12-08: 13 kills in 35 restarts without this, none in 140 stops with it). This ends the listener at EOF.
    Returns False, after a warning, when Decky's internals changed and nothing was patched.
    """
    for cell in getattr(getattr(decky, "emit", None), "__closure__", None) or ():  # emit closes over SandboxedPlugin
        try:
            socket = getattr(cell.cell_contents, "_socket", None)
        except ValueError:  # an empty cell
            continue
        read = getattr(socket, "_read_single_line", None)
        if read is None:
            continue

        async def read_line(reader, read=read):
            line = await read(reader)
            if not line:  # only at EOF: every message ends with a newline
                raise asyncio.CancelledError
            return line
        socket._read_single_line = read_line
        return True
    decky.logger.warning("Decky's RPC listener was not found: a stop may be SIGKILLed after 5 s")
    return False
