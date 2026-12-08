// SPDX-License-Identifier: BSD-3-Clause
// Shared from DeckyKit (shared/frontend/tabs.tsx): change it there, then `kit sync`.
//
// Switching between sibling pages with L1/R1, under a bar naming the current page and its neighbours (docs/UI.md §2).
// Guarantees: L1/R1 open the previous/next page and wrap around; a button a control already used (a curve being
// edited) is left alone; holding a bumper moves one page; Steam's legend names the neighbours; a tap on a neighbour
// opens it, and the bar never takes the gamepad focus; a page keeps its pill from slot to slot, which slides there
// (not with reduced motion); with fewer than two pages, or on a page outside the list,
// there is no bar and no bumper handling, while the page below stays mounted.
// Deliberately not here: page state, B (PageShell), unsaved-changes questions (the plugin's `onSelect`).
import { Focusable, GamepadButton, type GamepadEvent } from "@decky/ui";
import { ReactNode } from "react";
import { colors, Icon } from "./ui";

export type Tab<Id extends string = string> = { id: Id; title: string; icon: ReactNode };

const BAR = { display: "flex", alignItems: "center", gap: "4px", padding: "4px 6px 8px", boxSizing: "border-box" } as const;
const BUMPER = { flexShrink: 0, fontSize: "10px", fontWeight: 700, lineHeight: "16px", padding: "0 4px", borderRadius: "4px",
  border: `1px solid ${colors.curve.zero}`, color: colors.muted } as const;
const PILL = { position: "absolute", top: 0, height: "31px", display: "flex", alignItems: "center", justifyContent: "center",
  overflow: "hidden", borderRadius: "16px", background: colors.curve.grid, color: colors.muted } as const;
// Where each of the three pills sits, by its step from the current page; CSS moves a pill between them.
const SLOTS = {
  [-1]: { ...PILL, left: 0, width: "31px" },
  [0]: { ...PILL, left: "35px", width: "calc(100% - 70px)", background: colors.curve.border, color: colors.text,
    fontWeight: 600, fontSize: "13px" },
  [1]: { ...PILL, left: "calc(100% - 31px)", width: "31px" },
} as const;
const NAME = { overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" } as const;
const MOTION = `
.dk-tab { transition: left .2s ease-in-out, width .2s ease-in-out, background-color .2s, color .2s; animation: dk-tab-in .2s ease-in; }
.dk-tab span { transition: max-width .2s ease-in-out, margin .2s ease-in-out, opacity .2s; }
@keyframes dk-tab-in { from { opacity: 0 } }
@media (prefers-reduced-motion: reduce) { .dk-tab, .dk-tab span { transition: none; animation: none } }`;

export function BumperTabs<Id extends string>({ tabs, active, onSelect, children }:
  { tabs: Tab<Id>[]; active: string; onSelect(id: Id): void; children: ReactNode }) {
  const index = tabs.findIndex(tab => tab.id === active);
  const shown = index >= 0 && tabs.length > 1;
  const at = (step: number) => tabs[(index + step + tabs.length) % tabs.length];
  const press = (event: GamepadEvent) => {
    const { button, is_repeat } = event.detail;
    const step = button === GamepadButton.BUMPER_LEFT ? -1 : button === GamepadButton.BUMPER_RIGHT ? 1 : 0;
    if (!step || event.defaultPrevented) return;
    event.preventDefault();
    event.stopPropagation();
    if (!is_repeat) onSelect(at(step).id);
  };
  // Pills are keyed by page and drawn in list order, so React never moves one in the DOM and CSS can animate it.
  const pills = () => (tabs.length > 2 ? [-1, 0, 1] as const : [0, 1] as const)
    .map(step => ({ step, tab: at(step) }))
    .sort((a, b) => tabs.indexOf(a.tab) - tabs.indexOf(b.tab))
    .map(({ step, tab }) =>
      <div key={tab.id} className="dk-tab" style={SLOTS[step]} role={step ? "button" : undefined}
        aria-label={step ? tab.title : undefined} aria-live={step ? undefined : "polite"}
        onClick={step ? () => onSelect(tab.id) : undefined}>
        <Icon>{tab.icon}</Icon>
        <span style={{ ...NAME, maxWidth: step ? 0 : "100%", marginLeft: step ? 0 : "5px", opacity: step ? 0 : 1 }}>{tab.title}</span>
      </div>);
  // The same element with or without the bar, so a change of the list never remounts the page.
  return <Focusable onButtonDown={shown ? press : undefined}
    actionDescriptionMap={shown ? { [GamepadButton.BUMPER_LEFT]: at(-1).title, [GamepadButton.BUMPER_RIGHT]: at(1).title } : undefined}>
    {shown && <div style={BAR}>
      <style>{MOTION}</style>
      <span aria-hidden="true" style={BUMPER}>L1</span>
      <div style={{ position: "relative", flex: 1, minWidth: 0, height: "31px" }}>{pills()}</div>
      <span aria-hidden="true" style={BUMPER}>R1</span>
    </div>}
    {children}
  </Focusable>;
}
