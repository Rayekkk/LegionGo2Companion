// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Types of fan.mjs for the Decky panel (the Desktop app imports the module from QML).
type Curve = [number, number][];
type Limits = { min_rpm: number; last_min_rpm: number; max_rpm: number; step: number };
export const STARTING_STUCK_MS: number;
export function curveName(name: string): string;
export function saveLabel(scope: string): string;
export function pointText(index: number, count: number, temperature: number, speed: string): string;
export function readingFresh(readings: { valid?: boolean; age_seconds?: number } | undefined, transportAge: number): boolean;
export function speedText(rpm: number | undefined, unit: string | undefined, maxRpm: number | undefined): string;
export function fanStatus(state: object | undefined, startingFor?: number): { headline: string; detail: string; starting?: boolean };
export function canTakeOver(state: object | undefined): boolean;
export const TAKE_OVER_NOTE: string;
export function curveFirst(dirty: boolean, review: boolean | undefined): string;
export function assignmentNote(dirty: boolean, review: boolean | undefined): string;
export function openingScope(state: object | undefined): string;
export function editPoint(curve: Curve, index: number, axis: 0 | 1, value: number, limits: Limits): Curve;
export const SAME_SPEED: string;
export function sameSpeed(curve: Curve, index: number, limits: Limits): Curve;
export function sameSpeedNote(curve: Curve, index: number, limits: Limits, label: (rpm: number) => string): string;
export function nudgeSpeed(rpm: number, delta: number, minRpm: number): number;
