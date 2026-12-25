// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Controller rules and texts, shared by the Desktop app and the Decky panel (src/controller.tsx imports this file).

// The controller Steam sees: status.type, null on a console without that choice.
export const TYPE_LABEL = "Steam sees";
export const KEEP_TITLE = "Keep this controller?";
export const LIMITS_TITLE = "Other than Steam Deck";
const STEAM_DECK = "deck-uhid";
export const typeOptions = status => Array.from(status?.type?.options || []);
/** Only a real choice is shown. */
export const typeShown = status => typeOptions(status).length > 1;
/** The type on trial, or the saved one. */
export const typeValue = status => status?.type?.trial?.id || status?.type?.chosen;
export const typeLabel = (status, id) => typeOptions(status).find(type => type.id === id)?.label || "Unknown";
/** For a summary: "" while Steam sees the usual Steam Deck controller. */
export const typeSummary = status => typeShown(status) && typeValue(status) !== STEAM_DECK
  ? `${TYPE_LABEL} ${typeLabel(status, typeValue(status))}` : "";
/** Why the choice does not run now, else what to know before a change. */
export const typeNote = status => status?.type?.error
  || (status?.type?.active && status.type.active !== typeValue(status) ? "Not active: Steam sees another controller type now."
    : "Close your game before you change this. Steam keeps a separate layout for each type.");
/** The type already shown is sent again only when it does not run. */
export const typeChange = (status, id) => id !== typeValue(status) || !!status?.type?.error
  || (!!status?.type?.active && status.type.active !== id);
export const limitsNote = status => `M1 and M2 work only with an action set in Button mapping, and Zoom and Screenshot work differently.${
  typeOptions(status).some(type => type.id === "xbox-elite") ? " Xbox Elite has no gyro or touchpad." : ""}`;
export const trialLeft = status => `${status?.type?.trial?.seconds_left ?? 0} s left`;

/** The parts of the page that are pages of their own in Decky and cards on the Desktop. */
export const SUBPAGES = { test: "Controller test", firmware: "Controller firmware" };
export const TEST_NOTE = "Move the controllers and touch the touchpad for 30 s to see live readings.";

export const SOURCE_LABELS = { system: "System default", combined: "Both controllers", left: "Left controller", right: "Right controller" };
export const sourceLabel = source => source ? SOURCE_LABELS[source] || "Unknown" : "Not confirmed";

/** A change that waits for a sleeping controller: it goes on by itself, so nothing asks to undo it.
 *  With both asleep the gyro reads as unavailable; System default still finishes. */
export const gyroFinishing = status => !!status?.recovery_pending && (status.available !== false || status.gyro_source === "system") && !status.conflict && !status.error;
export const FINISHING_TITLE = "Waiting for a controller";
export const FINISHING_TEXT = "Your choice is saved. The rest finishes when the sleeping controller wakes.";
/** The way out of what does not finish by itself. */
export const restoreShown = status => !!status?.conflict || !!status?.recovery_pending && !!status.error;

/** "Not confirmed yet…" until the backend verifies Companion's own routing on this controller
 *  (status.controlled: same device, filters and gyro reporting, nothing pending), not only matching filters. */
export const sourceNote = status => `Which controller's motion Steam uses. System default hands control back to SteamOS.${
  status?.gyro_source && status.gyro_source !== "system" && !status.controlled && !gyroFinishing(status) ? " Not confirmed yet…" : ""}`;

/** The gyro source waits for InputPlumber, for another app to give the controller back, and for the controller test to end. */
export const sourceLocked = (status, testing) => !status?.available || !!status.conflict || !!testing;

const finite = value => typeof value === "number" && Number.isFinite(value);
/** "X 12 · Y -3 · Z 840" in raw sensor counts, or a dash when nothing arrived. */
export const vectorText = value => value
  ? ["x", "y", "z"].map(axis => `${axis.toUpperCase()} ${finite(value[axis]) ? value[axis] : "—"}`).join(" · ") : "—";
export const touchText = value => !value || typeof value.is_touching !== "boolean" ? "—"
  : !value.is_touching ? "no touch"
  : `touch at ${finite(value.x) ? value.x.toFixed(2) : "—"},${finite(value.y) ? value.y.toFixed(2) : "—"}`;
/** Report rate of a test stream; a silent stream is not evidence of a faulty sensor. */
export function streamText(stream) {
  const rate = !stream?.received ? "No reports yet."
    : `${stream.reports} reports · ${finite(stream.rate_hz) ? `${stream.rate_hz.toFixed(1)} Hz` : "rate unknown"}`;
  return stream?.error ? `${stream.error} ${rate}` : rate;
}
export const SLEEP_LABEL = "Turn off after";
const SLEEP_NOTE = "Turns the detached controllers off after this long without use.";
export const SLEEP_DEFAULT = "Controller default";
const SLEEP_MINUTES = [0, 5, 10, 15, 30, 45, 60];
export const sleepText = minutes => minutes === 0 ? "Never" : `${minutes} min`;
/** Shown only where both pads have the timer (the Go S and older Go controller firmware do not). */
export const sleepShown = status => status?.sleep?.available === true;
/** The saved choice, or "default" until the user picks one: the driver can report a stale value, so none is claimed. */
export const sleepValue = status => typeof status?.sleep?.minutes === "number" ? status.sleep.minutes : "default";
export const sleepOptions = status => [
  ...(sleepValue(status) === "default" ? [{ id: "default", label: SLEEP_DEFAULT }] : []),
  ...SLEEP_MINUTES.map(id => ({ id, label: sleepText(id) })),
];
/** A real choice that differs from the saved one; picking "Controller default" again writes nothing. */
export const sleepChange = (status, value) => typeof value === "number" && SLEEP_MINUTES.includes(value) && value !== sleepValue(status);
export const sleepNote = status => status?.sleep?.error ? `${SLEEP_NOTE} ${status.sleep.error}` : SLEEP_NOTE;

export const MOUSE_LABEL = "Mouse sensitivity";
const MOUSE_NOTE = "Pointer speed while the right controller is used as a mouse.";
const MOUSE_DPI = [500, 800, 1200, 1800];
export const mouseText = dpi => `${dpi} DPI`;
/** Only where the driver tells the sensitivity or the switch; a saved choice stays visible also while it tells neither. */
export const mouseShown = status => status?.mouse?.available === true || !!status?.mouse?.switch || typeof status?.mouse?.dpi === "number";
export const mouseLocked = status => status?.mouse?.available !== true;
/** The saved choice, as for the sleep time: "default" until the user picks one. */
export const mouseValue = status => typeof status?.mouse?.dpi === "number" ? status.mouse.dpi : "default";
export const mouseOptions = status => [
  ...(mouseValue(status) === "default" ? [{ id: "default", label: SLEEP_DEFAULT }] : []),
  ...MOUSE_DPI.map(id => ({ id, label: mouseText(id) })),
];
export const mouseChange = (status, value) => typeof value === "number" && MOUSE_DPI.includes(value) && value !== mouseValue(status);
export const mouseNote = status => mouseLocked(status) ? `${MOUSE_NOTE} Not available right now.`
  : status.mouse.error ? `${MOUSE_NOTE} ${status.mouse.error}` : MOUSE_NOTE;
/** The switch on the right controller, which software cannot move. */
export const SWITCH_LABEL = "FPS switch";
export const switchShown = status => !!status?.mouse?.switch;
export const switchText = status => ({ gamepad: "Off · gamepad", fps: "On · mouse" })[status?.mouse?.switch] || "Unknown";
export const switchNote = status => status?.mouse?.switch === "fps"
  ? "The controllers now act as a keyboard and mouse, so A, B, X, Y and the right stick do nothing. Button mapping and the gyro source do not work either." : "";

const reporting = value => value === true ? "On" : value === false ? "Off" : "Unknown";
export const reportingText = status => `left ${reporting(status?.imu?.actual?.left)} · right ${reporting(status?.imu?.actual?.right)}`;
