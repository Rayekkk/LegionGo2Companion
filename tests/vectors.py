# SPDX-License-Identifier: GPL-3.0-or-later
# Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

"""Write backend/src/testdata/vectors.json: what the plain functions of LegionGo2Companion 2.5.0 answer.

    python tests/vectors.py <folder of LegionGo2Companion 2.5.0>

Each module adds a function here that returns its cases; the Rust tests read them with `testing::vectors(name)`.
"""
import json
import sys
from pathlib import Path


def app_ids():
    import active_app
    values = ["0", "250900", 250900, 0, -5, "my_game-1.2", "a" * 64, "a" * 65, "", None, True, 1.5, "a b", "a\n", "ż",
              "../x", [], {}]
    return [{"value": value, "id": active_app.normalise_app_id(value),
             "or_none": active_app.normalise_app_id(value, allow_empty=True)} for value in values]


def safe_texts():
    import diagnostics
    texts = ["plain", "see https://example.org/a?b=c now", "HTTP://X.Y", "Bearer abc.def rest", "password: hunter2 and more",
             "Token=abc\nnext line", "app_id=123", "appid : 7", "my ssid is", "SERIAL=1", "/home/deck/x y", "/root/a 'b'",
             "/Users/me/file", "C:\\Users\\me\\a.txt", "d:/x/y", "/var/lib/x", "10.0.0.1 and 1.2.3", "1.2.3.4.5",
             "0123abcd-0123-0123-0123-0123456789ab", "x0123abcd-0123-0123-0123-0123456789ab", "a\x00b\x1fc\x7fd\x9fe",
             "żółw \U0001f422 end", "a" * 300, "/home/" + "b" * 5000, ""]
    return [{"text": text, "limit": limit, "safe": diagnostics.safe_text(text, limit)}
            for text in texts for limit in (256, 12)]


def predecessors():
    import conflict_guard
    names = ["LeGoTDP", "lego_tdp", "LEGO TDP", "LeGo Vibe Control", "LeGo2 Brightness-Fix", "LeGo2BrightnessFix.old",
             "Legion Go 2 Companion", "TDP", "", "ＬeGoTDP"]
    return [{"name": name, "plugin": conflict_guard.PLUGIN_NAMES.get(conflict_guard._identity(name))} for name in names]


def owners():
    import inspect
    import support  # 2.5.0's stand-in for decky, so that main.py can be imported

    def owner(rpc):
        own = rpc.startswith("firmware_") or rpc == "get_version"  # these never ask for their module
        return None if own else support.main._rpc_module(rpc)
    return [{"rpc": rpc, "module": owner(rpc)} for rpc, _ in inspect.getmembers(support.main.Plugin, inspect.isfunction)
            if not rpc.startswith("_")]


def battery_modes():
    import support  # noqa: F401
    import battery_backend

    samples = [
        "[Fast] Standard Long_Life",
        "Fast [Standard] Long_Life",
        "Fast Standard [Long_Life]",
        "Standard [Long_Life]",
        "[Standard] Long_Life\n",
        "Standard Long_Life",
        "[Fast] [Long_Life] Standard",
        "[Standard] Fast",
        "[Unknown] Standard Long_Life",
        "[Standard] Standard Long_Life",
        "[Fast Standard Long_Life",
        "Fast] Standard Long_Life",
        "",
        "   ",
        "[Standard] Long_Life 123",
    ]
    out = []
    for raw in samples:
        try:
            options, active = battery_backend._parse_modes(raw)
            out.append({"raw": raw, "ok": True, "options": options, "active": active})
        except battery_backend.BatteryError as exc:
            out.append({"raw": raw, "ok": False, "error": str(exc)})
    return out


def battery_states():
    import support  # noqa: F401
    import battery_backend

    samples = [
        battery_backend.DEFAULT_STATE,
        {},
        {"managed": False, "extra": 1},
        {"managed": "no"},
        [],
        None,
        {
            "schema_version": 1, "managed": True, "requested_enabled": True,
            "baseline": "Fast", "normal_mode": "Fast", "last_applied": "Long_Life",
        },
        {
            "schema_version": 1, "managed": True, "requested_enabled": False,
            "baseline": "Long_Life", "normal_mode": "Standard", "last_applied": "Standard",
        },
        {
            "schema_version": 2, "managed": True, "requested_enabled": True,
            "baseline": "Fast", "normal_mode": "Fast", "last_applied": "Long_Life",
        },
        {
            "schema_version": True, "managed": True, "requested_enabled": True,
            "baseline": "Fast", "normal_mode": "Fast", "last_applied": "Long_Life",
        },
        {
            "schema_version": 1, "managed": True, "requested_enabled": 1,
            "baseline": "Fast", "normal_mode": "Fast", "last_applied": "Long_Life",
        },
        {
            "schema_version": 1, "managed": True, "requested_enabled": True,
            "baseline": "Bypass", "normal_mode": "Fast", "last_applied": "Long_Life",
        },
        {
            "schema_version": 1, "managed": True, "requested_enabled": True,
            "baseline": "Fast", "normal_mode": "Long_Life", "last_applied": "Long_Life",
        },
        {
            "schema_version": 1, "managed": True, "requested_enabled": True,
            "baseline": "Fast", "normal_mode": "Fast", "last_applied": "Bypass",
        },
    ]
    out = []
    for raw in samples:
        try:
            state = battery_backend.Plugin._validated_state(raw)
            out.append({"raw": raw, "ok": True, "state": state})
        except battery_backend.BatteryError as exc:
            out.append({"raw": raw, "ok": False, "error": str(exc)})
    return out


def main(reference):
    sys.dont_write_bytecode = True
    sys.path[:0] = [str(Path(reference, folder).resolve()) for folder in (".", "tests")]
    vectors = {"app_ids": app_ids(), "safe_texts": safe_texts(), "predecessors": predecessors(),
               "owners": owners(), "battery_modes": battery_modes(), "battery_states": battery_states()}
    target = Path(__file__).resolve().parents[1] / "backend/src/testdata/vectors.json"
    target.write_text(json.dumps(vectors, indent=1) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main(*sys.argv[1:])
