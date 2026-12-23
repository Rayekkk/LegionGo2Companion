// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Battery rules and texts, shared by the Desktop app and the Decky panel (src/battery.tsx imports this file).

/** A reported percentage, or a dash for a missing or impossible value. */
export const levelText = value => typeof value === "number" && Number.isFinite(value) && value >= 0 && value <= 100
  ? `${Math.round(value)}%` : "—";

/** One controller: "left 80%", "left 80% (detached)" or "left —". */
const controllerShort = (side, value, connection) => {
  const level = levelText(value);
  return `${side} ${level}${connection === "detached" && level !== "—" ? " (detached)" : ""}`;
};
export const controllersText = levels => `${controllerShort("left", levels?.left, levels?.connection_left)} · ${
  controllerShort("right", levels?.right, levels?.connection_right)}`;

/** The saved choice while Companion manages charging, otherwise what the battery reports. */
export const protectionChecked = status => status?.managed && typeof status.requested_enabled === "boolean"
  ? status.requested_enabled === true : status?.enabled === true;

/** The switch waits for a known actual state and for a pending recovery (Restore previous charging mode). */
export const protectionLocked = status => !status?.supported || typeof status.enabled !== "boolean" || status.recovery_pending === true;

/** An interrupted change of a saved protection choice: setting that choice again finishes the change (the backend recovers
 *  first) and keeps it, while the plain restore would drop it. Two modes on at once still leave only by restore or reset. */
export const choiceInterrupted = status => status?.recovery_pending === true && status.managed === true
  && typeof status.requested_enabled === "boolean" && !status.mode_conflict;
export const FINISH_LABEL = "Finish charging change";
export const FINISH_DONE = "Saved protection choice applied.";
export const INTERRUPTED_TITLE = "A charging change didn't finish";
export const interruptedText = status => choiceInterrupted(status)
  ? "Finish it to go back to your saved protection choice." : "Restore the previous charging mode before changing it again.";

/** The firmware has fast charging and protection on together, so the mode cannot be read: offered only then. */
export const resetShown = status => status?.mode_conflict === true;
export const RESET_LABEL = "Reset charging mode to Standard";
export const RESET_NOTE = "Turns off fast charging and battery protection. Your saved protection choice is then applied again.";
export const RESET_DONE = "Charging mode reset to Standard.";

export function protectionNote(status) {
  const waiting = status?.managed && typeof status.requested_enabled === "boolean" && status.requested_enabled !== status.enabled;
  return `Stops charging at about 80% to protect the battery.${typeof status?.enabled !== "boolean" ? " Current state unknown."
    : waiting ? " Waiting for the battery to confirm…" : ""}`;
}
