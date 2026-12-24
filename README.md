<p><img src="docs/banner.png" alt="Legion Go 2 Companion: TDP, fans, RGB, gyro, remapping" width="100%"></p>

<div align="center">

[![Release](https://img.shields.io/github/v/release/Rayekkk/LegionGo2Companion?label=release&style=flat-square&logoColor=white&logo=github&color=C2410C)](https://github.com/Rayekkk/LegionGo2Companion/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/Rayekkk/LegionGo2Companion/total?label=downloads&style=flat-square&logoColor=white&color=15803D&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCIgZmlsbD0iI2ZmZiI%2BPHBhdGggZD0iTTkgMmg2djhoNWwtOCA4LTgtOGg1ek0zIDIwaDE4djJIM3oiLz48L3N2Zz4%3D)](https://github.com/Rayekkk/LegionGo2Companion/releases)
[![Last commit](https://img.shields.io/github/last-commit/Rayekkk/LegionGo2Companion?label=last%20commit&style=flat-square&logoColor=white&logo=git&color=0969DA)](https://github.com/Rayekkk/LegionGo2Companion/commits/main)
[![License](https://img.shields.io/github/license/Rayekkk/LegionGo2Companion?label=license&style=flat-square&logoColor=white&logo=opensourceinitiative&color=9A6700)](LICENSE)<br>
[![Tested on](https://img.shields.io/badge/tested_on-Legion_Go_2-6E40C9?style=flat-square&logoColor=white&logo=lenovo)](#requirements)
[![SteamOS 3.8 or newer](https://img.shields.io/badge/SteamOS-3.8%2B-0E7490?style=flat-square&logoColor=white&logo=steam)](#requirements)

**Hardware controls for the Legion Go 2, in the Steam overlay.** Nine modules for power, cooling, controllers, battery, HDR and Wi-Fi. Use the ones you need and hide the rest. Saved settings keep working while the menu is closed.

[Features](#features) · [Requirements](#requirements) · [Compatibility](#compatibility) · [Installation](#installation) · [Quick start](#quick-start) · [Common problems](#common-problems) · [Documentation](#documentation)

</div>

<p><img src="docs/screenshots/fan-curve-editor.png" alt="Full-screen fan curve editor with the live temperature and fan speed" width="100%"></p>

<table>
<tr>
<td align="center" width="25%"><a href="docs/screenshots/overview.png"><img src="docs/screenshots/overview.png" alt="Hardware controls menu with the status of each module"></a><br><a href="docs/GUIDE.md#using-legion-go-2-companion">All controls</a></td>
<td align="center" width="25%"><a href="docs/screenshots/tdp.png"><img src="docs/screenshots/tdp.png" alt="TDP page with the power presets"></a><br><a href="docs/GUIDE.md#tdp">TDP</a></td>
<td align="center" width="25%"><a href="docs/screenshots/rgb-lighting.png"><img src="docs/screenshots/rgb-lighting.png" alt="Lighting page with effect, hue, saturation and brightness"></a><br><a href="docs/GUIDE.md#lighting">Lighting</a></td>
<td align="center" width="25%"><a href="docs/screenshots/vibration.png"><img src="docs/screenshots/vibration.png" alt="Vibration page with strength, mode and touchpad settings"></a><br><a href="docs/GUIDE.md#vibration">Vibration</a></td>
</tr>
<tr>
<td align="center" width="25%"><a href="docs/screenshots/fan-control.png"><img src="docs/screenshots/fan-control.png" alt="Fan Control page with live readings and the curve"></a><br><a href="docs/GUIDE.md#fan-control">Fan Control</a></td>
<td align="center" width="25%"><a href="docs/screenshots/button-remapper.png"><img src="docs/screenshots/button-remapper.png" alt="Button mapping page for the Desktop and Page buttons"></a><br><a href="docs/GUIDE.md#button-mapping">Button mapping</a></td>
<td align="center" width="25%"><a href="docs/screenshots/gyro-touchpad.png"><img src="docs/screenshots/gyro-touchpad.png" alt="Gyro source, controller test and controller sleep"></a><br><a href="docs/GUIDE.md#gyro--touchpad">Gyro and touchpad</a></td>
<td align="center" width="25%"><a href="docs/screenshots/wifi.png"><img src="docs/screenshots/wifi.png" alt="Wi-Fi page with the band policy"></a><br><a href="docs/GUIDE.md#wi-fi">Wi-Fi</a></td>
</tr>
</table>

The same controls in the Desktop Mode app:

<table>
<tr>
<td align="center" width="50%"><a href="docs/screenshots/desktop-tdp.png"><img src="docs/screenshots/desktop-tdp.png" alt="Desktop app, TDP page with power, CPU and game profiles"></a><br><a href="docs/GUIDE.md#desktop-app">TDP and game profiles</a></td>
<td align="center" width="50%"><a href="docs/screenshots/desktop-fan.png"><img src="docs/screenshots/desktop-fan.png" alt="Desktop app, Fan Control page with the curve editor"></a><br><a href="docs/GUIDE.md#desktop-app">Fan Control</a></td>
</tr>
</table>

## Features

| Module | What you can do |
|---|---|
| **[TDP](docs/GUIDE.md#tdp)** | Choose a power preset or your own limits, adjust CPU Boost and CPU energy preference, and give games their own settings, also separately on battery and charger |
| **[Fan Control](docs/GUIDE.md#fan-control)** | Draw your own 8-point fan curve with touch or controller, and see the measured fan speed and temperature |
| **[Vibration](docs/GUIDE.md#vibration)** | Set handle vibration and touchpad feedback, also per game |
| **[Lighting](docs/GUIDE.md#lighting)** | Set the stick-light effect, colour, brightness and speed, and switch the power-button light |
| **[Button mapping](docs/GUIDE.md#button-mapping)** | Give the Desktop, Page, M1 and M2 buttons your own actions or macros, also for a single game, and choose whether Steam sees a Steam Deck, DualSense Edge or Xbox Elite controller |
| **[Gyro & touchpad](docs/GUIDE.md#gyro--touchpad)** | Choose which controller's gyro Steam uses, test the gyro and touchpad, and set when detached controllers turn off and the mouse sensitivity |
| **[Battery](docs/GUIDE.md#battery)** | Stop charging at about 80%, and see the console and both controller batteries |
| **[Display](docs/GUIDE.md#display)** | Fix the HDR brightness that games read |
| **[Wi-Fi](docs/GUIDE.md#wi-fi)** | Prefer or require the faster 5 and 6 GHz bands |
| **[Controller firmware](docs/GUIDE.md#controller-firmware)** | Install Lenovo's controller updates without Windows (experimental) |

Use the modules you need and hide the rest in **Manage modules**. Saved settings keep working while the menu is closed,
and the same controls are in a [Desktop Mode app](docs/GUIDE.md#desktop-app).

**Safety:** if Fan Control hits an error, it gives the fan back to the firmware. Power limits stay in the firmware's
range unless you turn on **Allow up to 50 W**. Uninstalling hands the hardware back to the system.

## Requirements

| Requirement | Details |
|---|---|
| **Device** | Legion Go 2. Tested on the 83N0 model. Legion Go and Legion Go S are an [early beta](docs/GUIDE.md#compatibility) |
| **System** | SteamOS 3.8 or newer, tested on 3.9.5 and 3.9.10. Display needs 3.9; on 3.8 it only offers the HDR fix |
| **Plugin loader** | The newest stable [Decky Loader](https://decky.xyz) |
| **Extra packages** | None. The Desktop app uses the Qt that comes with SteamOS |

Not checked yet: updating the controllers to a newer firmware (I only reinstalled the current one). The Legion Go and the Legion Go S 83L3 have not been tested at all, and other models only [in part, by their owners](docs/GUIDE.md#what-was-tested).

## Compatibility

| Feature | Legion Go 2 | Legion Go | Legion Go S |
|---|:---:|:---:|:---:|
| TDP & CPU (Boost, EPP) | ✅ | ✅ ¹ | ✅ ¹ |
| Allow up to 50 W | ✅ | ⚠️ ¹ | ➖ |
| Separate battery presets | ✅ | ✅ ¹ | ✅ ¹ |
| Fan Control | ✅ / ⚠️ ² | ❌ | ⚠️ ² |
| Vibration | ✅ | ✅ ³ | ✅ ¹ |
| Lighting (stick lights) | ✅ | ✅ ³ | ✅ ¹ |
| Power-button light | ✅ | ✅ | ✅ |
| Button mapping | ✅ | ➖ | ➖ |
| Gyro & touchpad | ✅ | ✅ ³ | ➖ |
| Controller sleep | ✅ | ✅ ³ | ➖ |
| Mouse sensitivity | ✅ | ✅ ³ | ➖ |
| Battery protection | ✅ | ✅ ¹ | ✅ ¹ |
| Display | ✅ | ➖ | ➖ |
| Wi-Fi band policy | ✅ | ✅ ¹ | ✅ ¹ |
| Controller firmware | ✅ / ⚠️ ² | ❌ | ❌ |
| Desktop app, device report | ✅ | ✅ | ✅ |

✅ supported · ⚠️ beta with a higher risk · ➖ not needed there · ❌ not supported yet

The Legion Go and Legion Go S columns are an early beta: ✅ there means supported, not tested. Only Fan Control on one
Legion Go S 83N6 has been tested, by its owner.

¹ When SteamOS offers what it needs (firmware power limits, Long Life charging, the MT7922 Wi-Fi driver, the Legion Go S
controller driver).
² Tested on the 83N0; a beta on the other Legion Go 2 and Legion Go S models.
³ With the 2025 controller firmware.

Every condition, model and check: [Compatibility in the guide](docs/GUIDE.md#compatibility).

## Installation

Uninstall **LeGoTDP**, **LeGo Vibe Control** and **LeGo2 Brightness Fix** first, if you have them, and restart Decky or the console. Companion pauses all modules while any of them is installed.

### From Rayek's store (recommended)

1. In Gaming Mode, open **Quick Access Menu → Decky → Settings → General**.
2. Set **Store channel** to **Custom** and paste this address:

   ```
   https://decky.rayek.workers.dev
   ```

3. Open Decky's **Store** tab and install **Legion Go 2 Companion**.

Plugins from the official store stay installed, but get no update offers while this channel is selected. To go back, set **Store channel** to **Default**.

### From a ZIP file

1. Download `LegionGo2Companion-<version>.zip` from [Releases](https://github.com/Rayekkk/LegionGo2Companion/releases/latest).
2. In **Decky → Settings → General**, turn on **Developer mode**.
3. Open **Developer**, choose **Install Plugin from ZIP** and select the file.

### Updating and uninstalling

- **Update:** open **About → Check for updates** and choose **Update to &lt;version&gt;**. Nothing is installed without your confirmation.
- **Uninstall:** remove Legion Go 2 Companion in **Decky Settings → Plugins**. It hands the hardware back to the system first. Your settings [stay on the disk](docs/GUIDE.md#uninstalling).

## Quick start

1. Open **Manage modules** and keep the modules you want to use.
2. Open **TDP**, turn on **Enable TDP control** and pick a preset.
3. Open **Fan Control**, check the curve, save any edits and turn on **Enable fan control**.
4. For a game's own settings, start the game first. On **TDP** and **Button mapping** choose **This game**; on **Vibration** turn on **Per-game profile**.

## Common problems

| What you see | What to do |
|---|---|
| All modules are paused | Uninstall the three plugins named under [Installation](#installation), then restart Decky or the console |
| A module is missing | Turn it on in **Manage modules** |
| **Another app controls the fan** | Uninstall the app the page names; turning it off in its own panel is not enough. If it names none, turn on **Enable fan control** |
| The curve is saved, but the fan is on automatic | Turn on **Enable fan control** |
| A game still reads old HDR values | Turn on **Fix HDR brightness in games** and restart the game |

More answers are in the [full guide](docs/GUIDE.md#troubleshooting). Still stuck? [Open an issue](https://github.com/Rayekkk/LegionGo2Companion/issues) with your device, SteamOS version and plugin version. On a Legion Go or Legion Go S, please send a [beta report](docs/GUIDE.md#reporting-a-problem-on-legion-go--go-s-beta).

## Documentation

- [Guide](docs/GUIDE.md): every module and option, the [Desktop app](docs/GUIDE.md#desktop-app),
  [troubleshooting](docs/GUIDE.md#troubleshooting), [what was tested](docs/GUIDE.md#what-was-tested)
- [How it works](docs/GUIDE.md#how-it-works): which system interface each module uses, and the
  [Fan Control internals and limits](docs/GUIDE.md#fan-control-internals-and-limits)
- [Controller firmware](docs/CONTROLLER_FIRMWARE.md), [logging](docs/LOGGING.md), [changelog](CHANGELOG.md)
- [Building from source](docs/GUIDE.md#development)

## AI disclosure

Most of this code was written by AI. What I tested, and what I haven't, is listed under [Requirements](#requirements), and every release is in the [changelog](CHANGELOG.md). I'm an IT engineer, I know what this code does, and I run it on my own hardware. Bugs are on me, not the AI.

## About this project

Released under [GPL-3.0-or-later](LICENSE) with [additional terms](ADDITIONAL-TERMS.md). The logo and banner are not covered by it, see [NOTICE](NOTICE); it also lists other licenses. Thanks to the [people and projects](docs/GUIDE.md#credits) it builds on. Not affiliated with Lenovo.
