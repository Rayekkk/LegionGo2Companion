# SPDX-License-Identifier: GPL-3.0-or-later
# Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

"""The panel calls only RPCs the Rust backend defines, each with a number of arguments the method accepts.

The Rust twin of test_rpc_contract.py, for plugins whose backend is in backend/ (main.py is only DeckyKit-RS's shim,
which forwards any name). The panel side is read by the same code: test_rpc_contract.py ships to these plugins as
tests/rpc_contract.py, a name unittest does not run. The backend side is every
`.rpc(&boundary, "name", &["required", ...], &[("optional", default), ...], ...)` (dk::rpc::Methods, whose binding
gives Python's TypeError for a wrong count) and every `.method("name", ...)` (dk::plugin, any count) in
backend/src/**/*.rs.
Guarantees: as test_rpc_contract.py (unknown names, a count the method cannot take and an unreadable argument list
fail; at least one call must be found), and a backend with no method fails too.
Deliberately not here: argument types, methods registered with a computed name.
"""

import os
import re
import sys
import unittest

import _harness

try:
    from rpc_contract import _close, _split, frontend_calls  # tests/rpc_contract.py in a plugin
except ImportError:
    from test_rpc_contract import _close, _split, frontend_calls  # an older copy named test_rpc_contract.py

ROOT = _harness.ROOT
RPC = re.compile(r"\.rpc\(\s*&?[\w.]+\s*,\s*\"(\w+)\"\s*,\s*&")
METHOD = re.compile(r"\.method\(\s*\"(\w+)\"")


def rust_methods(src):
    """{name: (required, most)} of the methods the backend registers; most is None for dk::plugin's .method."""
    methods = {}
    for folder, _dirs, files in os.walk(src):
        for name in files:
            if not name.endswith(".rs"):
                continue
            with open(os.path.join(folder, name), encoding="utf-8") as f:
                text = f.read()
            for m in METHOD.finditer(text):
                methods[m.group(1)] = (0, None)
            for m in RPC.finditer(text):
                lists, start = [], m.end() - 1  # at the "&" of &[required]
                for _ in range(2):
                    begin = text.index("[", start)
                    end = _close(text, begin)
                    if end < 0:
                        break
                    lists.append(_split(text[begin + 1:end - 1]))
                    start = end
                if len(lists) == 2:
                    methods[m.group(1)] = (len(lists[0]), len(lists[0]) + len(lists[1]))
    return methods


def problems(src, backend):
    calls = frontend_calls(src)
    if not calls:
        return ["no callable(...) found in src/: the contract cannot be checked"]
    methods = rust_methods(backend)
    if not methods:
        return ["no .rpc(...) or .method(...) found in backend/src: the contract cannot be checked"]
    found = []
    for file, name, arity in calls:
        if name not in methods:
            found.append(f"{file}: {name} is not a method the Rust backend registers")
        elif arity is None:
            found.append(f"{file}: {name}: the argument list is not a tuple type this test can read")
        else:
            required, most = methods[name]
            if arity[0] < required or (most is not None and arity[1] > most):
                found.append(f"{file}: {name} is called with {arity[0]}..{arity[1]} arguments, "
                             f"the backend takes {required}..{'any' if most is None else most}")
    return found


class RustRpcContractTest(unittest.TestCase):
    def test_the_panel_calls_only_what_the_backend_defines(self):
        src, backend = os.path.join(ROOT, "src"), os.path.join(ROOT, "backend", "src")
        if not (os.path.isdir(backend) and os.path.isdir(src)):
            self.skipTest("not inside a plugin with a Rust backend (DeckyKit-RS's own copy checks itself below)")
        self.assertEqual(problems(src, backend), [])


class RustContractCheckTest(unittest.TestCase):
    """The check itself, on a made-up panel and backend."""

    BACKEND = """
        Plugin::new()
            .rpc(&rpc, "get_state", &[], &[], |[]| async { Ok(ok(None)) })
            .rpc(
                &self.rpc,
                "set_value",
                &["key"],
                &[("value", json!([1, [2]])), ("why", Value::Null)],
                |[key, value, why]| async move { Ok(ok(None)) },
            )
            .method("any_args", |args| async move { Ok(json!(args)) })
    """

    def check(self, source, backend=BACKEND):
        import tempfile
        with tempfile.TemporaryDirectory() as src, tempfile.TemporaryDirectory() as rs:
            with open(os.path.join(src, "api.ts"), "w", encoding="utf-8") as f:
                f.write(source)
            with open(os.path.join(rs, "main.rs"), "w", encoding="utf-8") as f:
                f.write(backend)
            return problems(src, rs)

    def test_the_backend_is_read(self):
        import tempfile
        with tempfile.TemporaryDirectory() as rs:
            with open(os.path.join(rs, "main.rs"), "w", encoding="utf-8") as f:
                f.write(self.BACKEND)
            self.assertEqual(rust_methods(rs), {"get_state": (0, 0), "set_value": (1, 3), "any_args": (0, None)})

    def test_matching_calls_pass(self):
        self.assertEqual(self.check('const a = callable<[], R>("get_state");\n'
                                    'const b = callable<[string], R>("set_value");\n'
                                    'const c = callable<[string, number, string], R>("set_value");\n'
                                    'const d = callable<[1, 2, 3, 4, 5], R>("any_args");\n'), [])

    def test_unknown_names_and_wrong_counts_fail(self):
        found = self.check('const a = callable<[], R>("missing");\n'
                           'const b = callable<[], R>("set_value");\n'
                           'const c = callable<[string, number, string, number], R>("set_value");\n'
                           'const d = callable<[number], R>("get_state");\n')
        self.assertEqual(len(found), 4, found)

    def test_an_empty_backend_fails(self):
        self.assertEqual(len(self.check('const a = callable<[], R>("get_state");\n', backend="fn main() {}")), 1)


if __name__ == "__main__":
    sys.exit(unittest.main())
