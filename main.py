# SPDX-License-Identifier: GPL-3.0-or-later
# Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
# Forked from DeckyReloaded's drl-plugin, Copyright (c) 2026 DeckyReloaded contributors, MIT OR Apache-2.0.
#
# The main.py of a plugin whose backend is in Rust (dk-plugin, DeckyKit-RS). Copy it unchanged next to plugin.json.
#
# Decky Loader imports it. It runs the program plugin.json names for this device's processor
# ("decky_reloaded": {"backend": {...}}), passes the panel's calls and the program's events between them, and tells
# it when the plugin stops or is uninstalled.
import asyncio
import itertools
import json
import multiprocessing
import os
import platform
import signal
import sys
import tempfile

import decky

HERE = os.path.dirname(os.path.abspath(__file__))
RESTART_CODE = 75  # the program asks to be started again
PARENT = os.getppid()
STOPPED = "The plugin's backend stopped. Restart Decky; if it stops again, the Decky log says why."


def _park_at_socket_eof():
    # Decky's plugin socket spins at EOF, so _unload and _uninstall do not run before its SIGKILL
    # (SteamDeckHomebrew/decky-loader#975): wait there instead. Does nothing when Decky renames the reader.
    module = sys.modules.get("decky_loader.localplatform.localsocket")
    read = getattr(getattr(module, "UnixSocket", None), "_read_single_line", None)
    if read is None:
        return

    async def read_or_park(self, reader):
        line = await read(self, reader)
        if not line and reader.at_eof():
            await asyncio.get_running_loop().create_future()
        return line

    module.UnixSocket._read_single_line = read_or_park


_park_at_socket_eof()


def _program():
    with open(os.path.join(HERE, "plugin.json"), encoding="utf-8") as f:
        backends = json.load(f)["decky_reloaded"]["backend"]
    path = backends.get(platform.machine())
    if path is None:
        raise RuntimeError(f"This plugin has no backend for this processor ({platform.machine()}).")
    path = os.path.join(HERE, path)
    if not os.access(path, os.X_OK):  # a loader that did not set the plugin's modes
        os.chmod(path, os.stat(path).st_mode | 0o100)
    return path


def _decky_plugin():
    # Decky's SandboxedPlugin, which decky.emit closes over: it knows whether the stop is an uninstall
    for cell in getattr(getattr(decky, "emit", None), "__closure__", None) or ():
        try:
            if hasattr(cell.cell_contents, "uninstalling"):
                return cell.cell_contents
        except ValueError:  # an empty cell
            continue
    return None


class Plugin:
    def __init__(self):
        self._writer = None
        self._failed = None  # what calls answer once the backend ended for good
        self._stopping = False
        self._ready = asyncio.Event()
        self._pending = {}
        self._ids = itertools.count()
        self._socket = os.path.join(tempfile.mkdtemp(prefix="drl-plugin-"), "backend.sock")

    def __getattr__(self, name):
        if name.startswith("_"):
            raise AttributeError(name)

        async def call(*args):
            return await self._send({"method": name, "args": list(args)})

        return call

    async def _send(self, message):
        if self._failed is None:
            try:
                await asyncio.wait_for(self._ready.wait(), 10)
            except TimeoutError:
                if self._failed is None:
                    raise RuntimeError("The plugin's backend is not ready yet. Try again in a moment.") from None
        if self._failed is not None:
            raise RuntimeError(self._failed)
        key = str(next(self._ids))
        reply = asyncio.get_running_loop().create_future()
        self._pending[key] = reply
        self._writer.write(json.dumps({**message, "id": key}).encode() + b"\n")
        await self._writer.drain()
        return await reply

    async def _end_with_decky(self):
        # Decky that crashed or was killed stops no plugin: this process would stay, and its backend with the lock every
        # later backend waits for. A second SIGTERM would cut off a stop that already runs.
        # The parent is Decky, or the fork server Decky starts plugins from, which outlives it: then Python's own
        # sentinel tells. (With plain fork the other plugins keep each other's sentinel open.)
        loader = multiprocessing.parent_process()
        while os.getppid() == PARENT and (loader is None or loader.is_alive()):
            await asyncio.sleep(2)
        if not self._stopping:
            os.kill(os.getpid(), signal.SIGTERM)

    async def _start(self):
        env = {**os.environ, "DRL_PLUGIN_SOCKET": self._socket}
        if getattr(decky, "DECKY_PLUGIN_LOG", None):
            env["DRL_PLUGIN_LOG"] = decky.DECKY_PLUGIN_LOG  # one log for both
        try:
            return await asyncio.create_subprocess_exec(_program(), env=env)
        except Exception as e:
            self._failed = str(e) if isinstance(e, RuntimeError) else STOPPED  # an OSError names the path
            raise

    async def _main(self):
        self._watch = asyncio.create_task(self._end_with_decky())
        while True:
            process = await self._start()
            reader = await self._connect(process)
            if reader is not None:
                try:
                    await self._relay(reader)
                except ConnectionError:
                    pass  # how the connection of a killed program ends when it left a call unread
            code = await process.wait()
            self._ready.clear()
            for reply in self._pending.values():
                reply.set_exception(RuntimeError("the plugin's backend stopped"))
            self._pending.clear()
            if code != RESTART_CODE:
                self._failed = STOPPED
                decky.logger.error(f"the backend ended with {code}")
                return

    async def _connect(self, process):
        for _ in range(200):
            if process.returncode is not None:
                return None
            try:
                # an answer is one line, and a long game list is more than the default 64 KiB a line may have
                reader, self._writer = await asyncio.open_unix_connection(self._socket, limit=2**26)
                self._ready.set()
                return reader
            except (FileNotFoundError, ConnectionRefusedError):
                await asyncio.sleep(0.05)
        return None

    async def _relay(self, reader):
        while line := await reader.readline():
            message = json.loads(line)
            if message.get("type") == 1:
                reply = self._pending.pop(message["id"], None)
                if reply is None:
                    continue
                if message["success"]:
                    reply.set_result(message["res"])
                else:
                    reply.set_exception(RuntimeError(message["res"]))
            elif message.get("type") == 2:
                try:
                    await decky.emit(message["event"], *message["args"])
                except ConnectionError:
                    pass  # Decky stops the plugin and reads no more events; the stop still needs the answers

    async def _lifecycle(self, step):
        if self._ready.is_set():
            try:
                await asyncio.wait_for(self._send({"lifecycle": step}), 4)  # Decky kills the plugin after 5 s
            except Exception as e:
                decky.logger.error(f"the backend's {step} step: {str(e) or type(e).__name__}")  # a timeout has no text

    async def _unload(self):
        self._stopping = True
        # the program ends when this process does and the connection closes, after _uninstall if that comes. It
        # learns of an uninstall first, so it still runs that step if Decky kills this process during the unload step.
        plugin = _decky_plugin()
        if self._ready.is_set() and plugin is not None and plugin.uninstalling:
            self._writer.write(b'{"uninstall": true}\n')
        await self._lifecycle("unload")

    async def _uninstall(self):
        await self._lifecycle("uninstall")
