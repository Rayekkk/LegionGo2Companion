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

export const enableNote = status => `Change what the Desktop, Page, M1 and M2 buttons do.${
  status?.enabled && !status.active ? " Waiting to reapply…" : ""}`;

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
