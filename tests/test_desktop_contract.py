# SPDX-License-Identifier: GPL-3.0-or-later
# Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

"""The Desktop app may call exactly what desktop/native/rpc-methods.json lists, and the Rust backend registers it all."""

import json
import os
import subprocess
import unittest

import _harness
from test_rpc_contract_rust import rust_methods

ROOT = _harness.ROOT


class DesktopContractTest(unittest.TestCase):
    def test_the_backend_registers_every_call_of_the_desktop_app(self):
        with open(os.path.join(ROOT, "desktop", "native", "rpc-methods.json"), encoding="utf-8") as f:
            listed = set(json.load(f))
        backend = set(rust_methods(os.path.join(ROOT, "backend", "src")))
        self.assertEqual(len(backend), 81)
        self.assertTrue(listed)
        self.assertEqual(listed - backend, set())

    def test_the_list_is_current(self):
        done = subprocess.run(["node", "scripts/desktop-contract.mjs", "--check"], cwd=ROOT, capture_output=True,
                              text=True, timeout=60)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)


if __name__ == "__main__":
    unittest.main()
