// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Vibration names and rules, shared by the Desktop app and the Decky panel (src/vibration.tsx imports this file).

/** Strength names by level 0–3; the Decky slider notches use the short form, which fits the panel width. */
export const LEVELS = ["Off", "Low", "Medium", "High"];
export const LEVELS_SHORT = ["Off", "Low", "Med", "High"];
export const FALLBACK_MODES = ["fps", "racing", "standard", "spg", "rpg"];

// A mode the driver adds later is title-cased, so it shows up without a plugin release.
const MODE_NAMES = { fps: "FPS", racing: "Racing", standard: "Standard", spg: "SPG", rpg: "RPG" };
const MODE_SHORT = { racing: "Race", standard: "Std" };
export const modeLabel = raw => MODE_NAMES[raw] ?? String(raw).charAt(0).toUpperCase() + String(raw).slice(1);
export const modeShort = raw => MODE_SHORT[raw] ?? modeLabel(raw).slice(0, 5);

/** [title, detail] while vibe_get_driver_status does not report the hid-lenovo-go driver; null once found. */
export const driverNotice = status => status?.found === true ? null : ["Controller driver not found", "Needs SteamOS 3.8 or newer."];

/** The Legion Go S (get_version.device, beta): only strength and touchpad vibration on/off; no modes, touchpad strength or test. */
export const strengthOnly = device => device?.console === "gos";
/** Shown on the Legion Go S beside the "Beta" badge. */
const BETA_TEXT = "Beta on this console: Companion sends these settings to the controller but cannot read them back, so the page shows what Companion set.";
/** The Go S is sent nothing until its owner changes a setting here (get_settings.configured === false), so Legion Space's values stay. */
export const betaText = settings => settings?.configured === false ? `${BETA_TEXT} Companion sends nothing until you change a setting here.` : BETA_TEXT;

/** What the running game uses under "Settings for <game>": the global settings or its own (get_settings.overwrite). */
export const gameUse = settings => settings?.overwrite ? "game" : "global";

/** Touchpad strength only applies while touchpad vibration is on. */
export const touchpadStrengthEditable = settings => settings?.touchpadEnabled === true;

/** Backend reply to a change made while no controller is connected: the change is kept and applied once it connects. */
const NOT_CONNECTED = "Controller not connected. The change is saved and applies when it connects.";
/** Message for a failed change. A saved change waiting for the controller reads exactly as in the Desktop app, without "<what>: ". */
export const failureText = (what, error) => error === NOT_CONNECTED ? error : `${what}: ${error || "The driver rejected the change"}`;
