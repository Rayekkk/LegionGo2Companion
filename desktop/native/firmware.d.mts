// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Types of firmware.mjs for the Decky panel (the Desktop app imports the module from QML).
type Component = { label: string; installed: string; available: string; newer: boolean };
export const PHASE_LABELS: Record<string, string>;
export const BUSY_LABELS: Record<string, string>;
export const RISK_NOTICE: { title: string; text: string };
export function installConfirm(status?: { components?: Component[] } | null): { title: string; ok: string; text: string };
export function firmwareNote(status?: { phase?: string } | null): string;
