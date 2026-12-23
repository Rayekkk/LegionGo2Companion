// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Types of battery.mjs for the Decky panel (the Desktop app imports the module from QML).
type Protection = { supported?: boolean; managed?: boolean; enabled?: boolean | null; requested_enabled?: boolean | null; recovery_pending?: boolean; mode_conflict?: boolean };
type Levels = { left?: number | null; right?: number | null; connection_left?: string | null; connection_right?: string | null };
export function levelText(value: unknown): string;
export function controllersText(levels?: Levels | null): string;
export function protectionChecked(status?: Protection | null): boolean;
export function protectionLocked(status?: Protection | null): boolean;
export function protectionNote(status?: Protection | null): string;
export function resetShown(status?: Protection | null): boolean;
export function choiceInterrupted(status?: Protection | null): boolean;
export const FINISH_LABEL: string;
export const FINISH_DONE: string;
export const INTERRUPTED_TITLE: string;
export function interruptedText(status?: Protection | null): string;
export const RESET_LABEL: string;
export const RESET_NOTE: string;
export const RESET_DONE: string;
