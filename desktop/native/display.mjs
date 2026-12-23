// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Display texts, shared by the Desktop app and the Decky panel (src/display.tsx imports this file).

export const EDID_FIX_LABEL = "Fix HDR brightness in games";
export const EDID_FIX_NOTE = "Games see the screen's real HDR brightness. Restart the game after changing.";

/** SteamOS older than 3.9 has no native profile for this screen; the HDR fix works either way. */
export const steamosNotice = state => state?.steamos_update_needed
  ? "Update SteamOS to 3.9 or newer, which supports this screen natively. The HDR brightness fix below still works." : "";

/** The screen has no wrong entry to correct, as an external TV: the reason the backend gives (display.rs). */
export const edidUnneeded = state => !!state?.edid_fix && !state.edid_patched && state.edid_reason === "nothing to fix on this display";

/** What the HDR brightness fix is doing now. */
export function edidStatus(state) {
  if (!state?.edid_fix) return "Off";
  if (edidUnneeded(state)) return "Not needed on this screen";
  if (!state.edid_patched) return "Not active yet";
  return Number(state.edid_game_nits) > 0 ? `On · games see ${Number(state.edid_game_nits).toFixed(0)} nits` : "On";
}
