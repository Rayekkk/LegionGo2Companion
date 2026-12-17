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


def rgb_pure():
    import support  # noqa: F401
    import rgb_backend as r

    norm_cases = [
        ("brightness", " 50 "), ("brightness", "1_00"), ("brightness", "bad"),
        ("profile", "3\n"), ("speed", " 0 "), ("effect", "  MonoColor  "),
        ("multi_intensity", " 10   20  30 "),
    ]
    normalise = []
    for attr, val in norm_cases:
        try:
            normalise.append({"attr": attr, "value": val, "ok": True, "out": r._normalise_attr(attr, val)})
        except ValueError:
            normalise.append({"attr": attr, "value": val, "ok": False})

    snap_cases = [
        {"profile": 3, "mode": "Custom", "effect": "MonoColor", "brightness": 50, "brightness_max": 100,
         "rgb": [10, 20, 30], "rgb_max": [255, 255, 255], "speed": 50, "enabled": True},
        {"profile": None, "mode": "dynamic", "effect": "rainbow", "brightness": 0, "brightness_max": 100,
         "rgb": [0, 0, 0], "rgb_max": [255, 255, 255], "speed": 0, "enabled": False},
        {"profile": 4, "mode": "custom", "effect": "monocolor", "brightness": 50, "brightness_max": 100,
         "rgb": [10, 20, 30], "rgb_max": [255, 255, 255], "speed": 50, "enabled": True},
        {"profile": 1, "mode": "custom", "effect": "monocolor", "brightness": 50, "brightness_max": 100,
         "rgb": [10, 20, 30], "rgb_max": [255, 255, 255], "speed": 50, "enabled": 1},
    ]
    snapshots = [{"raw": s, "out": r._sanitize_snapshot(s)} for s in snap_cases]

    state_cases = [
        {},
        {"control_enabled": True, "power_led_managed": True, "hue": 999, "saturation": -5, "brightness": "75", "speed": True},
        {"control_enabled": True, "original_rgb": snap_cases[0], "power_led_managed": True, "power_led_original_enabled": False},
    ]
    states = [{"raw": s, "out": r._sanitize_state(s)} for s in state_cases]

    seed_snaps = [
        {"profile": 1, "mode": "custom", "effect": "monocolor", "brightness": 80, "brightness_max": 100,
         "rgb": [128, 64, 32], "rgb_max": [255, 255, 255], "speed": 40, "enabled": True},
        {"profile": 2, "mode": "dynamic", "effect": "rainbow", "brightness": 50, "brightness_max": 100,
         "rgb": [0, 0, 0], "rgb_max": [255, 255, 255], "speed": 75, "enabled": True},
    ]
    seeds = []
    for snap in seed_snaps:
        st = dict(r.DEFAULT_STATE)
        r._seed_from_snapshot(st, snap)
        seeds.append({"snapshot": snap, "hue": st["hue"], "saturation": st["saturation"],
                      "brightness": st["brightness"], "speed": st["speed"], "effect": st["effect"]})

    # The colour sent for a choice, on the scales of both LED interfaces (the stub is the folder of the attributes).
    targets = []
    scales = ([255, 255, 255], 100), ([100, 100, 100], 255), ([255, 200, 37], 100)
    read_small, read_maxima = r._read_small, r._rgb_channel_maxima
    for maxima, brightness_max in scales:
        r._read_small, r._rgb_channel_maxima = lambda _path: str(brightness_max), lambda _path: maxima
        for hue in (0, 45, 200, 337):
            for saturation, brightness in ((50, 25), (83, 1)):
                raw = {"hue": hue, "saturation": saturation, "brightness": brightness, "speed": 7, "effect": "breathe"}
                state = r._sanitize_state(raw)
                targets.append({"raw": raw, "max": maxima, "brightness_max": brightness_max,
                                "out": r._target_for_state(state, "")})
    r._read_small, r._rgb_channel_maxima = read_small, read_maxima

    # Minimal valid DSDT for Go 2 LPBL at ERAM 0xFEEC2300 offset 0x10 bit 6
    opregion = b"\x5b\x80ERAM\x00\x0c" + (0xFEEC2300).to_bytes(4, "little") + b"\x0b" + (0x100).to_bytes(2, "little")
    # Field(ERAM, ByteAcc, NoLock, Preserve) { Offset(0x10), , 6, LPBL, 1 }
    # Reserved 0x10*8 + 6 = 134 bits -> pkglen for 134 = 0x46, 0x08 (6 | (8 << 4) = 134)
    field_body = b"ERAM\x01\x00\x46\x08LPBL\x01"
    field_pkg = bytes([len(field_body) + 1]) + field_body
    body = opregion + b"\x5b\x81" + field_pkg
    dsdt_ok = b"DSDT" + (36 + len(body)).to_bytes(4, "little") + b"\x00" * 28 + body
    dsdt_bad_bit = dsdt_ok.replace(b"\x00\x46\x08LPBL\x01", b"\x00\x45\x08LPBL\x01")
    dsdt_cases = [
        {"dsdt_hex": dsdt_ok.hex(), "ok": r._power_led_layout_ok(dsdt_ok, r.POWER_LED_GO2)},
        {"dsdt_hex": dsdt_bad_bit.hex(), "ok": r._power_led_layout_ok(dsdt_bad_bit, r.POWER_LED_GO2)},
        {"dsdt_hex": b"XXXX".hex(), "ok": r._power_led_layout_ok(b"XXXX", r.POWER_LED_GO2)},
    ]

    return {"normalise": normalise, "snapshots": snapshots, "states": states, "seeds": seeds, "targets": targets,
            "dsdt": dsdt_cases}


def vibe_pure():
    import struct
    import support  # noqa: F401
    import vibration_backend as v

    ids = [
        {"path": "/sys/devices/0003:17EF:61EB.0013", "out": list(v._device_ids("/sys/devices/0003:17EF:61EB.0013"))},
        {"path": "/sys/devices/0003:1a86:e310.0001", "out": list(v._device_ids("/sys/devices/0003:1a86:e310.0001"))},
        {"path": "/sys/devices/not-a-hid", "out": v._device_ids("/sys/devices/not-a-hid")},
    ]
    profiles = [
        {"raw": None, "out": v._coerce_profile(None)},
        {"raw": {"level": 9, "mode": -2, "touchpadIntensity": "1", "touchpadEnabled": "no"},
         "out": v._coerce_profile({"level": 9, "mode": -2, "touchpadIntensity": "1", "touchpadEnabled": "no"})},
        {"raw": {"level": "bad", "mode": 3, "touchpadIntensity": 0, "touchpadEnabled": 1},
         "out": v._coerce_profile({"level": "bad", "mode": 3, "touchpadIntensity": 0, "touchpadEnabled": 1})},
    ]
    frames = []
    for setting, val in [("strength", 0), ("strength", 3), ("strength", 4), ("touchpad", 0), ("touchpad", 1), ("touchpad", 2), ("other", 1)]:
        try:
            frames.append({"setting": setting, "value": val, "ok": True, "hex": v._go_s_frame(setting, val).hex()})
        except ValueError:
            frames.append({"setting": setting, "value": val, "ok": False})
    ff = struct.pack('<HhHHHHHxxHH28x', v._FF_RUMBLE, -1, 0, 0, 0, 500, 0, 43253, 43253).hex()
    ev = struct.pack('<qqHHi', 1700000000, 123456, v._EV_FF, 7, 1).hex()
    return {"ids": ids, "profiles": profiles, "frames": frames, "ff_effect": ff, "input_event": ev}


def display_pure():
    import hashlib
    import support  # noqa: F401
    import display_backend as d

    base = bytearray(128)
    base[:8] = d.EDID_HEADER
    base[0x7E] = 2
    base[0x7F] = (256 - (sum(base[:0x7F]) & 0xFF)) & 0xFF

    cta = bytearray(128)
    cta[0] = d.EXT_TAG_CTA
    cta[2] = 10  # dtd_start
    # tag 7 (extended), size 5 -> header = (7<<5)|5 = 0xE5; ext tag 6 (HDR static), eotf=4, desc=0, max_lum_code=143 (~1107.0 nits)
    cta[4:10] = bytes([0xE5, 0x06, 0x04, 0x00, 143, 0x00])
    cta[0x7F] = (256 - (sum(cta[:0x7F]) & 0xFF)) & 0xFF

    did = bytearray(128)
    did[0] = d.EXT_TAG_DISPLAYID

    full = bytes(base + cta + did)
    stripped = d._strip_displayid(full)
    props = [
        'GAMESCOPE_DISPLAY_EDID_PATH(UTF8_STRING) = "/tmp/edid.bin"',
        'GAMESCOPE_DISPLAY_EDID_PATH:  not found.',
        'OTHER_ATOM(CARDINAL) = 1',
    ]
    prop_cases = [{"line": line, "out": list(p) if (p := d._parse_prop_line(line)) else None} for line in props]
    path_cases = [{"raw": r, "out": d._as_path(r)} for r in ['"/tmp/edid.bin"', '""', None, 'noquotes']]

    orig_sha = hashlib.sha256(full).hexdigest()
    partial = full[:64]
    pending = {"schema": 1, "path": "/tmp/edid.bin", "device": 1, "inode": 2,
               "partial_sha256": hashlib.sha256(partial).hexdigest(), "original_sha256": orig_sha}
    actions = [
        {"name": "same_orig", "cur": full.hex(), "id": [1, 2], "pending": None, "owned": [1, 2],
         "out": d._edid_restore_action(full, full, (1, 2), None, (1, 2))},
        {"name": "stripped_owned", "cur": stripped.hex(), "id": [1, 2], "pending": None, "owned": [1, 2],
         "out": d._edid_restore_action(stripped, full, (1, 2), None, (1, 2))},
        {"name": "stripped_foreign_inode", "cur": stripped.hex(), "id": [1, 9], "pending": None, "owned": [1, 2],
         "out": d._edid_restore_action(stripped, full, (1, 9), None, (1, 2))},
        {"name": "pending_diff_inode", "cur": partial.hex(), "id": [1, 9], "pending": pending, "owned": [1, 2],
         "out": d._edid_restore_action(partial, full, (1, 9), pending, (1, 2))},
        {"name": "pending_partial_match", "cur": partial.hex(), "id": [1, 2], "pending": pending, "owned": [1, 2],
         "out": d._edid_restore_action(partial, full, (1, 2), pending, (1, 2))},
        {"name": "pending_partial_mismatch", "cur": b"\x00".hex(), "id": [1, 2], "pending": pending, "owned": [1, 2],
         "out": d._edid_restore_action(b"\x00", full, (1, 2), pending, (1, 2))},
    ]
    return {
        "full_hex": full.hex(),
        "stripped_hex": stripped.hex(),
        "nits": round(d._cta_max_luminance(full), 1),
        "props": prop_cases,
        "paths": path_cases,
        "actions": actions,
    }


def remap_profiles():
    import support  # noqa: F401
    import remap_backend as r

    head = "version: 1\nkind: DeviceProfile\nname: Custom\ndescription: keep this\nmapping:\n"
    other = ("- name: Other\n  source_event:\n    gamepad:\n      button: LeftPaddle1\n"
             "  target_events:\n  - keyboard: KeyF7\n")
    desktop = r._render_mapping("desktop", "keyboard").replace("Companion Desktop", "Keyboard")
    page = r._render_mapping("page", "screenshot").replace("Companion Page", "'QAM 2'")
    chord = desktop.replace("  target_events:\n", "  target_events:\n  - gamepad:\n      axis: LeftStick\n")
    profiles = [head + desktop + page + other, head + other + page, head + other, head + chord + page,
                head + desktop + desktop + page, head.replace("mapping:", "mapping: []"),
                head.replace("mapping:", "mapping: [ ]") + other, head, head + "# note\n" + desktop,
                head + "".join("  " + line for line in desktop.splitlines(True)),  # an indented list
                (head + desktop + page).rstrip("\n"), head.replace("name: Custom\n", "") + desktop,
                head.replace("Custom", "'Cus tom'") + page, head + "mapping:\n" + desktop,
                "just: text\n", "", "version: 2\nkind: DeviceProfile\nmapping:\n"]
    for name in ("name: |\n  User\n  Profile\n", "name: >-\n  User\n  Profile\n", 'name: "User:\\nProfile"\n',
                 'name: "User\n  Profile"\n'):
        profiles.append(head.replace("name: Custom\n", name) + desktop + page)

    def answer(call, *args):
        try:
            return {"ok": call(*args)}
        except Exception as exc:
            return {"error": str(exc)}

    cases = []
    for profile in profiles:
        case = {"profile": profile, "valid": r._valid_profile(profile), "name": r._profile_name(profile),
                "blocks": answer(lambda: list(r._mapping_blocks(profile))), "built": []}
        if "ok" in case["blocks"]:
            case["sources"] = [r._source_for_block(b) for b in case["blocks"]["ok"][1]]
            case["events"] = [r._events_for_block(b) for b in case["blocks"]["ok"][1]]
        for actions in (("default", "default"), ("f12", "disabled"), ("default", "right_click")):
            state = {**r.DEFAULT_STATE, "enabled": True, "baseline_profile": profile,
                     "desktop_action": actions[0], "page_action": actions[1]}
            built = answer(r._build_profile, profile, state)
            matches = r._profile_matches(built["ok"], state) if "ok" in built else None
            case["built"].append({"actions": actions, "built": built, "matches": matches})
        cases.append(case)
    return cases


def remap_actions():
    import support  # noqa: F401
    import remap_backend as r

    return [{"button": button, "action": action, "label": label, "mapping": r._render_mapping(button, action),
             "events": r._events_for_block(r._render_mapping(button, action))}
            for button in r.BUTTON_SOURCES for action, label in r.ACTION_LABELS.items()]


def controller_packets():
    import random

    import support  # noqa: F401
    import controller_backend as c

    rng = random.Random(250)
    physical = []
    for size in (64, 60):
        for _ in range(6):
            packet = bytearray(rng.randbytes(size))
            packet[:3] = b"\x04\x3c\x74"
            packet[5], packet[7] = rng.randrange(0, 140), rng.randrange(0, 140)
            packet[9], packet[12], packet[13] = rng.randrange(5), rng.randrange(5), rng.randrange(5)
            packet[26], packet[28] = rng.randrange(5), rng.randrange(5)
            physical.append(packet)
    untouched = bytearray(physical[0])
    untouched[26:30] = bytes(4)
    virtual = []
    for n in range(6):
        packet = bytearray(rng.randbytes(64))
        packet[:4] = b"\x01\x00\x09\x40"
        packet[10] = 0x10 * (n % 2)
        virtual.append(packet)
    edge = bytearray(virtual[1])
    edge[20:24] = b"\x00\x80\x00\x80"
    bad = [b"", physical[0][:59], physical[0] + b"\0", virtual[0][:63], bytes(64)]
    return [{"packet": bytes(p).hex(), "physical": c.parse_physical_report(bytes(p)),
             "virtual": c.parse_virtual_report(bytes(p))}
            for p in [*physical, untouched, *virtual, edge, *bad]]


def controller_filters():
    import support  # noqa: F401
    import controller_backend as c

    node = "hidraw://hidraw0"
    cases = []
    for source in ("system", "combined", "left", "right"):
        desired = sorted(c._desired_filters(source)) if source != "system" else []
        for filters in ({}, {node: []}, {node: [*reversed(desired), "Gamepad:Button:South", *desired[:1]]},
                        {"other": desired}):
            cases.append({"source": source, "desired": desired, "filters": filters,
                          "imu": sorted(c._imu_values(c._filter_map(filters), node))})
    return cases


def controller_states():
    import support  # noqa: F401
    import controller_backend as c

    left = sorted(c._desired_filters("left"))
    owner = {"identity": "/sys/devices/usb3/3-1/3-1:1.2", "baseline": [], "applied": left, "previous": left,
             "pending": False, "imu_baseline": {"left": False, "right": False},
             "imu_applied": {"left": True, "right": False}, "imu_previous": {"left": True, "right": False}}
    release = {**owner, "applied": [], "pending": True, "release_pending": True, "resume_owner": owner}
    owners = [owner, release, None, [], {},
              {**owner, "identity": ""}, {**owner, "identity": 1}, {**owner, "identity": "x" * 4096},
              {**owner, "identity": "x" * 4097}, {**owner, "pending": 1}, {**owner, "release_pending": False},
              {**owner, "release_pending": "no"}, {**owner, "baseline": ["Gyroscope:Up"]},
              {**owner, "applied": None}, {**owner, "previous": [1]}, {**owner, "imu_applied": {"left": True}},
              {**owner, "imu_previous": {"left": True, "right": 0}},
              {**owner, "imu_baseline": {"left": True, "right": True, "up": True}},
              {**release, "resume_owner": None}, {**release, "resume_owner": release},
              {**release, "resume_owner": {**owner, "identity": "/sys/other"}}]
    raws = [None, [], "x", {}, {"gyro_source": "left"}, {"gyro_source": 1, "ownership": owner},
            *({"gyro_source": source, "ownership": o} for source in ("left", "system", "up") for o in owners)]
    cases = []
    for raw in raws:
        class Store:
            recovery_error = ""

            def getSetting(self, key, default=None, raw=raw):
                return raw
        c.settings = Store()
        cases.append({"raw": raw, "state": c._state()})
    return cases


def tdp_pure():
    import support  # noqa: F401
    import tdp_backend as t

    clamp_cases = [
        {"args": [*target, list(ceilings)], "out": list(t._clamp_triplet(*target, ceilings))}
        for ceilings in ((35000, 40000, 45000), (35000, 37000, 45000), (40000, 43000, 53000), (35000, 50000, 50000))
        for target in ((20000, 15000, 10000), (1000, 60000, 70000), (18000, 25000, 30000), (5000, 5000, 5000),
                       (40000, 43000, 53000), (40000, 20000, 53000), (-1, 0, 6000))
    ]
    ryzen_out = (
        "| STAPM LIMIT | 25.000 | stapm-limit |\n"
        "| PPT LIMIT FAST | 35.000 | fast-limit |\n"
        "| PPT LIMIT SLOW | 30.000 | slow-limit |\n"
        "| STAPM VALUE | 14.500 | stapm-value |\n"
    )
    epp_cases = [
        {"raw": v, "out": t._canonical_epp_syntax(v)}
        for v in ("performance", "balance_performance", "  Balance_Power ", "", None, 123, "bad value!")
    ]
    presets = []
    for console, model, limits in (("go2", "83N0", (35, 37, 45)), ("go2", "83N1", (35, 37, 45)),
                                   ("gos", "83N6", (40, 43, 53)), ("gos", "83L3", (40, 43, 53)),
                                   ("gos", "83L3", (20, 25, 30)), ("go1", "83E1", (30, 32, 41)), ("go2", "", (33, 33, 33))):
        t._device = lambda: (console, model)
        t._firmware_caps = {key: {"min": 5, "max": most} for key, most in zip(t.WMI_ATTRS, limits)}
        presets += [{"model": model, "max": limits, "battery": battery, "out": t._presets(battery)}
                    for battery in (False, True)]
    return {
        "clamp": clamp_cases,
        "presets": presets,
        "ryzenadj_text": ryzen_out,
        "ryzenadj": t._parse_ryzenadj_output(ryzen_out),
        "epp": epp_cases,
    }


def wifi_pure():
    import support  # noqa: F401
    import wifi_backend as w

    link_text = (
        "Connected to aa:bb:cc:dd:ee:ff (on wlan0)\n"
        "\tSSID: Home\\x20Net\n"
        "\tfreq: 5180.0\n"
        "\tsignal: -52 dBm\n"
    )
    info_samples = [
        "\tchannel 36 (5180 MHz), width: 80 MHz, center1: 5210 MHz\n",
        "\tchannel 1 (2412 MHz), width: 20 MHz, center1: 2412 MHz\n",
        "\tno channel here\n",
    ]
    return {
        "iw_link": w._iw_link_fields(link_text),
        "channel_labels": [
            {"raw": s, "out": w._iw_channel_label(s)} for s in info_samples
        ],
        **wifi_parsing(w.Plugin),
        "iwd_conf": wifi_iwd_conf(w),
        "targets": wifi_targets(w.Plugin),
        "retryable": wifi_retryable(w.Plugin),
    }


def report_scrub():
    import device_report
    mac = "a0:b1:C2:d3:e4:f5"
    cases = [("plain text\nmore", "deck"), (f"a 00-11-22-33-44-55 b {mac}", "deck"), (f"x{mac} f{mac} {mac}0 {mac}:66", "deck"),
             (f"{mac}{mac} 00:11-22:33-44:55", "deck"), ("Serial: X\nbssid x\nmy UUID\nassets\nSSID=Home", "deck"),
             ("keep /home/deck/x\n/home/other\n/home//x /home/a b", "deck"), ("deck's deckdeck steamdeck deck_1 (deck) deck", "deck"),
             ("a.b axb a.b", "a.b"), ("zażółć zażółć1 xzażółć", "zażółć"), ("deck stays", ""), ("a\r\nb\x0bc\x85d\u2028e\n\n", "a")]
    return [{"text": text, "user": user, "out": device_report.scrub(text, user)} for text, user in cases]


def report_edid():
    import device_report
    from test_device_report import edid
    good = edid()
    name = lambda text: good[:72] + b"\x00\x00\x00\xfc\x00" + text + good[90:]
    samples = [good, good + bytes(384), good[:127], b"", b"\x01" + good[1:], good[:72] + bytes(18) + good[90:],
               name(b"  a\xe9b \x00\n     "), name(b"thirteen char"), name(b"\n" + b" " * 12),
               good[:8] + b"\xff\xff\xfe\xff" + good[12:]]

    def identity(data):
        try:
            return device_report._edid_identity(data)
        except device_report._Unavailable:
            return None
    return [{"edid": data.hex(), "identity": identity(data)} for data in samples]


def report_ec():
    import device_report
    import support
    from test_device_report import EC_FIELDS, two_regions
    base = 0xFE0B0300
    table = support.power_led_dsdt
    samples = [table(base=base, fields=EC_FIELDS), table(), table(base=base, region=b"ECMM", fields=support.GO1_POWER_LED_FIELDS),
               table(region=b"XRAM"), table(space=3), table(base=base, length=0x400), table(base=base, length=0x21),
               table(base=base, fields=[(b"\x02xyz", 8)]), support.path_field(table(base=base), b"\\"),
               support.path_field(table(base=base), b"^"), support.path_field(table(base=base), b"\x2eEC0_"),
               support.path_field(table(base=base), b"\\\x2f\x03_SB_EC0_"),
               table(base=base, fields=[(b"SNUM", 4), (b"ABCD", 8), (b"USER", 5), (b"XUID", 1), (b"WIDE", 33), (b"LONG", 32)]),
               two_regions(table(base=base), table(region=b"SMA2", base=base + 0x200, length=0x80)),
               two_regions(table(base=base), table(region=b"EFAN", base=base + 0x1000, length=0x80)),
               two_regions(table(base=base), table(region=b"ECMM", base=base))]
    device_report._read_physical = lambda _base, length: bytes(i * 7 + 1 & 0xFF for i in range(length))
    return [{"dsdt": data.hex(), "regions": [
        {"name": name.decode(), "base": at, "length": length, "dump": device_report._ec_dump(data, name, at, length)}
        for name, at, length in device_report._ec_regions(data)]} for data in samples]


def report_ports():
    from fan_guardian import ec_port_claims
    texts = ["0000-0cf7 : PCI Bus 0000:00\n  0000-0000 : EC data\n", "0040-0043 : timer0\n004e-004f : legion_ec\n",
             "004f-0060 : a : b\n0000-004e : c\n004e : d\nx-y : e\n\n0050-0060 : f"]
    return [{"ioports": text, "claims": ec_port_claims(text)} for text in texts]


def log_events():
    from diagnostics_reader import normalize_event
    good = {"time": "2026-12-15T12:00:00.123+00:00", "level": "error", "component": "wifi", "event": "failed"}
    changes = [{}, {"time": "2026-12-15T12:00:00Z"}, {"time": "2026-12-15T12:00:00+02:00"}, {"time": "2026-12-31T23:30:00.5-01:30"},
               {"time": "2026-12-15T12:00:00.123456+00:00"}, {"time": "2026-12-15T12:00:00"}, {"time": "2026-02-30T12:00:00Z"},
               {"time": "x" * 49}, {"time": "2026-12-15T12:00:00\u017b"}, {"time": 5}, {"time": "0001-01-01T00:00:00+01:00"},
               {"level": "fatal"}, {"level": 1}, {"component": "a b"}, {"component": "a" * 81}, {"event": ""}, {"event": None},
               {"pid": 12, "suppressed": 3, "session": "abc", "operation_id": "x y"},
               {"pid": -1, "suppressed": True, "session": "a" * 80, "operation_id": 4}, {"pid": 2 ** 63, "truncated": 1},
               {"truncated": True, "context": {}},
               {"context": {"reason": "password=hunter2\nnext", "unknown": 1, "count": 3, "enabled": True, "ec": None,
                            "duration_ms": 1.5, "bytes": 2 ** 63, "modules": ["tdp"], "status": "a" * 300}},
               {"context": []}, {"error": {}}, {"error": "text"}, {"error": {"type": "a b", "errno": "5"}},
               {"error": {"type": "OSError", "errno": 13, "message": "open /home/deck/x failed", "more": 1}},
               {"error": {"type": "E", "message": "m" * 200, "errno": True,
                          "frames": [{"file": f"f{i}.py", "function": "run", "line": i} for i in range(12)]
                          + [{"file": "/home/deck/a.py", "function": "x", "line": 1}, {"file": "a.py", "function": "<module>", "line": 2}, 5],
                          "causes": [{"type": "A", "errno": 2, "message": "x"}, {"errno": 1}, {"type": "B", "errno": None}, {"type": "C"}]}}]
    records = [({**good, **change}, "backend") for change in changes]
    records += [(good, "fan"), (good, "kernel"), ([], "backend"), (None, "wifi"), ({}, "firmware")]
    return [{"raw": raw, "source": source, "event": normalize_event(raw, source)} for raw, source in records]


def wifi_parsing(plugin):
    names = ["Home", " Home ", r"Sie\xc4\x87", r"a\x5cx41b", r"bad\xff", "", "x" * 33, r"tab\x09", "caf\u00e9", "line\u2028end"]
    rows = [r"AA\:BB\:CC\:00\:11\:22:Home:5180 MHz:80", r"a\\b:c", "a::b", "open\\", "", "x:y\u2028z"]
    scan = ("BSS aa:bb:cc:00:00:01(on wlan0) -- associated\n\tfreq: 5180.0\n\tsignal: -48.50 dBm\n\tSSID: Home\n"
            "BSS AA:BB:CC:00:00:02(on wlan0)\n\tfreq: 5955\n\tSSID: Home\n"
            "BSS not-a-bssid\n\tfreq: 2412\n\tsignal: -30.00 dBm\n\tSSID: Home\n"
            "BSS aa:bb:cc:00:00:03(on wlan0)\n\tfreq: many\n\tsignal: -50 dBm\n\tSSID:  Home\n"
            "BSS aa:bb:cc:00:00:04(on wlan0)\n\tfreq: 2412\n\tsignal: -50 dBm\n\tSSID: Home2\n")
    frequencies = ["5180", "5180 MHz", "5180.0", " 2412 mhz ", "", "MHz", "-5", "1e3", "5180 GHz"]
    versions = ["nmcli tool, version 1.58.0", "1.46.2-2", "version 2", "none", ""]
    return {
        "ssid": [{"raw": name, "out": plugin._iw_ssid(name)} for name in names],
        "fields": [{"raw": row, "out": plugin._nmcli_fields(row)} for row in rows],
        "scan": {"raw": scan, "ssid": "Home", "out": plugin._iw_scan_bss(plugin, scan, "Home")},
        "mhz": [{"raw": value, "out": plugin._parse_mhz(value)} for value in frequencies],
        "version": [{"raw": value, "out": list(plugin._parse_version(value))} for value in versions],
    }


def wifi_iwd_conf(w):
    """What iwd's file is read as, and after each edit (None: no file)."""
    import tempfile
    plugin = w.Plugin.__new__(w.Plugin)
    texts = [
        None, "", "\n \n", "[General]\nCountry=PL\n", "[General]\r\nCountry=PL\r\n", "[General]\nCountry=PL",
        "[Rank]\n", "[Rank]\nBandModifier2_4GHz=0.5\n", "[Rank]\r\n  BandModifier2_4GHz = 0.5 ; mine\r\nX=1\r\n[Scan]\r\n",
        "[Rank]\nBandModifier5GHz=2\nBandModifier6GHz=x\n\n[Scan]\nA=1\n", "[Rank]\nBandModifier5GHz=0\n",
        "[Rank]\nBandModifier5GHz=1\nBandModifier5GHz=1\nBandModifier6GHz=-1\n", "[rank]\nBandModifier2_4GHz=1\n",
        "[Rank]\nbandmodifier2_4ghz=1\n", "#[Rank]\n#BandModifier2_4GHz=1\n", "[Rank] # mine\nBandModifier2_4GHz=1",
        "[Rank]\n[Rank]\n", "[Rank]\nBandModifier2_4GHz=1\nBandModifier2_4GHz=2\n", "BandModifier2_4GHz=1\n[Rank]\nA=1",
    ]
    edits = [["0.01", False], ["0.0", True], [None, False], [None, True], ["1\n[General]", False]]
    cases = []
    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder, "main.conf")
        w.IWD_MAIN_CONF = str(path)

        def write(text):
            path.unlink(missing_ok=True)
            if text is not None:
                path.write_bytes(text.encode())

        for text in texts:
            write(text)
            snapshot = plugin._get_iwd_rank_modifier_snapshot()
            case = {"text": text, "snapshot": snapshot, "edits": [],
                    "errors": [plugin._iwd_band_modifier_error(snapshot, band) for band in ("five", "six")]}
            for value, cleanup in edits:
                write(text)
                try:
                    plugin._set_iwd_rank_modifier(value, cleanup_created_rank=cleanup)
                    after = path.read_bytes().decode() if path.exists() else None
                    case["edits"].append({"value": value, "cleanup": cleanup, "after": after})
                    plugin._restore_iwd_rank_modifier(snapshot)
                    case["edits"][-1]["restored"] = path.read_bytes().decode() if path.exists() else None
                except ValueError as error:
                    case["edits"].append({"value": value, "cleanup": cleanup, "error": str(error)})
            cases.append(case)
    return cases


def wifi_targets(plugin):
    policies = ["off", "six_ghz_only", "five_six_no_24", "five_six_only"]
    state = {"original": {"nm_band": "a", "iwd": {"modifier_present": True, "modifier_value": "0.7"}}}
    now = {"modifier_present": True, "modifier_value": "0.01"}
    cases = []
    for current in policies:
        for mode in policies:
            values = plugin._band_policy_targets(current, mode, state, "bg", now)
            iwd = [[value.get("modifier_present", False), value.get("modifier_value", "")] for value in values[1::2]]
            cases.append({"current": current, "mode": mode, "state": state, "band": "bg", "iwd": now,
                          "out": [values[0], iwd[0], values[2], iwd[1]]})
    return cases


def wifi_retryable(plugin):
    good = {"schema": 1, "settings_before": {"band_policy": "off"}, "mutations": {"iwd": {"planned": True}}}
    dropped = {**good, "mutations": {}, "operation": "automatic_high_band_reconnect", "profile_before": {"uuid": "u"},
               "rollback_reconnect_required": True, "rollback_reconnect_uuid": "u"}
    journals = [good, {**good, "schema": 2}, {**good, "settings_before": {}}, {**good, "mutations": {}},
                {**good, "mutations": {"iwd": {"planned": False}}}, {**good, "mutations": []}, dropped,
                {**dropped, "operation": "manual_high_band_reconnect"}, {**dropped, "rollback_reconnect_uuid": "v"},
                {**dropped, "rollback_reconnect_required": False}, {**dropped, "rollback_reconnect_uuid": ""}]
    return [{"journal": journal, "out": plugin._band_policy_rollback_retryable(journal)} for journal in journals]


def main(reference):
    sys.dont_write_bytecode = True
    sys.path[:0] = [str(Path(reference, folder).resolve()) for folder in (".", "tests")]
    vectors = {"app_ids": app_ids(), "safe_texts": safe_texts(), "predecessors": predecessors(),
               "owners": owners(), "battery_modes": battery_modes(), "battery_states": battery_states(),
               "rgb_pure": rgb_pure(), "vibe_pure": vibe_pure(), "display_pure": display_pure(),
               "remap_profiles": remap_profiles(), "remap_actions": remap_actions(),
               "controller_packets": controller_packets(),
               "controller_filters": controller_filters(), "controller_states": controller_states(),
               "tdp_pure": tdp_pure(), "wifi_pure": wifi_pure(),
               "report_scrub": report_scrub(), "report_edid": report_edid(), "report_ec": report_ec(),
               "report_ports": report_ports(), "log_events": log_events()}
    target = Path(__file__).resolve().parents[1] / "backend/src/testdata/vectors.json"
    target.write_text(json.dumps(vectors, indent=1) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main(*sys.argv[1:])
