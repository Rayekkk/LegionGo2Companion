// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Button mapping rules and texts, shared by the Desktop app and the Decky panel (src/remap.tsx imports this file).

export const BUTTONS = [
  { id: "desktop", label: "Desktop button", note: "Default: SteamOS behavior." },
  { id: "page", label: "Page button", note: "Default: takes a screenshot." },
  { id: "m1", label: "M1 button", note: "Default: SteamOS behavior." },
  { id: "m2", label: "M2 button", note: "Default: SteamOS behavior." },
];

/** The button choices apply only while mapping is supported and on; Restore defaults needs support only. */
export const mappingEditable = status => status?.supported === true && status.enabled === true;

/** What "Settings for <game>" offers, and what the running game uses. */
export const USES = [{ id: "global", label: "Global" }, { id: "game", label: "This game" }];
export const gameUse = status => status?.per_game ? "game" : "global";
/** Whose buttons the status shows, as a change names it: the game with its own ones, else "". */
export const scope = status => status?.per_game ? status.app_id : "";

/** A pressed button holds the saved change back; it applies by itself after the release. */
export const RELEASE_NOTE = "Release the button to finish the change.";
export const enableNote = status => status?.waiting ? RELEASE_NOTE : `Change what the Desktop, Page, M1 and M2 buttons do.${
  status?.enabled && !status.active ? " Waiting to reapply…" : ""}`;

const MOST_KEYS = 5;
/** What the button types; null when its action is not a macro. */
export const macroOf = (status, button) => status?.[`${button}_action`] === "macro" ? status[`${button}_macro`] || null : null;
/** How many key rows the editor shows: those in use and an empty one, up to the fifth. */
export const macroRows = macro => macro ? Math.min(MOST_KEYS, macro.keys.length + 1) : 0;
/** The id of a key by its place, "" for the empty row. */
export const macroKey = (macro, index) => macro?.keys[index] ?? "";
export const keyLabel = index => `Key ${index + 1}`;
/** A macro has at least two keys: only the later ones can be left out. */
export const keyOptions = (status, index) => (index > 1 ? [{ id: "", label: "Not used" }] : []).concat(Array.from(status?.macro_keys || []));
const macroWith = (macro, change) => Object.assign({ keys: Array.from(macro.keys), gap_ms: macro.gap_ms, together: macro.together }, change);
/** The macro with another key at this place: "" leaves it out, and one in the empty row is added. */
export const withKey = (macro, index, key) => {
  const keys = Array.from(macro.keys);
  if (key) keys.splice(index, 1, key); else keys.splice(index, 1);
  return macroWith(macro, { keys });
};
export const withGap = (macro, gap_ms) => macroWith(macro, { gap_ms });
export const withTogether = (macro, together) => macroWith(macro, { together });
export const TOGETHER_LABEL = "Press together";
export const TOGETHER_NOTE = "Holds all keys at once, for shortcuts like Ctrl+C.";
export const GAP_LABEL = "Gap between keys";
export const GAP = { min: 10, max: 1000, step: 10 };
export const MACRO_NOTE = "Some online games ban macros. Macros don't work in FPS mode.";
/** Names the editor of a button's macro: "M1 macro". */
export const macroTitle = id => BUTTONS.find(button => button.id === id).label.replace(" button", " macro");
/** The macro in one line: "A → Right arrow · 200 ms", or "Ctrl + C" for keys pressed together. */
export const macroPreview = (status, macro) => {
  const keys = Array.from(macro.keys, id => Array.from(status.macro_keys || []).find(key => key.id === id)?.label ?? id);
  return macro.together ? keys.join(" + ") : `${keys.join(" → ")} · ${macro.gap_ms} ms`;
};

export const CONTROLLER_TITLE = "Controller type";
export const CONTROLLER_LABEL = "Steam sees";
export const KEEP_TITLE = "Keep this controller?";
export const LIMITS_TITLE = "Other than Steam Deck";
const kinds = status => Array.from(status?.controllers || []);

/** Only a real choice is shown. */
export const controllerShown = status => kinds(status).length > 1;
/** The kind on trial, or the saved one. */
export const controllerValue = status => status?.controller_trial?.id || status?.controller;
export const controllerLabel = (status, id) => kinds(status).find(kind => kind.id === id)?.label || "Unknown";

/** Why the choice does not run now, else what to know before a change. */
export const controllerNote = status => status?.controller_error
  || (status?.controller_active && status.controller_active !== controllerValue(status) ? "Not active: Steam sees another controller type now."
    : "Close your game before you change this. Steam keeps a separate layout for each type.");
export const limitsNote = status => `M1 and M2 work only with an action set above, and Zoom and Screenshot work differently.${
  kinds(status).some(kind => kind.id === "xbox-elite") ? " Xbox Elite has no gyro or touchpad." : ""}`;
export const trialLeft = status => `${status?.controller_trial?.seconds_left ?? 0} s left`;
