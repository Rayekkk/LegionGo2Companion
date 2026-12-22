# SPDX-License-Identifier: GPL-3.0-or-later
# Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

"""The panel calls only RPCs the Rust backend defines, each with a number of arguments the method accepts.

A mismatch is not caught by TypeScript or by the panel tests (they answer with stand-ins), and main.py is only
DeckyKit-RS's shim, which forwards any name. rpc_contract.py reads the panel side. The backend side is every
`.rpc(&boundary, "name", &["required", ...], &[("optional", default), ...], ...)` (dk::rpc::Methods or
TypedMethods, which refuse a wrong count) and every `.method("name", ...)` (dk::plugin, any count) in backend/src/**/*.rs.
Guarantees: an unknown name fails; an argument list whose shortest or longest form the method cannot take fails
(optional `x?: T` elements and a backend default both counted); an argument list that cannot be read (not a tuple
literal or a known alias) fails instead of passing silently; so do a panel without a call and a backend without a method.
Deliberately not here: argument types, methods registered with a computed name.
"""

import os
import re
import sys
import unittest

import _harness
from rpc_contract import _close, _split, frontend_calls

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
        self.assertEqual(self.check(
            'type Two = [key: string, value: number];\n'
            'const a = callable<[], Result<State>>("get_state");\n'
            'const b = callable<[string], Result<{ ok: boolean; f: () => void }>>("set_value");\n'
            'const c = callable<Two, R>("set_value");\n'
            'const d = callable<[key: string, value?: number], R>("set_value");\n'
            'const e = callable<[string, ...Two], R>("any_args");\n'
            'const rpc = <A extends unknown[], R>(name: string) => { const call = callable<A, R>(name); };\n'
            'const f = rpc<[string, number, string], R>("set_value");\n'
            'const g = callable<\n  [key: string],\n  R\n>(\n  "set_value",\n);\n'
            'const h = rpc<[], R>("get_state", { slow: true });\n'), [])

    def test_unknown_names_and_wrong_counts_fail(self):
        found = self.check('const a = callable<[], R>("missing");\n'
                           'const b = callable<[], R>("set_value");\n'
                           'const c = callable<[string, number, string, number], R>("set_value");\n'
                           'const d = callable<[number], R>("get_state");\n'
                           'const e = callable<[key?: string], R>("set_value");\n'
                           'const rpc = <A, R>(name: string) => callable<A, R>(name);\n'
                           'const f = rpc<[], R>("get_states");\n'
                           'const g = callable<[], R>(\n  "unknown_rpc",\n);\n')
        self.assertEqual(len(found), 7, found)
        self.assertTrue(any("missing" in p for p in found) and any("get_states" in p for p in found)
                        and any("unknown_rpc" in p for p in found))

    def test_an_unreadable_argument_list_fails(self):
        self.assertEqual(len(self.check('const a = callable<Unknown, R>("get_state");\n')), 1)
        self.assertEqual(self.check("const x = 1;\n"), ["no callable(...) found in src/: the contract cannot be "
                                                        "checked"])

    def test_an_empty_backend_fails(self):
        self.assertEqual(len(self.check('const a = callable<[], R>("get_state");\n', backend="fn main() {}")), 1)


if __name__ == "__main__":
    sys.exit(unittest.main())
