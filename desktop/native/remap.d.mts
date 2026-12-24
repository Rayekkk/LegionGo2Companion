// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Types of remap.mjs for the Decky panel (the Desktop app imports the module from QML).
type Status = { supported?: boolean; enabled?: boolean; active?: boolean };
export const BUTTONS: { id: "desktop" | "page" | "m1" | "m2"; label: string; note: string }[];
export function mappingEditable(status?: Status | null): boolean;
export function enableNote(status?: Status | null): string;
