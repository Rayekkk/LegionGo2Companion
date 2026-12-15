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

    return {"normalise": normalise, "snapshots": snapshots, "states": states, "seeds": seeds, "dsdt": dsdt_cases}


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


def remap_pure():
    import support  # noqa: F401
    import remap_backend as r

    sample_yaml = (
        "version: 1\n"
        "kind: DeviceProfile\n"
        "name: Legion Go 2\n"
        "mapping:\n"
        "  - name: Desktop\n"
        "    source_event:\n"
        "      gamepad:\n"
        "        button: Keyboard\n"
        "    target_events:\n"
        "      - gamepad:\n"
        "          button: Guide\n"
    )
    return {
        "profile_name": r._profile_name(sample_yaml),
        "valid_profile": r._valid_profile(sample_yaml),
        "invalid_profile": r._valid_profile("just: text\n"),
        "expected_steam": r._expected_mapping({}, "desktop", "steam"),
        "expected_screenshot": r._expected_mapping({}, "page", "screenshot"),
    }


def controller_pure():
    import support  # noqa: F401
    import controller_backend as c

    phys_ok = bytes([0x01] * 64)
    virt_ok = bytes([0x02] * 32)
    return {
        "desired_filters": {
            src: sorted(c._desired_filters(src))
            for src in ("combined", "left", "right")
        },
        "physical_empty": c.parse_physical_report(b""),
        "physical_sample": c.parse_physical_report(phys_ok),
        "virtual_empty": c.parse_virtual_report(b""),
        "virtual_sample": c.parse_virtual_report(virt_ok),
    }


def tdp_pure():
    import support  # noqa: F401
    import tdp_backend as t

    clamp_cases = [
        {"args": [20000, 15000, 10000, [35000, 40000, 45000]],
         "out": list(t._clamp_triplet(20000, 15000, 10000, (35000, 40000, 45000)))},
        {"args": [1000, 60000, 70000, [35000, 40000, 45000]],
         "out": list(t._clamp_triplet(1000, 60000, 70000, (35000, 40000, 45000)))},
        {"args": [18000, 25000, 30000, [35000, 40000, 45000]],
         "out": list(t._clamp_triplet(18000, 25000, 30000, (35000, 40000, 45000)))},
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
    return {
        "clamp": clamp_cases,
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
    }


def main(reference):
    sys.dont_write_bytecode = True
    sys.path[:0] = [str(Path(reference, folder).resolve()) for folder in (".", "tests")]
    vectors = {"app_ids": app_ids(), "safe_texts": safe_texts(), "predecessors": predecessors(),
               "owners": owners(), "battery_modes": battery_modes(), "battery_states": battery_states(),
               "rgb_pure": rgb_pure(), "vibe_pure": vibe_pure(), "display_pure": display_pure(),
               "remap_pure": remap_pure(), "controller_pure": controller_pure(),
               "tdp_pure": tdp_pure(), "wifi_pure": wifi_pure()}
    target = Path(__file__).resolve().parents[1] / "backend/src/testdata/vectors.json"
    target.write_text(json.dumps(vectors, indent=1) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main(*sys.argv[1:])
