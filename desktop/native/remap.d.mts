// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Types of remap.mjs for the Decky panel (the Desktop app imports the module from QML).
type Status = {
  supported?: boolean; enabled?: boolean; active?: boolean;
  app_id?: string; per_game?: boolean;
  controllers?: { id: string; label: string }[]; controller?: string; controller_active?: string | null;
  controller_trial?: { id: string; seconds_left: number } | null; controller_error?: string;
};
export const BUTTONS: { id: "desktop" | "page" | "m1" | "m2"; label: string; note: string }[];
export function mappingEditable(status?: Status | null): boolean;
export const USES: { id: string; label: string }[];
export function gameUse(status?: Status | null): "global" | "game";
export function scope(status?: Status | null): string;
export function enableNote(status?: Status | null): string;
export const CONTROLLER_TITLE: string;
export const CONTROLLER_LABEL: string;
export const KEEP_TITLE: string;
export const LIMITS_TITLE: string;
export function controllerShown(status?: Status | null): boolean;
export function controllerValue(status?: Status | null): string | undefined;
export function controllerLabel(status: Status | null | undefined, id: string): string;
export function controllerNote(status?: Status | null): string;
export function limitsNote(status?: Status | null): string;
export function trialLeft(status?: Status | null): string;
