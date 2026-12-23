// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Types of modules.mjs for the Decky panel (the Desktop app imports the module from QML).
type Name = "tdp" | "fan" | "vibration" | "rgb" | "remap" | "controller" | "battery" | "display" | "wifi";
type Entry = { applicable?: boolean | null; enabled?: boolean; ready?: boolean; pending?: boolean; maintenance?: boolean; starting?: boolean; error?: string; note?: string };
export const MODULE_LABELS: Record<Name, string>;
export const MODULES_NOTE: string;
export function moduleStartingText(entry?: Entry | null): string;
export function moduleChecked(entry?: Entry | null): boolean;
export function moduleLocked(entry?: Entry | null): boolean;
type Device = { console?: string | null; model?: string | null; firmware?: boolean; power_led?: boolean; controller_driver?: boolean };
export function moduleNote(name: string, entry?: Entry | null, device?: Device | null): string;
export function moduleShown(entry?: Entry | null): boolean;
export function consoleDetecting(modules?: Record<string, Entry | null | undefined> | null): boolean;
export function cleanupRetryShown(entry?: Entry | null): boolean;
export function startRetryShown(entry?: Entry | null): boolean;
export const FAN_BETA_TEXT: string;
export function betaNoticeTitle(device?: Device | null): string;
export function betaNoticeText(device?: Device | null): string;
