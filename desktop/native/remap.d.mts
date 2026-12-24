// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Types of remap.mjs for the Decky panel (the Desktop app imports the module from QML).
export type Macro = { keys: string[]; gap_ms: number; together: boolean };
export type ButtonId = "desktop" | "page" | "m1" | "m2";
type Status = {
  supported?: boolean; enabled?: boolean; active?: boolean; waiting?: boolean;
  app_id?: string; per_game?: boolean;
  controllers?: { id: string; label: string }[]; controller?: string; controller_active?: string | null;
  controller_trial?: { id: string; seconds_left: number } | null; controller_error?: string;
  macro_keys?: { id: string; label: string }[];
} & { [button in ButtonId as `${button}_action`]?: string } & { [button in ButtonId as `${button}_macro`]?: Macro | null };
export const BUTTONS: { id: ButtonId; label: string; note: string }[];
export function mappingEditable(status?: Status | null): boolean;
export const USES: { id: string; label: string }[];
export function gameUse(status?: Status | null): "global" | "game";
export function scope(status?: Status | null): string;
export const RELEASE_NOTE: string;
export function enableNote(status?: Status | null): string;
export function macroOf(status: Status | null | undefined, button: ButtonId): Macro | null;
export function macroRows(macro: Macro | null): number;
export function macroKey(macro: Macro | null, index: number): string;
export function keyLabel(index: number): string;
export function keyOptions(status: Status | null | undefined, index: number): { id: string; label: string }[];
export function withKey(macro: Macro, index: number, key: string): Macro;
export function withGap(macro: Macro, gap_ms: number): Macro;
export function withTogether(macro: Macro, together: boolean): Macro;
export const TOGETHER_LABEL: string;
export const TOGETHER_NOTE: string;
export const GAP_LABEL: string;
export const GAP: { min: number; max: number; step: number };
export const MACRO_NOTE: string;
export function macroTitle(id: ButtonId): string;
export function macroPreview(status: Status, macro: Macro): string;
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
