# SPDX-License-Identifier: GPL-3.0-or-later
# Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
"""Builds the stand-in consoles and the cases that compare two builds of the backend into tests/diff/fixture/ (not in git).

    python3.14 tests/diff/fixtures.py        on Linux, as the normal user that compares

A case is one of DeckyKit-RS's tools/compare/diff.py. A stand-in /sys, /run, /var/lib and /usr/bin is bound
over the real one, /dev/mem is a plain file, and no name can be looked up: nothing reaches the hardware, the
system bus or the network. The cases read, save settings and are refused. None enables the fan, installs firmware or starts a
Wi-Fi change: those need real processes and devices, and the unit tests cover them.
"""

import json
import os
import shutil
import sys
from pathlib import Path

OUT = Path(__file__).resolve().parent / "fixture"
SANDBOX = f"/tmp/drl-diff-{os.getuid()}"
NAME = "LegionGo2Companion"
IGNORE = [r"\.corrupt-\d{8}T\d{6}Z-[0-9a-f]{6}", r"\.corrupt-\d+", r"\d{4}-\d\d-\d\d[T ]\d\d:\d\d:\d\d[\d:.+Z-]*",
          r"-report-\d{8}-\d{6}"]
IGNORE_KEYS = ["checked_at"]  # the clock since the start of the computer
PPT = ("ppt_pl1_spl", "ppt_pl2_sppt", "ppt_pl3_fppt")
WMI = "class/firmware-attributes/lenovo-wmi-other-0/attributes"
PLUMBER = "/org/shadowblip/InputPlumber/CompositeDevice0"
IMU = ["Accelerometer:Center", "Accelerometer:Left", "Accelerometer:Right",
       "Gyroscope:Center", "Gyroscope:Left", "Gyroscope:Right"]
HOME_WIFI = "11111111-1111-1111-1111-111111111111"
ACTIVE = "/org/freedesktop/NetworkManager/ActiveConnection/1"
PROFILE = """version: 1
kind: DeviceProfile
name: Legion Go 2 Default
mapping:
- name: Desktop
  source_event:
    gamepad:
      button: Keyboard
  target_events:
  - gamepad:
      button: Guide
- name: Page
  source_event:
    gamepad:
      button: QuickAccess2
  target_events:
  - gamepad:
      button: Screenshot
"""

# What a program prints when its arguments end so; anything else fails and is written down as a program that ran.
BUSCTL = {
    "tree org.shadowblip.InputPlumber --list --no-pager": PLUMBER + "\n",
    f"{PLUMBER} org.shadowblip.Input.CompositeDevice Name": json.dumps({"type": "s", "data": "Lenovo Legion Go 2"}),
    f"{PLUMBER} org.shadowblip.Input.CompositeDevice Capabilities": json.dumps(
        {"type": "as", "data": ["Gamepad:Button:Keyboard", "Gamepad:Button:QuickAccess2"]}),
    f"{PLUMBER} org.shadowblip.Input.CompositeDevice FilteredEvents": json.dumps({"type": "as", "data": []}),
    f"{PLUMBER} org.shadowblip.Input.CompositeDevice GetProfileYaml": json.dumps({"type": "s", "data": [PROFILE]}),
    "GetAll s org.shadowblip.Input.CompositeDevice": json.dumps({"type": "a{sv}", "data": [{
        "Name": {"type": "s", "data": "Lenovo Legion Go 2"},
        "FilterableEvents": {"type": "a{sas}", "data": {"hidraw://hidraw7": IMU}},
        "FilteredEvents": {"type": "a{sas}", "data": {}}}]}),
    "GetNameOwner s org.shadowblip.InputPlumber": json.dumps({"type": "s", "data": [":1.7"]}),
    # InputPlumber's process: the answers do not say which it is, and a wrong one would be looked up in /proc
    "GetConnectionUnixProcessID s :1.7": [1, ""],
}
NMCLI = {
    "--version": "nmcli tool, version 1.52.0\n",
    "-t -f DEVICE,TYPE dev status": "wlan0:wifi\nlo:loopback\n",
    "-t -f UUID con show": HOME_WIFI + "\n",
    "-t -f UUID,TYPE con show": HOME_WIFI + ":802-11-wireless\n",
    "-g GENERAL.STATE,GENERAL.CON-UUID device show wlan0": f"100 (connected)\n{HOME_WIFI}\n",
    "-g GENERAL.STATE,GENERAL.CON-UUID,GENERAL.CON-PATH device show wlan0": f"100 (connected)\n{HOME_WIFI}\n{ACTIVE}\n",
}
IW = {
    "dev wlan0 link": "Connected to aa:bb:cc:00:00:05 (on wlan0)\n\tSSID: Home\n\tfreq: 5180.0\n\tsignal: -50 dBm\n",
    "dev wlan0 info": "\tchannel 36 (5180 MHz), width: 80 MHz, center1: 5210 MHz\n",
    "list": "\t\t* 2412 MHz [1] (20.0 dBm)\n\t\t* 5180.0 MHz [36] (20.0 dBm)\n\t\t* 5955 MHz [1] (12.0 dBm)\n",
}
ANSWERS = {
    "busctl": BUSCTL, "nmcli": NMCLI, "iw": IW,
    "systemctl": {"is-active wpa_supplicant": "active\n", "is-active iwd": (3, "inactive\n")},
    "NetworkManager": {"--print-config": "[device]\nwifi.backend=wpa_supplicant\n"},
    "udevadm": {}, "systemd-run": {}, "journalctl": {}, "pacman": {}, "fwupdmgr": {},
    "xprop": {"": [1, ""]},  # no gamescope: asked again and again, so not written down
}
STAND_IN = f"""#!{sys.executable} -IS
import json, os, sys
name, said = os.path.basename(sys.argv[0]), " ".join(sys.argv[1:])
with open("/usr/bin/answers.json") as file:
    known = json.load(file)[name]
answer = next((answer for end, answer in known.items() if said.endswith(end)), None)
if answer is None:
    with open("{SANDBOX}/programs.log", "a") as file:
        file.write(json.dumps([name, *sys.argv[1:]]) + "\\n")
    answer = [1, ""]
code, text = (0, answer) if isinstance(answer, str) else answer
sys.stdout.write(text)
sys.exit(code)
"""


def put(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8", newline="\n")


def leaves(folder: Path, **values) -> None:
    for leaf, value in values.items():
        put(folder / leaf.replace("__", "/"), f"{value}\n")


def link(path: Path, target: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.symlink_to(target)


def programs() -> None:
    """/usr/bin: the stand-ins, and what the comparison itself starts."""
    folder = OUT / "programs"
    folder.mkdir(parents=True)
    for name in ("bash", "sh", "env", "unshare"):
        shutil.copy2(Path("/usr/bin", name).resolve(), folder / name)
    put(folder / "answers.json", json.dumps(ANSWERS, indent=1))
    for name in ANSWERS:
        put(folder / name, STAND_IN)
        (folder / name).chmod(0o755)


def sysfs(name: str, product="83N0", family="Legion Go 8ASP2", board="LNVNB161216", vendor="LENOVO", ceilings=(35, 37, 45),
          pads=True, rings=True) -> None:
    root = OUT / name
    leaves(root / "class/dmi/id", sys_vendor=vendor, product_name=product, product_version=family, product_family=family,
           board_name=board, bios_version="RRCN16WW")
    leaves(root / "class/platform-profile/platform-profile-0", name="lenovo-wmi-gamezone", profile="balanced",
           choices="low-power balanced performance custom")
    for attribute, most in zip(PPT, ceilings):
        leaves(root / WMI / attribute, min_value=5, max_value=most, current_value=20)
    supply = root / "class/power_supply"
    leaves(supply / "ACAD", type="Mains", online=1)
    leaves(supply / "BAT0", type="Battery", scope="System", present=1, status="Charging", capacity=64,
           charge_types="Fast [Standard] Long_Life")
    leaves(root / "class/powercap/intel-rapl:0", name="package-0", energy_uj=1000, max_energy_range_uj=65532610987)
    for index, (sensor, milli) in enumerate((("k10temp", 45000), ("amdgpu", 47000))):
        leaves(root / f"class/hwmon/hwmon{index}", name=sensor, temp1_input=milli)
    for cpu in range(2):
        leaves(root / f"devices/system/cpu/cpufreq/policy{cpu}", boost=1, energy_performance_preference="balance_performance",
               energy_performance_available_preferences="default performance balance_performance balance_power power")
    leaves(root / "class/net/wlan0", address="aa:bb:cc:00:00:01", operstate="up")
    link(root / "class/net/wlan0/device/driver", "/sys/bus/pci/drivers/mt7921e")
    (root / "bus/pci/drivers/mt7921e").mkdir(parents=True)
    for folder in ("class/hidraw", "class/leds", "class/drm", "bus/hid/devices", "bus/usb/devices"):
        (root / folder).mkdir(parents=True, exist_ok=True)
    if not pads:
        return
    port = "devices/pci0000:00/0000:00:08.1/usb3/3-1/3-1:1.2"
    hid = f"{port}/0003:17EF:61EB.0005"
    leaves(root / port, bInterfaceNumber="02")
    leaves(root / hid, uevent="HID_ID=0003:000017EF:000061EB\nHID_NAME=Legion", hardware_generation=2, rumble_intensity="medium",
           rumble_intensity_index="off low medium high", touchpad__vibration_intensity="medium",
           touchpad__vibration_intensity_index="off low medium high", touchpad__vibration_enabled="true",
           touchpad__vibration_enabled_index="true false")
    for side in ("left", "right"):
        leaves(root / hid / f"{side}_handle", imu_bypass_enabled="false", imu_bypass_enabled_index="false true",
               auto_sleep_time=10, rumble_mode="fps", rumble_mode_index="fps racing standard spg rpg")
    (root / "bus/hid/drivers/hid-lenovo-go").mkdir(parents=True)
    link(root / hid / "driver", "/sys/bus/hid/drivers/hid-lenovo-go")
    for path in ("bus/hid/devices", "bus/hid/drivers/hid-lenovo-go"):
        link(root / path / "0003:17EF:61EB.0005", f"/sys/{hid}")
    leaves(root / "class/hidraw/hidraw7", dev="240:7")
    link(root / "class/hidraw/hidraw7/device", f"/sys/{hid}")
    if rings:
        led = f"{hid}/leds/go:rgb:joystick_rings"
        leaves(root / led, enabled="true", enabled_index="true false", profile=1, profile_range="1-3", mode="custom",
               mode_index="dynamic custom", effect="monocolor", effect_index="monocolor breathe chroma rainbow", brightness=80,
               max_brightness=100, multi_intensity="128 64 32", multi_index="red green blue", multi_max_intensity="255 255 255",
               speed=40, speed_range="0-100")
        link(root / led / "device", f"/sys/{hid}")
        link(root / "class/leds/go:rgb:joystick_rings", f"/sys/{led}")


def home(name: str, **files) -> str:
    """A user's home with these settings files; a value that is no text becomes JSON as 2.5.0 wrote it."""
    folder = OUT / name / "homebrew/settings" / NAME
    for leaf, value in files.items():
        put(folder / f"{leaf}_settings.json", value if isinstance(value, str) else json.dumps(value, indent=4))
    return name


def calls(*steps) -> list:
    """A step is a call's name, or a tuple of its name and arguments."""
    return [{"call": step} if isinstance(step, str) else {"call": step[0], "args": list(step[1:])} for step in steps]


# 14 s: the first look at InputPlumber comes 12 s after the start, and it must not fall into the end of a case.
def case(name: str, steps: list, sysfs: str = "go2", of: str = "", root: bool = True, settle: float = 14) -> None:
    mounts = {"/sys": sysfs, "/run": "empty", "/var/lib": "empty", "/etc/passwd": "passwd", "/etc/resolv.conf": "resolv.conf", "/dev/mem": "mem",
              "/usr/bin": "programs"}  # last: it hides mount
    put(OUT / f"{name}.json", json.dumps({
        "name": NAME, "root": root, "symlinks": True, "mounts": mounts, "env": {"DECKY_USER": "deck"},
        "ignore": IGNORE, "ignore_keys": IGNORE_KEYS, "steps": ([{"sleep": settle}] if settle else []) + steps,
        **({"home": of} if of else {})}, indent=1) + "\n")


READS = calls(
    "get_version", "is_ready", "get_settings", "get_caps", "get_power_source", "get_tdp_info", "get_extras_unlocked",
    "get_cpu_power_controls", ("get_cpu_power_controls", "250900", True), "list_game_profiles", ("get_game_profile", "250900"),
    "fan_get_state", "vibe_is_ready", "vibe_get_capabilities", "vibe_get_settings", "vibe_get_driver_status",
    "display_get_state", "wifi_get_status", "rgb_get_status", "remap_get_status", "battery_get_status",
    "battery_get_controller_levels", "controller_get_status", "firmware_get_status")
# What a console without the hardware, or a module that is off, has to refuse.
CHANGES = calls(
    ("apply_tdp", 15000, 20000, 25000), ("set_cpu_boost", False), ("set_epp", "power"), ("fan_save_unit", "percent", 0),
    ("vibe_set_intensity", 1), "vibe_reapply", ("display_set_edid_fix", False), ("rgb_set_color", 120, 50),
    ("rgb_set_power_led", False), ("remap_set_action", "desktop", "steam"), ("battery_set_enabled", True),
    ("controller_set_gyro_source", "left"), ("controller_set_sleep_time", 15), "firmware_check", ("firmware_install", "x"))
CURVE = [[0, 0], [35, 0], [45, 1500], [55, 1900], [65, 2500], [75, 3300], [85, 4200], [100, 4800]]
ODD_IDS = ["", "0", 250900, "a b", "../x", None, True, 1.5, "a" * 65]

# Every setting away from its default, as 2.5.0 saved it.
SAVED = {
    "module": {"modules": {name: {"enabled": True} for name in
                           ("tdp", "fan", "vibration", "display", "wifi", "rgb", "remap", "battery", "controller")}},
    "tdp": {"settings": {"spl": 12000, "sppt": 20000, "fppt": 25000, "active_spl": 12000, "active_sppt": 20000,
                         "active_fppt": 25000, "active_preset": "custom", "enabled": True, "extras_unlocked": False,
                         "advanced_tdp_control": True, "separate_battery_presets": True, "cpu_boost_enabled": False,
                         "epp": "balance_power"},
            "game_profiles": {"250900": {"spl": 8000, "sppt": 15000, "fppt": 20000, "preset": "silent",
                                         "cpu_boost_enabled": True, "epp": "power", "ac_separate": True, "ac_spl": 20000,
                                         "ac_sppt": 32000, "ac_fppt": 35000, "ac_preset": "performance",
                                         "ac_cpu_boost_enabled": None, "ac_epp": "performance"}},
            "inactive_game_profiles": {"400": {"spl": 16000, "sppt": 25000, "fppt": 30000, "preset": "balanced"}},
            "baseline": {"platform_profile": "balanced", "cpu_boost_enabled": True, "epp": "balance_performance"}},
    "fan": {"state": {"schema": 4, "enabled": False, "revision": 7, "display_unit": "percent", "global_curve": CURVE,
                      "presets": {"performance": CURVE}, "assign_tdp_presets": True}},
    "vibration": {"game_profiles": {
        "0": {"overwrite": False, "settings": {"level": 1, "mode": 2, "touchpadIntensity": 3, "touchpadEnabled": False}},
        "250900": {"overwrite": True, "name": "Hades", "settings": {"level": 3, "mode": 1, "touchpadIntensity": 0,
                                                                    "touchpadEnabled": True}}},
        "baseline": {"rumble_intensity": "medium", "left_handle/rumble_mode": "fps", "right_handle/rumble_mode": "fps",
                     "touchpad/vibration_intensity": "medium", "touchpad/vibration_enabled": "true"}},
    "display": {"edid_fix": False},
    "wifi": {"driver": "mt7921e", "device_family": "legion_go_2", "device_label": "Legion Go 2", "band_policy": "off",
             "band_policy_state": {}, "last_applied": 0},
    "rgb": {"state": {"schema_version": 1, "configured": True, "control_enabled": True, "rings_enabled": True,
                      "effect": "breathe", "hue": 30, "saturation": 80, "brightness": 25, "speed": 70,
                      "original_rgb": {"profile": 1, "mode": "custom", "effect": "monocolor", "brightness": 80,
                                       "brightness_max": 100, "rgb": [128, 64, 32], "rgb_max": [255, 255, 255], "speed": 40,
                                       "enabled": True},
                      "power_led_managed": False, "power_led_enabled": True, "power_led_original_enabled": None,
                      "pending": None}},
    "remap": {"state": {"enabled": False, "desktop_action": "steam", "page_action": "screenshot", "baseline_profile": "",
                        "previous_actions": None}},
    "battery": {"state": {"schema_version": 1, "managed": True, "requested_enabled": True, "baseline": "Standard",
                          "normal_mode": "Standard", "last_applied": "Long_Life"}},
    "controller": {"state": {"gyro_source": "system", "ownership": None}, "sleep_minutes": 30},
}


def every_module(change) -> dict:
    return {module: change(json.loads(json.dumps(saved))) for module, saved in SAVED.items()}


def main() -> None:
    shutil.rmtree(OUT, ignore_errors=True)
    programs()
    (OUT / "empty").mkdir()
    put(OUT / "mem", "")
    put(OUT / "passwd", f"root:x:0:0::/root:/bin/bash\ndeck:x:{os.getuid()}:{os.getgid()}::{SANDBOX}/home:/bin/bash\n")
    put(OUT / "resolv.conf", "nameserver 127.0.0.1\n")
    sysfs("go2")
    sysfs("go2-z2", product="83N1", family="Legion Go 8AHP2", board="LNVNB161216", pads=False)
    sysfs("go1", product="83E1", family="Legion Go 8APU1", board="LNVNB161216", ceilings=(30, 32, 41))
    sysfs("gos", product="83N6", family="Legion Go S 8ARP1", board="LNVNB161216", ceilings=(40, 43, 53), pads=False)
    sysfs("other", product="AYANEO 3", family="", board="", vendor="AYANEO", pads=False)

    case("reads", READS)
    for console in ("go2-z2", "go1", "gos", "other"):
        case(f"console-{console}", READS + CHANGES + READS, console)
    case("while-starting", calls("get_version", "is_ready", ("set_epp", "power"), "get_settings"), settle=0)

    case("tdp", calls(
        ("apply_tdp", 15000, 20000, 25000), ("apply_tdp", 8000, 15000, 20000, "", "silent"), "get_settings",
        ("apply_tdp", 30000, 10000, 5000), ("apply_tdp", 1, 90000, 90000), ("apply_tdp", 99, "x", None),
        ("apply_tdp", 15000, 20000, 25000, "", "", "250900"), ("set_epp", "power"), ("set_epp", "nonsense"), ("set_epp", 128),
        ("set_epp", None), ("set_cpu_boost", False), ("set_cpu_boost", "no"), ("set_cpu_boost", None),
        ("set_separate_battery_presets", True), "get_settings", ("set_separate_battery_presets", 1),
        ("set_advanced_tdp_control", False), "get_caps", ("set_advanced_tdp_control", True), ("set_panel_active", True),
        ("set_panel_active", "x"), ("set_panel_active", False),  # an open one gets timed events
        "reapply", "get_settings", "get_cpu_power_controls", ("set_plugin_enabled", False),
        ("apply_tdp", 15000, 20000, 25000), "get_settings", ("set_plugin_enabled", "x"), ("set_plugin_enabled", True),
        "get_settings", ("set_extras_unlocked", "x"), ("set_extras_unlocked", True), "get_extras_unlocked", "get_caps"))
    case("tdp-games", calls(
        ("set_active_app", "250900"), ("get_game_profile", "250900"), ("set_epp", "performance", "250900", False, "250900"),
        ("get_game_profile", "250900"), ("apply_tdp", 10000, 15000, 20000, "250900", "custom", "250900"),
        ("set_game_ac_profile", "250900", 20000, 32000, 35000, True, "performance"),
        ("get_cpu_power_controls", "250900", True), ("set_cpu_boost", False, "250900", True), "get_settings",
        ("apply_tdp", 9000, 15000, 20000, "400", "", None, True), ("set_epp", "power", "400", False, None, True),
        ("set_game_ac_profile", "400", 1, "x", None, True), ("set_game_ac_profile", "400", 9000, 9000, 9000, False, "", True),
        "list_game_profiles", ("set_game_profile_active", "400", False), ("get_game_profile", "400"),
        ("set_game_profile_active", "400", True), ("set_game_profile_active", "77", True),
        ("set_game_profile_active", "a b", True), ("set_active_app", ""), "get_settings", ("delete_game_profile", "250900"),
        ("delete_game_profile", "250900"), "list_game_profiles"))
    case("odd-app-ids", calls(*((name, value) for value in ODD_IDS for name in
                                ("get_game_profile", "get_cpu_power_controls", "delete_game_profile", "set_active_app",
                                 "vibe_set_active_app"))) + calls(
        *(("set_game_profile_active", value, True) for value in ODD_IDS),
        *(("vibe_set_profile_overwrite", value, True) for value in ODD_IDS), "list_game_profiles", "vibe_get_settings"))
    case("fan-settings", calls(
        "fan_get_state", ("fan_save_curve", "global", CURVE, 0), ("fan_save_curve", "global", CURVE, 0),
        ("fan_save_curve", "global", [[0, 5]] * 8, 1), ("fan_save_curve", "global", CURVE[:7], 1),
        ("fan_save_curve", "nope", CURVE, 1), ("fan_save_curve", "silent", CURVE, 1), ("fan_save_unit", "percent", 2),
        ("fan_save_unit", "furlongs", 3), ("fan_save_unit", "rpm", "3"), ("fan_save_assignment_mode", True, 3),
        ("fan_save_assignment_mode", "yes", 4), ("fan_save_curve", "max", CURVE, 4), ("fan_set_enabled", "x"),
        ("fan_set_enabled", False), "fan_get_state"))
    case("vibration", calls(
        ("vibe_set_intensity", 1), ("vibe_set_intensity", 9), ("vibe_set_intensity", "x"), ("vibe_set_rumble_mode", 3),
        ("vibe_set_rumble_mode", 9), ("vibe_set_rumble_mode", None), ("vibe_set_touchpad_intensity", 0),
        ("vibe_set_touchpad_enabled", False), ("vibe_set_touchpad_enabled", "x"), "vibe_get_settings",
        ("vibe_set_active_app", "250900"), ("vibe_set_profile_overwrite", "250900", True, "Hades"),
        ("vibe_set_intensity", 3, "250900", "250900"), ("vibe_set_intensity", 2, "400"), "vibe_get_settings",
        ("vibe_set_profile_overwrite", "250900", False), "vibe_get_settings", ("vibe_set_active_app", ""), "vibe_reapply",
        "vibe_reset_to_default", "vibe_get_settings", ("vibe_test_vibration", "x")))
    case("rings", calls(
        ("rgb_set_control_enabled", True), "rgb_get_status", ("rgb_set_color", 120, 50), ("rgb_set_color", 999, -5),
        ("rgb_set_color", "x", 50), ("rgb_set_brightness", 10), ("rgb_set_brightness", 500), ("rgb_set_brightness", None),
        ("rgb_set_effect", "rainbow"), ("rgb_set_effect", "disco"), ("rgb_set_speed", 90), ("rgb_set_speed", [1]),
        ("rgb_set_rings_enabled", False), ("rgb_set_rings_enabled", True), ("rgb_set_power_led", False), "rgb_get_status",
        "rgb_restore_original", "rgb_get_status", ("rgb_set_control_enabled", "x"), ("rgb_set_color", 1, 1)))
    case("buttons-battery-pads", calls(
        ("remap_set_action", "desktop", "steam"), ("remap_set_enabled", True), ("remap_set_action", "desktop", "steam"),
        ("remap_set_action", "page", "nonsense"), ("remap_set_action", "nope", "steam"), ("remap_set_enabled", "x"),
        "remap_get_status", "remap_restore_defaults", "remap_get_status", ("battery_set_enabled", True), "battery_get_status",
        ("battery_set_enabled", False), ("battery_set_enabled", "x"), "battery_reset_charging_mode", "battery_get_status",
        "battery_release_control", "battery_get_status", ("controller_set_sleep_time", 45), ("controller_set_sleep_time", 7),
        ("controller_set_sleep_time", None), "controller_get_status", ("controller_set_gyro_source", "sideways"),
        ("controller_set_gyro_source", "left"), "controller_get_status", "controller_release_control",
        ("controller_get_diagnostics", "x"), ("controller_stop_diagnostics", "x"), "controller_get_status"))
    case("display-wifi-refusals", calls(
        ("display_set_edid_fix", False), "display_get_state", ("display_set_edid_fix", "x"), ("display_set_edid_fix", True),
        ("wifi_set_band_policy", "nonsense"), ("wifi_set_band_policy", None), ("wifi_set_band_policy", "off"),
        ("wifi_set_band_policy", "six_ghz_only"), ("wifi_rescan_and_reconnect", "nonsense"), "wifi_get_status",
        ("firmware_install", ""), ("updates_download", ""), ("updates_download", 5), "firmware_get_status"))
    case("wrong-arguments", calls(
        ("get_version", 1), "set_epp", "apply_tdp", ("modules_set_enabled", "tdp"), ("modules_set_enabled", "nope", False),
        ("modules_set_enabled", "tdp", "x"), ("modules_set_enabled", None, None), ("fan_set_enabled",), "rgb_set_color",
        ("remap_set_action", "desktop"), ("get_game_profile", {}), "nothing"))
    names = [name for name in SAVED if name != "module"]
    case("modules-off-and-on", calls(*((("modules_set_enabled", name, False)) for name in names)) + READS + CHANGES +
         calls(*((("modules_set_enabled", name, True)) for name in names)) + READS, of=home("home-2-5", **SAVED))

    case("update-from-2-5", READS, of="home-2-5")
    case("unload-and-uninstall", READS[:1] + [{"lifecycle": "unload"}, {"lifecycle": "uninstall"}], of="home-2-5")
    case("other-keys", READS, of=home("home-other-keys", **every_module(
        lambda saved: {**{key: {**value, "later": [1]} if isinstance(value, dict) else value for key, value in saved.items()},
                       "schema_version": 9})))
    case("numbers-as-text", READS, of=home("home-text", **every_module(as_text)))
    case("fractions", READS, of=home("home-fractions", **every_module(as_fractions)))
    case("wrong-types", READS + CHANGES, of=home("home-types", **every_module(lambda saved: dict.fromkeys(saved, "x"))))
    case("damaged", READS + CHANGES, of=home("home-damaged", module="", tdp='{"settings": {"spl": 12', fan="[]", vibration="null",
                                             display="{broken", wifi="\0", rgb="{}}", remap="[1]", battery="", controller="7"))
    case("only-the-last-good", READS, of=last_good())
    case("one-damaged-choice", READS, of=home("home-choice", module={"modules": {
        "tdp": {"enabled": False}, "fan": "x", "vibration": {"enabled": "no"}, "display": {"enabled": True, "error": 5},
        "wifi": {}, "nope": {"enabled": False}}}))
    case("report", calls("save_device_report"), root=False)


def as_text(value):
    """Numbers as Python's int() reads them from text."""
    if isinstance(value, dict):
        return {key: as_text(item) for key, item in value.items()}
    if isinstance(value, list):
        return [as_text(item) for item in value]
    return f" {value:_} " if type(value) is int else value


def as_fractions(value):
    if isinstance(value, dict):
        return {key: as_fractions(item) for key, item in value.items()}
    if isinstance(value, list):
        return [as_fractions(item) for item in value]
    return float(value) if type(value) is int else value


def last_good() -> str:
    """The files are damaged and their copies are not."""
    name = home("home-last-good", **dict.fromkeys(SAVED, "{broken"))
    for module, saved in SAVED.items():
        put(OUT / name / f"homebrew/settings/{NAME}/{module}_settings.json.last-good", json.dumps(saved, indent=4))
    return name


if __name__ == "__main__":
    main()
