# SPDX-License-Identifier: GPL-3.0-or-later
# Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

"""The RPCs the panel calls, read from src/ for test_rpc_contract_rust.py.

Every `callable<[args], R>("name")` in src/ (also through a local wrapper such as
`const rpc = <A, R>(name: string) => ... callable<A, R>(name)`, a `type X = [...]` alias and `...X` spreads). The name
may stand on its own line, with a trailing comma or before a wrapper's further arguments (Prettier's layout).
Deliberately not here: argument types, calls made with a computed name.
"""

import os
import re

CALL = re.compile(r"\b([A-Za-z_$][\w$]*)\s*<")
ALIAS = re.compile(r"\btype\s+([A-Za-z_$][\w$]*)\s*=\s*\[")
OPEN, CLOSE = "<([{", ">)]}"


def _close(text, start):
    """Index just past the bracket group opening at text[start], or -1."""
    depth = 0
    i = start
    while i < len(text):
        c = text[i]
        if c in "\"'`":
            end = text.find(c, i + 1)
            if end < 0:
                return -1
            i = end
        elif c == "=" and text[i + 1:i + 2] == ">":
            i += 1  # an arrow, not a bracket
        elif c in OPEN:
            depth += 1
        elif c in CLOSE:
            depth -= 1
            if depth == 0:
                return i + 1
        i += 1
    return -1


def _split(inner):
    """Top-level comma-separated parts of a bracket group's inside."""
    parts, depth, start = [], 0, 0
    i = 0
    while i < len(inner):
        c = inner[i]
        if c == "=" and inner[i + 1:i + 2] == ">":
            i += 1
        elif c in OPEN:
            depth += 1
        elif c in CLOSE:
            depth -= 1
        elif c == "," and depth == 0:
            parts.append(inner[start:i])
            start = i + 1
        i += 1
    parts.append(inner[start:])
    return [p.strip() for p in parts if p.strip()]


def _arity(tuple_type, aliases, seen=()):
    """(fewest, most) arguments a tuple type allows; None when it cannot be read."""
    tuple_type = tuple_type.strip()
    if tuple_type in aliases and tuple_type not in seen:
        return _arity(aliases[tuple_type], aliases, (*seen, tuple_type))
    if not tuple_type.startswith("[") or _close(tuple_type, 0) != len(tuple_type):
        return None
    low = high = 0
    for part in _split(tuple_type[1:-1]):
        if part.startswith("..."):
            inner = _arity(part[3:], aliases, seen)
            if inner is None:
                return None
            low, high = low + inner[0], high + inner[1]
            continue
        optional = bool(re.match(r"^[A-Za-z_$][\w$]*\?\s*:", part)) or part.endswith("?")
        low, high = low + (0 if optional else 1), high + 1
    return low, high


def frontend_calls(src):
    """[(file, name, (fewest, most) or None)] for every RPC the panel calls through callable or a local wrapper."""
    texts = {}
    for folder, _dirs, files in os.walk(src):
        for name in files:
            if name.endswith((".ts", ".tsx")) and not name.endswith(".d.ts"):
                with open(os.path.join(folder, name), encoding="utf-8") as f:
                    texts[os.path.relpath(os.path.join(folder, name), src)] = f.read()
    aliases = {}
    for text in texts.values():
        for m in ALIAS.finditer(text):
            end = _close(text, m.end() - 1)
            if end > 0:
                aliases[m.group(1)] = text[m.end() - 1:end]
    wrappers = {"callable"} | {m.group(1) for text in texts.values()
                               for m in re.finditer(r"\bconst\s+([A-Za-z_$][\w$]*)\s*=\s*<", text)
                               if "callable<" in text[m.end():m.end() + 300]}
    calls = []
    for file, text in texts.items():
        for m in CALL.finditer(text):
            if m.group(1) not in wrappers:
                continue
            end = _close(text, m.end() - 1)
            name = re.match(r"\s*\(\s*([\"'])([A-Za-z_][\w]*)\1\s*[,)]", text[end:]) if end > 0 else None
            if not name:
                continue  # the wrapper's own body, or a computed name
            types = _split(text[m.end():end - 1])
            calls.append((file, name.group(2), _arity(types[0], aliases) if types else None))
    return calls
