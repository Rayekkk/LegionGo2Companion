# Legion Go 2 Companion guide

Everything that does not fit in the [README](../README.md). New here? Start with [Installation](../README.md#installation) and [Quick start](../README.md#quick-start).

**Use it:** [Every module](#using-legion-go-2-companion) · [Desktop app](#desktop-app) · [Troubleshooting](#troubleshooting) · [Updates](#updates)<br>
**Go deeper:** [Compatibility](#compatibility) · [What was tested](#what-was-tested) · [How it works](#how-it-works) · [Development](#development) · [Credits](#credits)

## Using Legion Go 2 Companion

Legion Go 2 Companion combines nine hardware modules in one Decky plugin. Use the
controls you need, hide the rest, and keep separate power and vibration settings for
your games. Saved profiles keep working while the menu is closed. In Desktop Mode the
same controls are also available as a native [Desktop app](#desktop-app).

| Module | What you can do |
|---|---|
| [TDP](#tdp) | Choose a power preset or your own limits, adjust CPU Boost and CPU energy preference, and give games their own settings, also separately on battery and charger |
| [Fan Control](#fan-control) | Draw your own fan curve with touch or controller and see the measured fan speed and temperature |
| [Vibration](#vibration) | Set handle vibration and touchpad feedback, also per game |
| [Lighting](#lighting) | Set the stick-light effect, colour, brightness and speed, and switch the power-button light |
| [Button mapping](#button-mapping) | Give the Desktop, Page, M1 and M2 buttons your own actions or macros, also for a single game |
| [Controller](#controller) | Choose which controller Steam sees and whose gyro it uses, set when the detached controllers turn off and the mouse sensitivity, and test the gyro and touchpad |
| [Controller firmware](#controller-firmware) | Update the controllers and their receiver with Lenovo's firmware (experimental) |
| [Battery](#battery) | Limit charging to about 80% and see the console and both controller batteries |
| [Display](#display) | Fix the HDR brightness games read |
| [Wi-Fi](#wi-fi) | Prefer or require the faster 5/6 GHz bands |

**Hardware controls** shows a short status for each module. Select a row to open its page and use
**‹ All Controls** or **B** to go back. **L1** and **R1** switch between module pages.

<a href="screenshots/overview.png"><img src="screenshots/overview.png" alt="Hardware controls menu with module status summaries" width="360"></a>

The overview keeps the last received summaries when reopened. A note about old data means a
fresh status could not be confirmed yet. Dropdown selections keep you on the current page.
Click a screenshot in this guide to open it at full size.

Results appear as short notifications. If something fails, the reason stays under that control.
**Show details** at the end of the TDP, Vibration, Controller test, Battery, Display and Wi-Fi pages
has the technical facts. Your settings stay saved across reboots and come back after sleep.
Fan Control resumes your curve after startup and sleep, but stays off after a detected fault until
you turn it on again. Each page explains when a control is unavailable on your console.

### Manage modules

Turn a module off to stop its work, give its hardware back to the system and hide its page. The console's previous
settings usually return: with **Battery** off, for example, the previous charging mode returns. Your choices are kept for
when you turn the module on again. Controller firmware updates stay in the menu with **Controller** off.

<a href="screenshots/manage-modules.png"><img src="screenshots/manage-modules.png" alt="Manage modules switches in the Steam overlay" width="360"></a>

<details>
<summary><b>What each module restores when turned off</b></summary>

This differs from turning off a single setting: for example, **Stick lights** can stay off
while lighting control stays active to keep them off after wake.

| Module | When turned off |
|---|---|
| TDP | Restores the platform profile, CPU Boost and EPP found before Companion first changed them; without them, Balanced, Boost on and `balance_performance` |
| Fan Control | Returns the fan to firmware automatic. Curves, assignments and units are kept; turned on again, the module resumes Fan Control if it was on, but not after an error turned it off |
| Vibration | Restores the vibration settings found before Companion first changed them, otherwise the driver defaults; on the Legion Go S the values Companion set stay, as they cannot be read |
| Lighting, Button mapping, Battery | Restores the previous state for controls Companion still manages |
| Controller | Steam sees a Steam Deck controller again and the previous gyro source returns; sleep time and mouse sensitivity stay at their current values |
| Wi-Fi | Restores the configuration Companion changed; Wi-Fi may briefly reconnect |
| Display | Restores the original EDID copy, so games read the panel's own values again |

If cleanup cannot finish, the module stays blocked and offers **Retry &lt;module&gt; cleanup**.
A module that could not start offers **Retry &lt;module&gt; start**. Unfinished cleanup is
retried on startup.

</details>

### TDP

Turn on **Enable TDP control**, then pick a preset. The line under the switch shows what runs
now (Global or the game, the preset, the power limit and the live APU power).

<a href="screenshots/tdp.png"><img src="screenshots/tdp.png" alt="TDP preset buttons and power status" width="360"></a>

| Preset | Sustained | Slow boost | Fast boost |
|---|---|---|---|
| Silent | 8 W | 15 W | 20 W |
| Balanced | 16 W | 25 W | 30 W |
| Performance | 20 W | 32 W | 35 W |
| Maximum | 35 W | 37 W | 45 W |

- While TDP control is on, Companion's limits replace Steam's TDP slider and the console's power mode: a change
  made there lasts a few seconds.
- A preset applies and saves as soon as you press it.
- **Custom** opens sliders for your own limits; press **Apply** to use them.
- **Settings for &lt;game&gt;** (while a game runs) chooses **Global**, **This game**, or
  **This game + charger** for different settings on battery and on charger.
- **CPU Boost** turns turbo frequencies on or off. **CPU energy preference** leans towards
  CPU speed (left) or leaves more power for the GPU (right).

> [!WARNING]
> **Allow up to 50 W** (under **More**) raises the boost limits beyond Lenovo's normal range.
> Sustained power stays at the firmware's limit (35 W on the Legion Go 2); the processor does not
> accept more. The console gets hotter and louder and the battery drains faster. It downloads and verifies the `ryzenadj`
> helper from GitHub the first time you turn it on, and keeps it across updates.

<details>
<summary><b>Custom limits, boosts and game profiles in detail</b></summary>

Sustained power (SPL) is the main limit; slow and fast boost (SPPT and FPPT) allow more power
for slower and shorter bursts. These are APU limits, not the whole console's consumption.

Custom limits are a draft: the section title shows **· unsaved** until you press **Apply**
(**Apply for &lt;game&gt;** or **Apply for &lt;game&gt; on charger**, depending on what you edit).
Picking a preset drops an unsaved draft. So does a change of the game in Decky; the Desktop app keeps the draft until
you apply or discard it. After its game closed it can only be discarded, and the page then shows Global.
The limits you applied last in Custom are remembered while a preset runs, separately for Global, each game and
its charger settings: choose **Custom** again and the sliders start from them, unsaved until you press **Apply**.

**Separate boost limits** (under **More**) is on by default and shows all three limits. Turn it
off for one **Sustained power** slider: normally 5–35 W, with slow boost following at +10 W up
to 37 W and fast boost at +15 W up to 45 W. The available range is checked against your
firmware. **Show details** lists the limits now in effect.

With **This game + charger**, **Edit settings for** picks **Battery** or **Charger**; it starts on
the power source in use now. The charger decides which settings run; editing the other one
saves it for later. Choosing **Global** keeps the game's own settings unused; choose
**This game** again to bring them back. **Delete profile for &lt;game&gt;** removes them after a
confirmation. A game's own settings start as a copy of the global ones; older profiles without
CPU settings use the global CPU choices until edited.

Newer kernels show **CPU energy preference** as a 0–100% slider in 10% steps; older kernels show
named preferences, including **System default** when available. CPU changes apply and save at
once for the settings chosen above.

**Separate battery presets** (under **More**, off by default) makes Silent, Balanced and
Performance use the lower limits the firmware sets on battery, and their usual values on the
charger; Maximum and Custom are unchanged. Off, the presets use the charger values on battery too.

**Allow up to 50 W** raises only the range of **Custom**: raise the boost sliders there and press **Apply**.
Turning it off lowers every saved boost above the standard limits for good, in Global and in all game
profiles.

While TDP control is off, a game's own CPU settings are paused too and the game uses the global ones. If
the console refuses the limits several times, the line under the switch says **not held by the firmware**. If the helper is
unavailable, the normal range and your profiles stay available; use **Retry helper download**
when offered. If status or a profile could not load, use **Try again** or **Retry profile**.

</details>

### Fan Control

Fan Control starts with the **Balanced** curve and stays off until you turn it on.

<a href="screenshots/fan-control.png"><img src="screenshots/fan-control.png" alt="Fan Control readings, enable switch and fan curve" width="360"></a>

1. Check the curve. If you change it, press **Save global curve**; the button shows while there is something to save.
2. Turn on **Enable fan control**. Turn it off at any time to return to the fan's automatic mode.

The graph has **8 points from 0 to 100°C**. Drag a point, or focus the graph and use the controller:

| Control | Action |
|---|---|
| A | Start editing points |
| LB / RB | Select the previous / next point |
| D-pad left / right | Change the temperature by 1°C |
| D-pad up / down | Change the speed by the selected step |
| B | Done (finish editing) |

**Starting curve** offers **Silent**, **Balanced** and **Aggressive** as starting points to edit.
**Full screen curve editor** gives you more room. There, and on the page of the Desktop app, **Same speed at every
temperature** sets every point to the speed of the selected point, at least 1500 RPM. It changes only the curve on the
screen until you save it, and the 100°C point still can't go below 2000 RPM.

<a href="screenshots/fan-curve-editor.png"><img src="screenshots/fan-curve-editor.png" alt="Full-screen fan curve editor with temperature and measured speed" width="760"></a>

<details>
<summary><b>Curve rules, readings and units</b></summary>

Move the first seven points freely; the last stays at **100°C** and only its speed changes,
never below **2000 RPM**. At 100°C the fan runs at full speed whatever the curve says.
Temperatures stay in order and speeds can only stay equal or rise with temperature; the
editor stops a point from crossing its neighbours. Positive speeds below 1500 RPM are
skipped; **0 RPM** requests a real stop. A fan that started from a stop keeps its lowest speed until
it has run for a minute and the temperature is 5 °C below where it started, so it does not keep
switching on and off.

**Speed edit step**, in **Settings** at the bottom of the page, starts at 100 RPM. **Discard changes** returns to the saved curve. Unsaved
drafts are kept while you switch curves or open the full-screen editor; leaving the
page asks before it drops them. The Desktop app keeps one draft and asks before you switch curves. Saving while Fan Control is off does not start it; when it is on, saving the
active curve updates the fan at once. Templates are Companion's starting points, not Lenovo
firmware profiles.

The page shows the **measured fan speed**, separately from the requested curve, also in
automatic mode. **APU** means the higher of **CPU Tctl and GPU edge**. Missing or stale readings
show a dash. **Show fan speed as percentage** (in **Settings**) changes the unit everywhere;
**100% means 4800 RPM**, the tested ceiling.

</details>

<details>
<summary><b>Different curves per TDP preset</b></summary>

The global curve is used unless **Settings → Assign curves to TDP presets** is on. Turn it on
to choose **Global**, **Silent**, **Balanced**, **Performance**, **Maximum** or **Custom** in
**Curve**, edit points and use **Assign curve to &lt;preset&gt;**. Selecting a row only chooses
what you edit; with an assignment running, the page opens on that curve. The assignments work only while
**Enable TDP control** is on. An unassigned preset uses the global curve; **Use global curve for
&lt;preset&gt;** removes an assignment. Assignments follow **Companion's TDP presets**, including
those chosen by game and charger profiles, **not SteamOS's own Performance profiles**.
Turning assignments off keeps saved curves and uses only the global curve.

</details>

<details>
<summary><b>What happens on sleep, restarts and errors</b></summary>

Once enabled, your curve keeps running across Gaming and Desktop Mode. Sleep, shutdown and
plugin restarts briefly return the fan to automatic; the page shows **Starting your curve…**
or **Paused, resuming automatically** until the curve is active again.

A short internal error (a slow sensor read or a momentary EC access error) restarts the
controller up to three times in ten minutes before Fan Control turns itself off with the
reason. Hardware evidence, such as a stalled fan, another program's fan override or a failed
readback, turns it off at once. The reason stays on the page, also after a restart, until you turn
Fan Control on again. If the page says **Another app controls the fan**,
**Returning fan to automatic…** or **Turned off after an error**, see
[Troubleshooting](#troubleshooting). The technical background is in
[Fan Control internals](#fan-control-internals-and-limits).

</details>

### Vibration

Set **Vibration strength** for both handles (Off, Low, Medium, High) and a **Vibration mode**
pattern (for example FPS, Racing, Standard, SPG or RPG). **Touchpad vibration** and
**Touchpad strength** are separate. **Test vibration** plays a short buzz. A new installation starts from the
values the controllers already have. One controller that is awake is enough; the other one
follows when it wakes. On the Legion Go S (beta) only **Vibration strength** and **Touchpad vibration** are offered; the controller cannot
report them, so the page shows what Companion set. Companion sends that controller only the settings
you change here, so the values from Legion Space stay for the others.

<a href="screenshots/vibration.png"><img src="screenshots/vibration.png" alt="Vibration mode and touchpad feedback controls" width="360"></a>

Changes save automatically. **Settings for &lt;game&gt;** (while a game runs) chooses **Global** or **This game**. The game's
own settings apply whenever it starts; **Global** keeps them for later.

<details>
<summary><b>More vibration options</b></summary>

- **Restore defaults** sets the selected global or game profile to Medium strength, the FPS mode and the
  touchpad on Medium.
- **Show details** shows the controller driver and its endpoints.
- **Try again** reloads the settings after a load failure.

The available modes come from the controller driver. Saved vibration settings are reapplied
after controller reconnection and wake.

</details>

### Lighting

Turn on **Enable lighting control**, switch **Stick lights** on or off and choose an **Effect**:

| Effect | Controls |
|---|---|
| Solid | Hue, saturation and brightness |
| Breathing | Hue, saturation, brightness and speed |
| Color cycle | Brightness and speed |
| Rainbow | Brightness and speed |

<a href="screenshots/rgb-lighting.png"><img src="screenshots/rgb-lighting.png" alt="Lighting effect, hue, saturation and brightness" width="360"></a>

Changes save automatically and come back after startup and wake. **Power button light**
switches the light in the power button (beta on the Legion Go and Legion Go S). **Restore original lighting** returns the
lights to how they were before Companion.

<details>
<summary><b>Lighting details</b></summary>

The dot in the Hue description shows the chosen colour. The controller runs the animations
itself. Saved settings, including lights off, are reapplied when the controller becomes
available. The power-button light needs the BIOS to describe the light as explained in
[Model checks](#model-checks). Restore original lighting also ends Companion's lighting control.

</details>

### Button mapping

Turn on **Enable button mapping**, then choose actions for the left controller's
**Desktop button** (upper extra button) and **Page button** (lower extra button), and for
**M1** and **M2**: Steam menus, the on-screen keyboard, screenshots, Steam zoom (Steam + LB),
window switching, navigation keys, Tab, left, right or middle mouse clicks, F1–F12, a
[macro](#macros) or **Disabled**.

<a href="screenshots/button-remapper.png"><img src="screenshots/button-remapper.png" alt="Actions for the Desktop, Page, M1 and M2 buttons" width="360"></a>

**Default** restores a button's original action and **Restore defaults** restores all four.

**Settings for &lt;game&gt;** (while a game runs) chooses **Global** or **This game**. The first time, **This game**
starts with your global actions; what you change then, also with **Restore defaults**, is for that game only. **Global**
keeps the game's own actions for later: choose **This game** again to bring them back.

#### Macros

**Macro** makes one press of a button type 2 to 5 keys. **Edit macro** under the button shows them and opens the page with
its settings; in the Desktop app they are right under the button:

- **Key 1** to **Key 5**: letters, digits, punctuation, F1–F12, arrows and navigation keys, Ctrl, Shift, Alt and Super.
  They are named as on a US keyboard. **Not used** leaves a key out.
- **Press together** holds all of them at once, for shortcuts like Ctrl+C. Ctrl+Alt with Delete or an F key is refused:
  the system uses those.
- **Gap between keys** is the pause between them, 10 to 1000 ms. Each key is held for 50 ms.

> [!WARNING]
> Some online games ban macros. Check the rules of your game first; you use them at your own risk.

A macro plays once for each press, also when you keep the button pressed, and presses while it plays do not count.
Leaving the game, changing the macro or putting the console to sleep ends it and releases its keys. Macros do not work
in FPS mode, like all of button mapping. Choosing another action for the button deletes its macro.

<details>
<summary><b>How mappings are applied</b></summary>

Actions are saved and applied through SteamOS's own InputPlumber service. Turning mapping off
restores the mappings Companion still manages and keeps unrelated mappings and changes made
elsewhere.

A change is saved at once, but applies only when Desktop, Page, M1 and M2 are released, so that no key stays pressed:
release the button and the change follows within a few seconds. The same goes for turning mapping off. Turning off the
whole module asks you to release the button and try again. Only when the plugin stops (also for an update or a shutdown)
does it wait no longer than two seconds.

Macros come from a virtual keyboard, **Legion Go 2 Companion Macros**, which is there only while a button has a macro.
Version 3.0.0 has no macros and shows such a button as **Default**. If you go back to it while a macro is in use and M1 or M2
does nothing, turn button mapping off before the change, or load another InputPlumber profile (a restart does it too).

A game's own actions apply while Steam shows that game in front and give way to the global ones when it ends. When
Steam does not say which game is in front, for example in Desktop Mode, the last one counts for as long as it runs.

</details>

### Controller

The controller Steam sees, its gyro, sleep and mouse sensitivity. The last rows open the [controller test](#controller-test)
and [Controller firmware](#controller-firmware).

<a href="screenshots/controller.png"><img src="screenshots/controller.png" alt="Controller page with what Steam sees, the gyro source and the sleep time" width="360"></a>

#### Steam sees

**Steam sees** chooses which controller Steam and games get: **Steam Deck** (the SteamOS default), **DualSense Edge** or
**Xbox Elite**. It is the same for all games and does not depend on **Button mapping**.

- Close your game first: the change disconnects the old controller and connects a new one.
- A new type is on trial for 15 seconds. Press **Keep** to save it; otherwise the previous one comes back. Going back
  to **Steam Deck** needs no confirmation.
- Steam keeps a separate controller layout for each type.
- With DualSense Edge and Xbox Elite, **M1** and **M2** do not appear in Steam Input: they work only with an action set in
  **Button mapping**. **Zoom** and **Screenshot** work differently than with Steam Deck.
- Xbox Elite has no gyro or touchpad.
- DualSense Edge gyro works through Steam Input. Games and emulators that read the controller directly may get wrong
  motion: InputPlumber 0.78 in SteamOS sends a wrong tilt and sensor clock.
- After sleep or detaching a controller, SteamOS starts with Steam Deck. Your type comes back within a few seconds.
- With the FPS switch on you cannot try a new type.

Turning the **Controller** module off or uninstalling Companion brings Steam Deck back.

#### Gyro source

Choose the **Gyro source**: **Left controller**, **Right controller**, **Both controllers** or
**System default**. The gyros are in the removable handles; Both averages them.

#### Turn off after

**Turn off after** sets how long the detached controllers wait without use
before they turn themselves off: **Never**, 5, 10, 15, 30, 45 or 60 minutes, the same for both
(the choices Legion Space offers). Until you pick one, Companion changes nothing and shows
**Controller default**. Every two minutes, and after a wake or a reconnect, it sets the time
again only on a controller that reports another one, so a controller that was asleep when you
chose gets it after it wakes. The setting appears only when both controllers have the timer.
Turning the module off leaves the controllers at their current time.

#### Mouse sensitivity

The FPS switch on the right controller turns on a mouse mode. It turns that controller into a mouse
and the left one into a keyboard:

- **Mouse sensitivity** sets the pointer speed: 500, 800, 1200 or 1800 DPI. Until you pick one,
  Companion changes nothing and shows **Controller default**. It then checks your choice every
  two minutes and after a wake or a reconnect. Turning the module off leaves the current value.
- **FPS switch** shows where the switch stands. Only your hand can move it; no app can.

In this mode the controllers themselves send the keys below, as measured on a Legion Go 2. Steam and games
do not see a gamepad then, so use it in games that support a keyboard and mouse.

| Control | Sends | Control | Sends |
|---|---|---|---|
| Left stick, press | W A S D, M | RB, RT | Esc, Enter |
| D-pad up, left, down, right | 1, 2, 3, 4 | M1, M2 | Left and right mouse button |
| LB, LT | R, Left Shift | M3, Y3 | Mouse back and forward |
| Y1, Y2 | Space, Left Ctrl | Wheel | Scroll, middle click |
| Desktop, Page | Win+D, Ctrl+Alt+Tab | A, B, X, Y, View, Menu, right stick | Nothing |

[Button mapping](#button-mapping) and the gyro source do not work while the switch is on, and these keys cannot
be changed in Companion. Both rows appear only when the
controller driver of your SteamOS has these settings.

#### Controller test

**Controller test** at the end of the page opens a page of its own; in the Desktop app it is a section.
**Start controller test** shows live gyro and touchpad readings for 30 seconds, from the
controllers and as Steam receives them, so you can see whether input reaches Steam. A game
still needs gyro or touchpad assignments in its Steam Input layout.

<details>
<summary><b>Gyro and test details</b></summary>

Selecting a controller turns on its gyro reporting and routes its motion through InputPlumber.
Until the route is confirmed, the description says **Not confirmed yet…**; **Show details**
shows the current route. **System default** restores the previous settings Companion still
manages. If a controller that you did not choose sleeps while you change the source, the page says
**Waiting for a controller**: your choice is saved and the rest finishes when it wakes. The controller
you choose has to be awake. If the page reports an error or another app's change,
use **Restore previous controller settings**, then choose the source again.

The test only reads existing reports: it does not turn on sensors, calibrate the console or
configure games. **Stop test** ends it early; it also stops when the page is hidden. Zero
readings and missing reports are shown separately. Raw values are diagnostic counts, not
degrees per second.

</details>

### Controller firmware

Open it at the end of the **Controller** page (from the menu when that module is off). One
button walks you through **Check for updates**, **Download** and **Install**. Companion asks
Lenovo's update service for the newest left controller, right controller and receiver
firmware and installs every newer part in one go.

> [!IMPORTANT]
> Connect the charger (on battery, Install needs at least 30% charge), keep both controllers
> attached and do not put the console to sleep. Check, Download and Install need both
> controllers attached, and Install refuses a controller below 30% battery. It can take up to
> about five minutes and the controllers may disconnect briefly. This is the only Companion
> feature that could damage the
> hardware, and it has been tested only by reinstalling the firmware already installed, so the
> panel and the Desktop app show a red risk notice above the buttons until the next real update
> has been verified.

<details>
<summary><b>How firmware updates work</b></summary>

Companion asks Lenovo's Legion Space update service for the current firmware, downloads and
verifies every image with Lenovo's signing key, and installs the newer ones (left, right, then
receiver) with SteamOS's own fwupd tool. Its own controller features pause during the install,
and the new versions are checked afterwards. Only versions newer than the installed ones are
offered. If an update fails, check again and retry, or use Legion Space on Windows. Details:
[CONTROLLER_FIRMWARE.md](CONTROLLER_FIRMWARE.md).

</details>

### Battery

The first row shows the console battery, charging status and both controllers.
**Battery protection** limits charging to **about 80%** using Lenovo's Long Life mode.

<a href="screenshots/battery.png"><img src="screenshots/battery.png" alt="Battery charge and battery protection controls" width="360"></a>

<details>
<summary><b>Battery details</b></summary>

The percentage is fixed by the firmware. If the battery is already above it, protection does
not discharge it. Turning protection off restores the previous normal charging mode, including
**Fast** when it was active. **Restore previous charging mode** (under **Show details**) returns
the original state and stops Companion managing it. If a change was interrupted, the page asks
you to choose **Finish charging change**, which goes back to your saved choice, or, when nothing was saved yet,
**Restore previous charging mode**. Until the battery confirms a change, the switch says
**Waiting for the battery to confirm…**. A fresh install leaves the charging mode alone until
you choose. Detached controllers are labelled, with their last reported level when available.

</details>

### Display

**Fix HDR brightness in games** corrects the brightness information (EDID) that games read, so
HDR games use the panel's real values instead of a 1499-nit placeholder. Restart a game that was
already running. It changes gamescope's copy of the EDID, never the panel firmware.

<a href="screenshots/display.png"><img src="screenshots/display.png" alt="Display page with the Fix HDR brightness in games switch" width="360"></a>

SteamOS 3.9 and newer drives the Legion Go 2 screen itself (PQ/gamma, HDR switching and the
brightness slider). On older SteamOS the page asks you to update; the HDR fix still works there.

<details>
<summary><b>Display details</b></summary>

Companion 2.3.0 and older offered their own display modes (PQ, Gamma 2.2, Hybrid), Setup and
brightness forwarding for SteamOS 3.8. They are gone. Each start removes the display script
those versions installed (`~/.config/gamescope/scripts/lenovo.legiongo2.oled.lua`, only when it
is exactly Companion's), so SteamOS's own profile is used. A script of your own that Setup kept
as `lenovo.legiongo2.oled.lua.backup` is put back on SteamOS 3.8 and left alone on 3.9, where it
would override SteamOS. A Gaming Mode that was already running keeps the old script until it
restarts.

</details>

### Wi-Fi

The first row shows your network, band and channel. Pick a policy in **Band**:

| Option | What it does |
|---|---|
| Automatic | SteamOS chooses the band |
| Prefer 5/6 GHz | Favours the faster bands, keeps 2.4 GHz as a fallback |
| Only 5/6 GHz | Never uses 2.4 GHz; asks first, because you can lose Wi-Fi away from a 5/6 GHz router |
| Only 6 GHz | Uses the connected network only on 6 GHz; other saved networks are not limited. Asks first. Needs SteamOS 3.9 or newer |

<a href="screenshots/wifi.png"><img src="screenshots/wifi.png" alt="WiFi band preference and one-time connection controls" width="360"></a>

If you lose Wi-Fi with a strict option, choose **Automatic** or **Prefer 5/6 GHz** again. If the page says that the
band setting was changed outside Companion, choose **Automatic**, then your setting again.

<details>
<summary><b>Wi-Fi details by backend</b></summary>

The options depend on SteamOS's Wi-Fi backend (**iwd** or **WPA supplicant**, shown under
**Show details**) and need the Legion Go's MT7922 adapter (`mt7921e` driver).

| Backend | Option | Behaviour |
|---|---|---|
| iwd | Band: Prefer 5/6 GHz | Favours higher bands while keeping 2.4 GHz available |
| iwd | Band: Only 5/6 GHz | Excludes 2.4 GHz; can leave Wi-Fi disconnected outside higher-band coverage |
| iwd with Prefer, or WPA with Automatic | Reconnect to 5/6 GHz | A one-time attempt to connect to a detected higher-band access point |
| WPA with Automatic | Connect to 6 GHz once | Connects to a detected 6 GHz access point, then returns to normal roaming |
| WPA with Automatic | Band: Only 6 GHz | Limits the saved network to 6 GHz; needs NetworkManager 1.58 or newer |

**Automatic** restores the band settings Companion changed. A saved policy is not proof of the
current connection; check the live band. With **Prefer 5/6 GHz** on iwd, Companion also looks
for higher-band access points and moves the connection automatically. WPA uses SteamOS's normal
roaming; its manual actions are one-time attempts.

If the first attempt of **Only 5/6 GHz** connects to no higher band, the previous policy comes
back automatically. Manual reconnect actions briefly interrupt Wi-Fi. If SteamOS switches
backend, a saved iwd preference stays visible but unused under WPA; choose **Automatic** to
clear it. Companion never switches the backend or runs another Wi-Fi manager.

</details>

### About

**About** shows the installed version, author and license, and checks for updates as
described in [Updates](#updates).

**Use Rayek's store** sets Decky's store channel to Rayek's store (`https://decky.rayek.workers.dev`)
after you confirm, so Decky's **Store** tab lists Rayek's plugins and offers their updates. Plugins from
the official store stay installed, but get no update offers while it is selected; switch back in
**Decky Settings → General → Store channel → Default**. **Save device report** is described in
[Reporting a problem on Legion Go / Go S (beta)](#reporting-a-problem-on-legion-go--go-s-beta).

## Desktop app

In Desktop Mode, **Legion Go Companion** is in the application menu. It has the same modules
and settings as the Decky panel, laid out for a mouse and a wide window, and both always show
the same state.

- When Desktop Mode starts, the app waits in the system tray; click the icon to open it. Closing the window
  returns it to the tray; **Quit** in the icon's menu ends the app and asks first if a draft is not saved.
- The TDP page lists every game that has its own settings, by name. **Edit** changes a game's
  settings even when it isn't running; **Delete** removes them.
- **About → View logs** shows recent events and can export them for a bug report; choose **All events** first, as
  the file holds only the events shown.

<a href="screenshots/desktop-tdp.png"><img src="screenshots/desktop-tdp.png" alt="Desktop app TDP page with power, CPU and game profiles" width="760"></a>

<a href="screenshots/desktop-fan.png"><img src="screenshots/desktop-fan.png" alt="Desktop app Fan Control page with live readings and the curve editor" width="760"></a>

<details>
<summary><b>Desktop app details</b></summary>

The app talks to the running Decky plugin. If Decky is not running, the app pauses its controls
and offers **Check Decky** and, when the service is stopped, **Start Decky**. Turning off
**Show tray icon** in the app's settings also stops the start in the tray, and closing the window then quits
the app, as it does with **Close window to tray** off. Editing a saved game
profile never changes the settings running now; they apply when that game starts. Uninstalling
the plugin closes the app and removes its menu and autostart entries; updating the plugin
restarts it in the new version, in the tray when its window was hidden. Logs are described in [LOGGING.md](LOGGING.md).

</details>

## Troubleshooting

| What you see | What to do |
|---|---|
| All modules paused | Uninstall LeGoTDP, LeGo Vibe Control and LeGo2 Brightness Fix, then restart Decky or the console. |
| A module is missing | Check **Manage modules**: a disabled module is hidden; a failed start or cleanup has a retry button there. |
| A control is unavailable | Read the reason on the page; some controls need system drivers or a specific model. |
| Fan Control is not available | Check your model in [Compatibility](#compatibility). |
| Another app controls the fan | If the page names an app or driver, uninstall that plugin or tool in Decky (turning it off in its own panel is not enough), then turn on Fan Control. If it names none, just turn on Fan Control. |
| Fan reading unavailable | Press **Take over fan control** for one start attempt; if it fails, the page says why. Save a device report for a bug report. |
| Fan Control turned off after an error | Read the reason. If it names another app or driver, close or uninstall that first. Then turn Fan Control on again. |
| Turned off: the BIOS/EC version changed how the fan is controlled | The check after a firmware update failed. Turn Fan Control on again to repeat it; if it keeps failing, report it with your BIOS and EC versions. |
| My curve is saved but the fan is on Automatic | The console controls the fan until you turn on **Enable fan control**; saving a curve does not do that. |
| A curve point will not move further | Temperatures stay in order and speeds cannot drop between points; the last point stays at 100°C and at least 2000 RPM. |
| The gyro test works but the game does not react | Check that game's Steam Input layout. |
| The controllers stopped working, often after sleep | Companion restarts SteamOS's InputPlumber by itself when it has lost the controllers (at most once per 10 minutes, and three times until Decky or the console restarts); if they still do not respond, restart the console. |
| Battery stays above 80% with protection on | Normal: protection stops charging, it does not discharge the battery. |
| Battery: the charging mode cannot be read | The firmware has fast charging and battery protection on together. Use **Reset charging mode to Standard** on the Battery page. |
| A game still reads old HDR values | Turn on **Fix HDR brightness in games** and restart the game. |
| Wi-Fi stays on 2.4 GHz | Check the live band; use **Reconnect to 5/6 GHz** when offered. A setting cannot create a missing 5/6 GHz network. |
| No Wi-Fi with Only 5/6 GHz or Only 6 GHz | Choose **Automatic** or **Prefer 5/6 GHz**. |
| Update check or download failed | Read the error and retry, or download the ZIP from Releases and install it manually. |
| The Desktop app says Qt is missing or too old | Use the Decky panel; the app needs SteamOS 3.8 or newer. |

<details>
<summary><b>More troubleshooting</b></summary>

| What you see | What to do |
|---|---|
| A preference is saved but not confirmed | Check the current state and the error; wait for recovery or use the offered retry. An unavailable reading is not treated as on or off. |
| 50 W is paused | Keep using the normal range. Connect to the internet and use **Retry helper download**; your profiles are kept. |
| Returning fan to automatic… | Let it finish. Keep custom control off if recovery cannot be confirmed. |
| Fan Control reports a watchdog connection failure | This is communication between local processes; the fan still returns to automatic. Include the reason and, before rebooting, the output of `sudo cat /run/legiongo2companion-fan/last-fault.json` (if it exists) in a report. |
| Fan RPM or APU shows a dash | The reading is unavailable or stale. Another program reading the EC can prevent a safe read. A dash does not mean the fan stopped. |
| Recovery required, settings damaged or cleanup incomplete | Keep the saved settings and backups; follow the page's reason and retry button. Deleting them can remove what is needed to restore your previous state. |
| A plugin conflict persists | Renamed copies of the old plugins still count; keep backups outside Decky's plugin folder. If the plugin folder cannot be read, restore access to it. |
| The plugin folder was deleted by hand and the display or Wi-Fi still acts as if Companion were set | Install Companion again and uninstall it in Decky Settings; uninstalling restores what it changed. By hand: remove the `BandModifier2_4GHz` line from `[Rank]` in `/etc/iwd/main.conf` (iwd backend only), then restart the console. |

</details>

**Reporting a problem:** include the plugin version, SteamOS version, console model, what the
page says, when it happened and what you did, plus the logs from **About → View logs** in the
Desktop app or as described in [LOGGING.md](LOGGING.md). [CHANGELOG.md](../CHANGELOG.md) lists
the changes in each version.

### Reporting a problem on Legion Go / Go S (beta)

Companion has not been tested on the Legion Go yet, on the Legion Go 2 Z2 (83N1) only in part, and on the
Legion Go S only Fan Control on one 83N6, so reports from these consoles help most.

1. In Decky open Companion → **About** → **Save device report** (Desktop app: **About → View logs
   → Save device report**). A file `LegionGoCompanion-device-report-<date>-<time>.txt` appears on
   your Desktop.
2. Open a [Bug or beta report](https://github.com/Rayekkk/LegionGo2Companion/issues/new?template=beta-report.yml),
   say what works and what does not, and attach the file.

The report is made on the console, without internet, and only reads. It lists the model and
firmware versions (DMI, BIOS and EC, firmware attributes, battery, controllers and their drivers,
sensors, the display's maker and model, the Wi-Fi adapter and its bands, fwupd devices), the
SteamOS, kernel, InputPlumber and fwupd versions, Companion's module status, and how many warnings
and errors Companion logged in the last 24 hours. It also holds read-only firmware tables (DSDT)
and EC readings, which help add Fan Control and the power-button light on more consoles: the BIOS's
ACPI table (DSDT, compressed, with a one-line command to restore it), and on a Legion Go console
the EC memory the DSDT describes, read as memory without sending the EC any command, with fields
that can hold a serial number blanked. With the Fan module on (Legion Go 2, Legion Go S) the report reads no EC
memory and shows Fan Control's own last readings instead. It contains no serial numbers, MAC
addresses, network names, user names or log text. Open it in a text editor to check it before you
send it.

## Updates

1. Open **About → Check for updates**.
2. Choose **Update to &lt;version&gt;**. The ZIP is checked, saved to your Downloads folder and Decky's install
   window opens.
3. Confirm it. If you closed the window, **Install &lt;version&gt;** opens it again.

The Desktop app checks finished releases only and saves the ZIP; installing it in Gaming Mode as above is easier.
Nothing is installed until you confirm. Decky removes the old version first, so Companion
hands the hardware back for a moment; the new version applies your settings again when it
starts, and an open Desktop app restarts in the new version. An update from 2.3.0 or older
removes Companion's old display script by itself (see [Display](#display)). The update from 2.2.x or older still loses the gyro source,
battery protection, lighting control and Wi-Fi band policy once; set them again afterwards.

**Update channel** chooses between **Stable** (finished releases, the default) and **Beta**, which also offers test
versions such as `3.1.0-pre.1` before the release. Back on **Stable**, a test version stays installed until a newer
finished release is out.

<details>
<summary><b>How updates are checked</b></summary>

The plugin asks GitHub for a new release when Decky starts, then once a day, and shows a green
banner and Decky's update badge when there is one. Turn off **Check automatically** in About to
stop these checks, or turn on **Hide update banner** to keep only the badge and the About page.
Only releases with a plugin ZIP are offered. Companion verifies the ZIP's version, size, SHA-256
digest and contents before it offers the file; if checking or downloading fails, the page shows
the reason and you can try again. A failed download never replaces an existing ZIP.

</details>

### Moving from the standalone plugins

Companion pauses **all modules** while **LeGoTDP**, **LeGo Vibe Control** or **LeGo2 Brightness Fix**
is installed; disabling them is not enough. Uninstall them in Decky Settings, then restart Decky or
the console.

Companion does not import settings from these plugins; set TDP, vibration and display
again in Companion.

**Check again** confirms that a conflict is gone; a restart is still required. Renamed
copies of those plugins still count. An unreadable manifest of an unrelated plugin is
logged and does not pause Companion; failure to inspect the plugin directory itself still
blocks controls.

Companion keeps its own settings when it is installed again or updated. After installation,
check **Manage modules**.

### Uninstalling

Uninstall **Legion Go 2 Companion** in **Decky Settings → Plugins**. Before it stops, Companion
hands the hardware back: the fan returns to firmware control, the display EDID is restored and
the other modules return to the state they had before Companion managed them. Only the controllers'
sleep time and mouse sensitivity stay as you set them. The Desktop app is removed too. Decky handles an update as uninstall
plus install, so Companion never deletes your settings on its own: they stay in
`~/homebrew/settings/LegionGo2Companion/`, and its root-only state and logs in
`/var/lib/legiongo2companion*` and `/var/log/legiongo2companion/`. Delete those folders after
uninstalling for a full cleanup.

## Compatibility

The **Legion Go 2** is fully supported. The **Legion Go** (83E1) and the **Legion Go S** (83L3, 83N6)
are an early beta: Companion shows only what applies to the console it runs on, also in Manage
Modules. Of these, only Fan Control on one Legion Go S 83N6 has been tested so far. A machine type that is not listed
is placed by its product name and is never taken for a Legion Go 2; the types 83Q2 and 83Q3 are
left out on purpose.

| Feature | Legion Go 2 | Legion Go | Legion Go S |
|---|:---:|:---:|:---:|
| TDP & CPU (Boost, EPP) | ✅ | ✅ ¹ | ✅ ¹ |
| Allow up to 50 W | ✅ | ⚠️ ¹ ⁴ | ➖ |
| Separate battery presets | ✅ | ✅ ¹ | ✅ ¹ |
| Fan Control | ✅ / ⚠️ ³ | ❌ | ⚠️ ³ |
| Vibration | ✅ | ✅ ² | ✅ ⁵ |
| Lighting (stick lights) | ✅ | ✅ ² | ✅ ⁵ |
| Power-button light | ✅ | ✅ | ✅ |
| Button mapping | ✅ | ➖ | ➖ |
| Controller | ✅ | ✅ ² | ➖ |
| Controller type Steam sees | ✅ | ➖ | ➖ |
| Controller sleep | ✅ | ✅ ² | ➖ |
| Mouse sensitivity | ✅ | ✅ ² | ➖ |
| Battery protection | ✅ | ✅ ¹ | ✅ ¹ |
| Display | ✅ | ➖ | ➖ |
| Wi-Fi and band policy | ✅ | ✅ ¹ | ✅ ¹ |
| Controller firmware | ✅ / ⚠️ ³ | ❌ | ❌ |
| Device report | ✅ | ✅ | ✅ |
| Desktop app | ✅ | ✅ | ✅ |

✅ supported (on the Legion Go and Legion Go S: beta, not tested) · ⚠️ beta with a higher risk · ➖ not needed on this console · ❌ not supported yet

¹ When SteamOS offers what the feature needs: the firmware's power limits for TDP, the Long
Life charge mode for Battery, the MT7922 (`mt7921e`) Wi-Fi driver for the band policy.

² With the 2025 controller firmware. The Legion Go's controllers on older firmware have no Linux
driver for these, so Companion hides them; update the controllers in Legion Space to unlock them.

³ ✅ on the Legion Go 2 (83N0); ⚠️ on the Legion Go 2 Z2 (83N1) and the Legion Go S 83L3, where it has not
been tested yet, and on the Legion Go S 83N6, tested on one owner's console (Fan Control runs its fan
self-test first, see below).

⁴ The 50 W boosts go above the firmware's own limits and have not been tested on this console.

⁵ When SteamOS has the Legion Go S controller driver (`hid-lenovo-go-s`); without it Companion hides
the module.

Not supported yet on the Legion Go and Legion Go S: controller firmware updates, and on the Legion Go
Fan Control, which needs system changes there; on the Legion Go S also vibration
modes, touchpad strength and the test buzz. Not needed there: Display (the other consoles use
SteamOS's own display profiles); SteamOS
handles the Legion Go's back buttons and the Legion Go S gyro natively; the Legion Go S needs no
button mapping, and its firmware already allows more than 50 W. The
power-button light uses the same firmware field as on the Legion Go 2, at the place each console's
own BIOS describes, and stays hidden when the BIOS does not describe it exactly so.

### Model checks

The main validation device is **8ASP2 / 83N0**. Joystick RGB also supports **8AHP2 / 83N1**
when the expected Lenovo controller and the complete `hid-lenovo-go` lighting interface are
present. An 8AHP2 owner confirmed RGB and sleep/wake recovery on SteamOS 3.9.1 Preview
(build 20260914.100). This covers controller RGB; not every feature has been verified on 8AHP2.

**Controller firmware** requires a Legion Go 2: **83N0 / Legion Go 8ASP2** or **83N1 / Legion Go
8AHP2**. **Fan Control** runs on these and on the Legion Go S **83N6 / 8APU1** and **83L3 / 8ARP1**,
each on its own BIOS line (RQCN, S0CN, QCCN). Outside the 83N0 it is a beta: the 83N1's BIOS describes
the same EC fields, but the fan registers have not been tested on it; on the Legion Go S an 83N6 owner
confirmed the same fan registers and the self-test, and the 83L3's BIOS has the same EC fields as the
83N6, but it has not been tested. The **power-button light** works on the Legion Go 2 and, as a beta,
on the Legion Go (83E1) and the Legion Go S (83L3, 83N6). None of them depend on an exact BIOS or EC
version:

- The power-button light checks that the BIOS's ACPI table still describes the light the same way
  (on each console the place its own BIOS uses), reads the light back after each change and puts it
  back if the change did not hold.
- Fan Control checks the EC fan interface's readings at every start. On its first start with a
  BIOS/EC version it has not seen (outside the 83N0 always the first start) it also runs a one-time fan check: a short raise of the fan speed that Companion watches. If
  that check fails, Fan Control returns to firmware automatic, turns off and the page says
  why; turning it on again repeats the check.

Use only one fan controller at a time. Stop another EC fan-control tool and let it return
control to firmware before enabling Companion's curve. A program or driver that holds the fan
controller blocks activation, and the page names it; uninstall that program (turning it off inside
its own panel is not enough). When the page only failed to read the fan, **Take over fan control**
makes one start attempt with every check. These checks cannot detect every non-cooperating EC writer.

## What was tested

Device: Legion Go 2 (8ASP2 / 83N0), SteamOS 3.9.5. I tested every module there, in Gaming and Desktop
Mode, across sleep, restarts, plugin updates and reinstalls, with games and HDR content. Controller
firmware installs were supervised and only reinstalled the version already there; an update to a newer
version has not been tested yet.

Version 3.0.0 was also checked on the same console with SteamOS 3.9.10 and Decky Loader 4.0.0: the module
settings, short sleeps, restarts of Decky, and how the Desktop app closes and restarts after an update.

Version 3.1.0 was checked on the same setup: the button actions, macros and controller types in games, the
controller type after short sleeps, and the changed pages in Decky.

Other consoles rely on reports from their owners:

- **Legion Go 2 Z2 (83N1):** lighting and sleep/wake recovery work
  ([PR #2](https://github.com/Rayekkk/LegionGo2Companion/pull/2)), and one owner reported that 2.3.0 ran
  well apart from three problems, fixed in 2.4.0
  ([issue #7](https://github.com/Rayekkk/LegionGo2Companion/issues/7)). Fan Control and controller
  firmware have not been confirmed on it.
- **Legion Go S (83N6):** only Fan Control, on one console
  ([issue #11](https://github.com/Rayekkk/LegionGo2Companion/issues/11)).
- **Legion Go (83E1) and Legion Go S (83L3):** not tested.

Fan control, power limits, display and firmware were released only after they behaved correctly on
the device, and the fan goes back to firmware control on any failure. Automated tests run on Linux and
Windows for every change.

Companion controls power, cooling and firmware on your console. It is provided as is, without warranty
(see [LICENSE](../LICENSE)); use it at your own risk.

## How it works

Companion coordinates independent hardware modules through Decky. Each module manages its own
settings and verifies the interface it uses.

| Area | System interface |
|---|---|
| TDP | Lenovo WMI in the firmware range; verified `ryzenadj` helper for Allow up to 50 W |
| Fan Control | Restricted EC access on the 83N0 model (83N1, 83N6 and 83L3 as betas), checked by behaviour; k10temp and amdgpu temperatures plus EC tachometer feedback |
| CPU Boost / EPP | Kernel CPU policy controls under sysfs |
| Package power | RAPL energy counters |
| Haptics / joystick RGB | `hid-lenovo-go` sysfs controls |
| Button mappings, controller type | InputPlumber's D-Bus API; macros through a `uinput` keyboard |
| Controller sleep / mouse sensitivity | `hid-lenovo-go` sysfs controls |
| Controller gyro | Lenovo IMU bypass controls and InputPlumber D-Bus event filters |
| Passive diagnostics | Read-only copies of native and virtual controller HID reports during an explicit test |
| Battery protection | The kernel battery `charge_types` attribute |
| Display | X properties and gamescope's published EDID copy |
| Wi-Fi | NetworkManager with the active iwd or WPA supplicant backend |

The HDR fix drops the DisplayID 2.0 block from gamescope's published EDID copy: DXVK's
libdisplay-info rejects the whole EDID because of it, and DXVK never reads that block. The
original bytes are kept root-only in `/var/lib/legiongo2companion/` and put back when the fix is
turned off or Companion is uninstalled. The SteamOS 3.9 notice comes from the presence of
`/usr/share/gamescope/scripts/00-gamescope/displays/lenovo.legiongo2.oled.lua`; its contents are
not read.

Settings use atomic replacement and backup/recovery handling. Failed changes retain restoration
information; controls pause if settings cannot be recovered. Restoration only changes state
still owned by Companion, preserving conflicting external changes. TDP/CPU and Vibration capture
the system's own values before their first change and restore them on withdrawal; installs from
before 2.2 without captured values fall back to the defaults listed under Manage modules.
Interrupted cleanup is also retried during uninstall when Companion is not paused by a plugin
conflict.

Background profile and recovery checks continue with Quick Access closed. RGB and remapping
normally check once per minute, with five-second checks during the first 30 seconds after
startup or wake; matching state avoids another write or profile reload. Battery and gyro also
recover after startup and wake and check for drift. RGB retries a temporarily missing controller
during wake recovery. InputPlumber restarts trigger earlier recovery checks, with backoff after
failures.

Page refreshes pause while Quick Access is hidden. Diagnostic readers close outside a test;
controller battery sampling is a short read with a 15-second cache. RGB animations run in
firmware, and slider edits are grouped while a control is moving. Vibration discards superseded
queued values for the same field and profile while keeping the final accepted edit. Actual
overhead depends on enabled modules and the system build.

Conflict detection checks plugin folders and manifests, including renamed copies. It blocks
requests and stops workers when a conflict appears; a restart is required after removal. WiFi
Optimizer and HueSync are not part of that check.

The update downloader accepts release plugin ZIPs with a SHA-256 digest, pre-releases only on the Beta channel. It checks
version, size, digest and archive contents before completing the download. Source archives and
development branches are not used as fallback downloads.

### Fan Control internals and limits

Fan Control uses an independently implemented, restricted EC register interface on
[the validated hardware](#model-checks). The positive target range is **1500–4800 RPM**
(on the Legion Go S only targets up to 3000 RPM have been tested);
unsupported positive values below 1500 snap to stop or the running minimum. Custom zero uses a
distinct EC stop request; a zero override releases control to firmware. Firmware automatic can
also naturally stop a cool fan.

The EC interface is checked by behaviour, not by version. Every session start first reads all
of the registers Companion uses twice, without writing. The readings must be stable and
plausible, and an override must be absent or released. On a BIOS/EC version pair that Companion
has not checked yet, the first session sets 3000 RPM (4800 RPM if the fan already runs at
2200 RPM or more). The target must read back exactly, and the tachometer must come within 15% of
it in two consecutive samples within 15 seconds. Release must then read firmware automatic three
times. The check never lowers the fan speed, and the backup watchdog runs throughout. The
checked pair is remembered in a root-only file outside Decky's settings folder
(`/var/lib/legiongo2companion-fan/fan_firmware.json`), so later sessions skip this check. It is
a hardware fact, so uninstalling leaves it in place. A failed check is not remembered: Fan
Control turns off with the reason, and enabling it again repeats the check.

**4800 RPM is an observed operating plateau on the tested unit, not a manufacturer motor rating
or a guarantee for every console.** Bounded trials through a 5200 RPM target produced no useful
increase. The editor's finer target steps do not imply one-RPM motor accuracy. Starting from stop
requests the curve's positive speed directly, without an artificial 4000 RPM kick; insufficient
tach feedback causes withdrawal rather than repeated hidden boosts.

Control and the displayed APU value use **max(CPU Tctl, GPU edge)** from k10temp and amdgpu.
The tested system exposes no Tdie or verified separate whole-package sensor. The EC temperature
is supplementary telemetry with an unproven physical sensor identity; its difference from
Tctl/GPU edge is not a fault. Invalid or slow sensor reads still withdraw control. A live
tachometer reading is never replaced by the requested RPM.

A separate controller process and an independent recovery process supervise fresh sensors,
progress and ownership. Cooling rises quickly and falls more slowly to limit oscillation. Custom
control follows the curve up to **100°C**; there, the controller and backup can enforce full
speed without the normal ramp. This policy is tested with model inputs, not by heating the
console to 100°C. Native thermal protections remain in place.

Disable, unload, SIGTERM, faults and normal sleep withdraw custom control and verify firmware
automatic. Both fan processes hold their own login1 delay inhibitor during sleep preparation.
Session endings are classified: sleep, shutdown and plugin restarts **pause** and then re-arm
the saved curve with a fresh controller; transient software or timing errors **retry** at most
three times in ten minutes; hardware evidence is a **fault** that saves Fan Control off with its
reason. Every start repeats all checks (platform, ownership, both sensors, EC plausibility,
backup readiness, sleep inhibitor, curve). The controller runs the curve from its own sensors,
so a busy or detached Decky frontend does not end the session. Detected conflicting owners (a
conflicting driver, a driver on the EC ports, another process with `/dev/port` open) block
activation and are named; a foreign raw-port reader can also block telemetry without proving an
active fan override. A passive reading that fails without an owner shows **Fan reading
unavailable**; **Take over fan control** then starts a session, which still runs every check above. A leftover EC override with no live owner, for example
after both fan processes were killed, is released to firmware automatic at the next start or when
Companion is uninstalled; on known BIOS and EC versions also when no temperature can be read. If
the EC refuses the release, it is tried five more times within about a minute.

Recovery requires a functioning kernel and EC transport. Recovery after a whole-system hang and
a firmware-enforced lease have not been established. Userspace locks cannot exclude firmware/SMM
or every non-cooperating EC writer. Do not run another fan or EC control tool alongside
Companion's custom controller.

With custom control off, there are no fan workers or sleep inhibitors and no background EC
polling. Visible fan views request bounded passive readings; hiding them stops new requests.
Active control uses its own telemetry independently of the menu.

Saved fan settings use the format Fan Control shipped with in 2.1.0; any other format is
refused and custom control stays off until the curve is reviewed. Optional TDP
assignments remain dormant until explicitly enabled. Saving uses a revision check so an old
editor cannot overwrite newer settings.

See [SOURCE.md](../SOURCE.md#fan-control-hardware-facts-and-independent-implementation) for
protocol provenance and the limits of the hardware evidence.

## Development

The [Desktop app](#desktop-app) is written in **C++17 and Qt Quick/QML** and ships in the plugin
ZIP. It links SteamOS's system Qt (6.9 or newer) instead of bundling Qt, and calls the same
backend as the Decky panel over an authenticated loopback connection. See the
[Desktop app notes](DESKTOP_UI.md) for its architecture, lifecycle, build and tests.

The backend is written in Rust (`backend/`, shared parts from [DeckyKit-RS](https://github.com/Rayekkk/DeckyKit-RS));
`main.py` only starts the compiled program. Its structure and how to write a module are at the top of
`backend/src/core.rs`.

Requires Node.js 24, Git, Rust (rustup installs the pinned toolchain) and Python 3.14 (build scripts and
repository tests). On Windows the Linux tests run in WSL. The native Desktop build additionally requires CMake, Ninja, a C++17 compiler and a Qt 6.9 SDK.

```bash
npm ci
python scripts/build-native.py --qt /path/to/Qt/6.9.1/gcc_64 --build /tmp/companion-native --test --bundle dist/desktop
npm run test:rust      # format, clippy, Rust tests on this PC and on Linux, licenses
npm run check          # types, repository and frontend tests, build, then the package below
npm run package        # artifacts/LegionGo2Companion-<version>.zip and its .sha256, checked
```

**Build before packaging:** package uses the frontend build and the native app in `dist/desktop` from
the command above (`npm run build` keeps `dist/desktop`), reads the ZIP back, and checks that the
updaters of earlier releases accept it. The same files give a byte-identical ZIP;
`npm run package -- --release` also refuses uncommitted changes. Install the result through Decky; a
source checkout with `node_modules` is not an installation package.

GitHub Actions runs the Rust checks on Linux, the repository tests with Python 3.14, plus frontend
tests, build and package validation on Node.js 24 LTS. The native app is built against Qt 6.9.1 and its
tests run again on the newest Qt 6. Linux-specific checks skip on
Windows. Hardware calls are mocked; device testing is still required for startup, wake, game
transitions and native Steam UI behaviour. CI does not publish releases.

The archive includes frontend source/build inputs, license notices and the sources of the Rust libraries that need them.
RyzenAdj is downloaded separately and verified against its pinned hash before every use. It is
kept in `/var/lib/legiongo2companion-tdp/`, outside Decky's plugin folder, so updates keep it;
uninstalling leaves it there. A Wi-Fi band change keeps a short rollback journal in
`/var/lib/legiongo2companion-wifi/` until the change has finished; the empty folder stays after
uninstalling. See
[SOURCE.md](../SOURCE.md) for rebuilding and [NOTICE](../NOTICE) for component provenance.

## Credits

- Andrii Dmytrenko ([@Antti](https://github.com/Antti)) - 8AHP2 / 83N1 joystick RGB support and owner testing in [PR #2](https://github.com/Rayekkk/LegionGo2Companion/pull/2)
- Cory Albert ([@coryalbert](https://github.com/coryalbert)) - left and right mouse click button actions in [PR #17](https://github.com/Rayekkk/LegionGo2Companion/pull/17)
- [@RefNull](https://github.com/RefNull) - Legion Go S 83N6 fan register checks and Fan Control testing in [issue #11](https://github.com/Rayekkk/LegionGo2Companion/issues/11)
- Ally Vibe Control by [piyush-tyagi-13](https://github.com/piyush-tyagi-13/ally-vibe-control), with original per-game profile work by M4ttiA - inherited MIT-licensed vibration code
- [HueSync](https://github.com/honjow/HueSync) by honjow and Steam Deck Homebrew - reference for the lighting interface and Go 2 sysfs controls
- [Rodpad/LeGo2-Fan-Control](https://github.com/Rodpad/LeGo2-Fan-Control) - published fan protocol/register facts used by Companion's independent implementation; no reference implementation was copied or adapted
- Armada Control - fan-editor UX reference; Companion's editor is independently designed and implemented, with no Armada code incorporated. See [SOURCE.md](../SOURCE.md#fan-control-hardware-facts-and-independent-implementation)
- [RyzenAdj](https://github.com/FlyGoat/RyzenAdj), [InputPlumber](https://github.com/ShadowBlip/InputPlumber) and [Decky Loader](https://github.com/SteamDeckHomebrew/decky-loader) - the supporting tools and interfaces

Component licenses are recorded in [NOTICE](../NOTICE); implementation and hardware-reference
provenance are described in [SOURCE.md](../SOURCE.md).

Inherited vibration code retains its MIT notice, and HueSync its attribution and license, both in [NOTICE](../NOTICE).
