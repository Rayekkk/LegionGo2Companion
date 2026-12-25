// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Types of vibration.mjs for the Decky panel (the Desktop app imports the module from QML).
export const LEVELS: string[];
export const LEVELS_SHORT: string[];
export const FALLBACK_MODES: string[];
export function modeLabel(raw: string): string;
export function modeShort(raw: string): string;
export function driverNotice(status: { found?: boolean } | null | undefined): [string, string] | null;
export function strengthOnly(device?: { console?: string | null } | null): boolean;
export function betaText(settings?: { configured?: boolean } | null): string;
export function gameUse(settings?: { overwrite?: boolean } | null): "global" | "game";
export function touchpadStrengthEditable(settings?: { touchpadEnabled?: boolean } | null): boolean;
export function failureText(what: string, error?: string): string;
