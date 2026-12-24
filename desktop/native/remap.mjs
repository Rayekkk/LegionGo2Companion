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

export const enableNote = status => `Change what the Desktop, Page, M1 and M2 buttons do.${
  status?.enabled && !status.active ? " Waiting to reapply…" : ""}`;
