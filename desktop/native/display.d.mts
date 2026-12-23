// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Types of display.mjs for the Decky panel (the Desktop app imports the module from QML).
type State = { steamos_update_needed?: boolean; edid_fix?: boolean; edid_patched?: boolean; edid_game_nits?: number;
  edid_reason?: string };
export const EDID_FIX_LABEL: string;
export const EDID_FIX_NOTE: string;
export function steamosNotice(state?: State | null): string;
export function edidUnneeded(state?: State | null): boolean;
export function edidStatus(state?: State | null): string;
