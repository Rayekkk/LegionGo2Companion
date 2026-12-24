// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

import { callable, useQuickAccessVisible } from "@decky/api";
import {
  ButtonItem,
  DropdownItem,
  DropdownOption,
  PanelSection,
  PanelSectionRow,
  SliderField,
} from "@decky/ui";
import { FC, Fragment, useCallback, useEffect, useRef, useState } from "react";
import type { Result } from "@rayek/deckykit/frontend/result";
import { CALL_LIMIT_MS, mutationQueue, rpc, runningApp, watchRunningApp } from "./shared";
import { colors, infoRow, notify as toast, SectionLink, statusPlaceholder, Switch } from "@rayek/deckykit/frontend/ui";
import {
  BUTTONS, CONTROLLER_LABEL, CONTROLLER_TITLE, GAP, GAP_LABEL, KEEP_TITLE, LIMITS_TITLE, MACRO_NOTE, RELEASE_NOTE, TOGETHER_LABEL,
  TOGETHER_NOTE, controllerLabel, controllerNote, controllerShown, controllerValue, enableNote, gameUse, keyLabel, keyOptions,
  limitsNote, macroKey, macroOf, macroPreview, macroRows, mappingEditable, scope, trialLeft, USES, withGap, withKey, withTogether,
  type ButtonId, type Macro,
} from "../desktop/native/remap.mjs";
import { scopeNote } from "../desktop/native/tdp.mjs";

interface ActionOption {
  id: string;
  label: string;
}

export interface RemapStatus {
  supported: boolean;
  enabled: boolean;
  active: boolean;
  drift: boolean;
  /** A pressed button holds the saved change back. */
  waiting: boolean;
  desktop_action: string;
  page_action: string;
  m1_action: string;
  m2_action: string;
  /** What a button with the action "macro" types, else null. */
  desktop_macro: Macro | null;
  page_macro: Macro | null;
  m1_macro: Macro | null;
  m2_macro: Macro | null;
  macro_keys: ActionOption[];
  /** The running game, "" for none, and whether it uses its own buttons: the actions above are those in use. */
  app_id: string;
  per_game: boolean;
  actions: ActionOption[];
  /** The kinds of virtual controller on offer. */
  controllers: ActionOption[];
  controller: string;
  controller_active: string | null;
  controller_trial: { id: string; seconds_left: number } | null;
  controller_error: string;
  reason?: string;
  error?: string;
}

// A change answers D2 itself: the new status, also with a refusal (a refusal before any change has none).
type RemapResult = Result<RemapStatus>;
const UNCONFIRMED = "The mapping could not be confirmed. Check the buttons before trying again.";

// Accepted edits survive page close. Every later menu/page snapshot follows them.
const mutations = mutationQueue();
const readRemapStatus = rpc<[], RemapStatus>("remap_get_status");
export const getRemapStatus = async () => {
  if (mutations.pending) await mutations.tail;
  return readRemapStatus();
};
const setRemapEnabled = callable<[boolean], RemapResult>("remap_set_enabled");
const setRemapAction = callable<[string, string | Macro, string], RemapResult>("remap_set_action");
const setPerGame = callable<[string, boolean], RemapResult>("remap_set_per_game");
const setActiveApp = rpc<[string], void>("remap_set_active_app");
const setController = callable<[string], RemapResult>("remap_set_controller");
const keepController = callable<[], RemapResult>("remap_keep_controller");
const restoreRemapDefaults = callable<[string], RemapResult>("remap_restore_defaults");

// The backend trusts a report for 12 seconds and looks at the processes after that.
const PUSH_INTERVAL_MS = 6000;
const gameListeners = new Set<() => void>();
let unwatch: (() => void) | undefined;

/** Tells the backend the foreground game, also with the panel closed: it sets that game's buttons. */
export const startRemapWatcher = () => {
  if (unwatch) return;
  let told: string | undefined, toldAt = 0;
  let busySince = 0; // When the call in flight started; 0 when none. One that hangs is given up.
  unwatch = watchRunningApp({
    async check(app) {
      const now = Date.now(), id = String(app?.appid || "");
      if ((busySince && now - busySince < CALL_LIMIT_MS) || (id === told && now - toldAt < PUSH_INTERVAL_MS)) return;
      busySince = now;
      try {
        await setActiveApp(id);
        if (busySince !== now) return;
        const changed = id !== told;
        told = id; toldAt = now;
        if (changed) gameListeners.forEach((listener) => listener());
      } catch { // The next tick tells it again.
      } finally { if (busySince === now) busySince = 0; }
    },
    resume() {},
  });
};
export const stopRemapWatcher = () => { unwatch?.(); unwatch = undefined; };

const gameName = (appId: string) => {
  const app = runningApp();
  return String(app?.appid) === appId && app?.display_name || `App ${appId}`;
};

// Every status lists all actions with labels, and saved actions are always one of them.
const actionLabel = (status: RemapStatus | undefined, action: string) =>
  status?.actions.find((candidate) => candidate.id === action)?.label ?? "Unknown";

export const remapSummary = (status?: RemapStatus) => {
  if (!status?.supported) return status?.reason || "Desktop, Page, M1 and M2 button actions";
  if (!status.enabled) return "Desktop, Page, M1 and M2 · system defaults";
  // One line: M1 and M2 only when they have an action.
  return BUTTONS.filter(({ id }) => id === "desktop" || id === "page" || status[`${id}_action`] !== "default")
    .map(({ id, label }) => `${label.replace(" button", "")}: ${actionLabel(status, status[`${id}_action`])}`).join(" · ");
};

/** The open "M1 macro" page: whose macro it edits, the game's (its id) or the global one (""). */
export interface OpenMacro { button: ButtonId; scope: string }

interface RemapPageProps {
  visible?: boolean;
  /** The menu (index.tsx) holds the open macro page, for its header and B. */
  macro?: OpenMacro | null;
  onMacro(open: OpenMacro | null): void;
  /** The button whose macro page was just left: its row takes the focus. */
  left?: ButtonId | null;
}

export const RemapPage: FC<RemapPageProps> = ({ visible: tabShown = true, macro: open = null, onMacro, left = null }) => {
  const visible = useQuickAccessVisible() && tabShown;
  const [status, setStatus] = useState<RemapStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  // The control whose last change failed shows that error until the next change.
  const [failed, setFailed] = useState<{control: string; text: string} | null>(null);
  const pending = useRef(0);
  const mounted = useRef(true);
  const isVisible = useRef(visible);
  const readRevision = useRef(0);
  const readInFlight = useRef(false);
  const refreshAfterRead = useRef(false);
  // The gap slider saves its last value after a short pause, or at once before another change and on leaving the page.
  const gapTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const gapWrite = useRef<(() => void) | undefined>(undefined);
  // Draws the key rows anew: a list shows what was picked until its value changes.
  const [redrawn, setRedrawn] = useState(0);
  isVisible.current = visible;
  useEffect(() => { mounted.current = true; return () => {
    mounted.current = false; readRevision.current += 1;
  }; }, []);

  const refresh = useCallback(async () => {
    if (!mounted.current || !isVisible.current || pending.current || readInFlight.current || gapWrite.current) return;
    readInFlight.current = true;
    const revision = readRevision.current;
    try {
      if (mutations.pending) await mutations.tail;
      if (!mounted.current || !isVisible.current || revision !== readRevision.current) return;
      const next = await getRemapStatus();
      if (!mounted.current || !isVisible.current || revision !== readRevision.current) return;
      setStatus(next);
      setError(next.error || "");
    } catch {
      if (mounted.current && isVisible.current && revision === readRevision.current)
        setError("Button mapping status is unavailable. Retrying while this page is open.");
    } finally {
      readInFlight.current = false;
      if (refreshAfterRead.current) { refreshAfterRead.current = false; void refresh(); }
    }
  }, []);

  const soon = !!status?.controller_trial || !!status?.waiting; // it changes within seconds
  useEffect(() => {
    if (!visible) return;
    if (readInFlight.current) refreshAfterRead.current = true;
    void refresh();
    const timer = setInterval(() => void refresh(), soon ? 1000 : 10000);
    return () => { clearInterval(timer); readRevision.current += 1; };
  }, [refresh, visible, soon]);

  // The buttons of another game are in use now.
  useEffect(() => {
    const changed = () => {
      if (readInFlight.current) refreshAfterRead.current = true;
      void refresh();
    };
    gameListeners.add(changed);
    return () => { gameListeners.delete(changed); };
  }, [refresh]);

  const flushGap = useCallback(() => {
    clearTimeout(gapTimer.current);
    const write = gapWrite.current;
    gapWrite.current = undefined;
    write?.();
  }, []);
  useEffect(() => flushGap, [flushGap, open]);

  // The open page's macro, gone when the button has another action, other settings are in use or mapping is off.
  const edited = open && mappingEditable(status) && scope(status) === open.scope ? macroOf(status, open.button) : null;
  const gone = !!open && !!status && !edited;
  useEffect(() => { if (gone) onMacro(null); }, [gone]);

  const enqueue = useCallback((operation: () => Promise<RemapResult>, message: string, control: string, persistAfterClose = false) => {
    if (!mounted.current && !persistAfterClose) return Promise.resolve();
    readRevision.current += 1;
    flushGap();
    pending.current += 1;
    const run = async () => {
      let needsRefresh = false;
      if (mounted.current) { setBusy(true); setError(""); setFailed(null); }
      const fail = (text: string) => { setFailed({control, text}); toast("Button mapping", text); };
      try {
        const { ok, error, state } = await operation();
        if (!mounted.current) return;
        if (state) setStatus(state);
        else needsRefresh = true;
        if (ok) toast("Button mapping", state?.waiting ? RELEASE_NOTE : message);
        else fail(state ? error || "The controller did not confirm the new mapping." : UNCONFIRMED);
      } catch {
        needsRefresh = true;
        if (mounted.current) fail(UNCONFIRMED);
      } finally {
        mutations.done();
        pending.current -= 1;
        if (mounted.current && !pending.current) {
          setBusy(false);
          if (needsRefresh) { // Drop the optimistic dropdown value; a read already in flight predates this write.
            if (readInFlight.current) refreshAfterRead.current = true;
            void refresh();
          }
        }
      }
    };
    return mutations.push(run);
  }, [flushGap, refresh]);

  if (!status) return statusPlaceholder({ label: "Button mapping status unavailable", error, onRetry: () => void refresh() });

  const options: DropdownOption[] = status.actions.map((action) => ({
    data: action.id,
    label: action.label,
  }));
  const blocked = busy || !status.supported;

  const failure = (control: string) => failed?.control === control ? failed.text : undefined;
  const editable = (button: ButtonId) => mappingEditable(status) ? macroOf(status, button) : null;
  const macroLink = (button: ButtonId) => {
    const macro = editable(button);
    // A change that failed after its page was left shows here.
    return macro && <div style={{ marginLeft: "4px", paddingLeft: "10px", borderLeft: `2px solid ${colors.curve.border}` }}>
      <SectionLink title="Edit macro" focus={visible && left === button}
        description={failed?.control.startsWith(`${button}-`) ? failed.text : macroPreview(status, macro)}
        onOpen={() => onMacro({ button, scope: scope(status) })} />
    </div>;
  };
  const dropdown = (button: ButtonId, value: string, label: string, description: string) => (
    <PanelSectionRow>
      <DropdownItem
        label={label}
        description={failure(button) ?? description}
        strDefaultLabel={actionLabel(status, value)}
        selectedOption={value}
        rgOptions={options}
        disabled={busy || !mappingEditable(status)}
        bottomSeparator={editable(button) ? "none" : "standard"}
        onChange={(option) => {
          if (!mounted.current) return;
          const action = String(option.data);
          setStatus((current) => current ? {
            ...current,
            [`${button}_action`]: action,
          } : current);
          void enqueue(
            () => setRemapAction(button, action, scope(status)),
            `${label}: ${actionLabel(status, action)}.`,
            button,
          );
        }}
      />
    </PanelSectionRow>
  );

  const macroEditor = ({ id, label }: (typeof BUTTONS)[number], macro: Macro) => {
    const disabled = busy;
    const show = (next: Macro) => setStatus((current) => current ? { ...current, [`${id}_macro`]: next } : current);
    const write = (next: Macro, control: string, persistAfterClose = false) => enqueue(
      () => setRemapAction(id, next, scope(status)), `${label}: macro saved.`, control, persistAfterClose);
    const save = (next: Macro, control: string) => {
      if (!mounted.current) return Promise.resolve();
      show(next);
      return write(next, control);
    };
    const pick = (index: number, key: string) => {
      if (!mounted.current || key === macroKey(macro, index)) return;
      const next = withKey(macro, index, key);
      // The same key moved up into the place of the one left out.
      if (macroKey(next, index) === macroKey(macro, index)) setRedrawn((times) => times + 1);
      void save(next, `${id}-${index}`);
    };
    const game = scope(status);
    return <PanelSection>
      {error && infoRow("Button mapping status not updated", error)}
      {game && infoRow(`Settings for ${gameName(game)}`, scopeNote("game", gameName(game)))}
      {Array.from({ length: macroRows(macro) }, (_, index) => <PanelSectionRow key={index}>
        <DropdownItem
          key={redrawn}
          label={keyLabel(index)}
          description={failure(`${id}-${index}`)}
          selectedOption={macroKey(macro, index)}
          rgOptions={keyOptions(status, index).map((key) => ({ data: key.id, label: key.label }))}
          disabled={disabled}
          onChange={({ data }) => pick(index, String(data))}
        />
      </PanelSectionRow>)}
      <PanelSectionRow>
        <Switch label={TOGETHER_LABEL} description={failure(`${id}-together`) ?? TOGETHER_NOTE} checked={macro.together} disabled={disabled}
          onChange={(together) => save(withTogether(macro, together), `${id}-together`)} />
      </PanelSectionRow>
      {!macro.together && <PanelSectionRow>
        <SliderField label={GAP_LABEL} description={failure(`${id}-gap`)} value={macro.gap_ms} min={GAP.min} max={GAP.max} step={GAP.step}
          showValue valueSuffix=" ms" disabled={disabled}
          onChange={(value) => {
            if (!mounted.current) return;
            const next = withGap(macro, Math.round(value));
            readRevision.current += 1;
            show(next);
            clearTimeout(gapTimer.current);
            gapWrite.current = () => void write(next, `${id}-gap`, true);
            gapTimer.current = setTimeout(flushGap, 450);
          }} />
      </PanelSectionRow>}
      {infoRow(undefined, MACRO_NOTE)}
    </PanelSection>;
  };
  const shown = BUTTONS.find(({ id }) => id === open?.button);
  if (shown && edited) return macroEditor(shown, edited);

  return <>
  <PanelSection title="Button mapping">
    {!status.supported ? infoRow("Button mapping unavailable", status.reason || "A compatible controller was not detected.")
      : error && infoRow("Button mapping status not updated", error)}
    <PanelSectionRow>
      <Switch
        label="Enable button mapping"
        description={failure("enabled") ?? enableNote(status)}
        checked={status.enabled}
        disabled={blocked}
        onChange={(enabled) => enqueue(
          () => setRemapEnabled(enabled),
          enabled ? "Button mapping on." : "Button mapping off. The previous controller profile is back.",
          "enabled",
        )}
      />
    </PanelSectionRow>
    {status.supported && <>
      {status.enabled && !!status.app_id && <PanelSectionRow>
        <DropdownItem
          label={`Settings for ${gameName(status.app_id)}`}
          description={failure("scope") ?? scopeNote(gameUse(status), gameName(status.app_id))}
          selectedOption={gameUse(status)}
          rgOptions={USES.map(({ id, label }) => ({ data: id, label }))}
          disabled={busy}
          onChange={({ data }) => {
            if (!mounted.current || data === gameUse(status)) return;
            const own = data === "game";
            const { app_id } = status, name = gameName(app_id);
            setStatus((current) => current ? { ...current, per_game: own } : current);
            void enqueue(() => setPerGame(app_id, own),
              own ? `Only ${name} uses these buttons.` : `${name} uses the global buttons.`, "scope");
          }}
        />
      </PanelSectionRow>}
      {BUTTONS.map((button) => <Fragment key={button.id}>
        {dropdown(button.id, status[`${button.id}_action`], button.label, button.note)}
        {macroLink(button.id)}
      </Fragment>)}
      {/* The page's last row: always enabled; the mutation queue orders presses. */}
      <PanelSectionRow>
        <ButtonItem layout="below" description={failure("defaults")}
          onClick={() => void enqueue(() => restoreRemapDefaults(scope(status)), "Defaults restored.", "defaults")}>
          Restore defaults
        </ButtonItem>
      </PanelSectionRow>
    </>}
  </PanelSection>
  {controllerShown(status) && <PanelSection title={CONTROLLER_TITLE}>
    <PanelSectionRow>
      <DropdownItem
        label={CONTROLLER_LABEL}
        description={failure("controller") ?? controllerNote(status)}
        strDefaultLabel={controllerLabel(status, controllerValue(status) ?? "")}
        selectedOption={controllerValue(status)}
        rgOptions={status.controllers.map(({ id, label }) => ({ data: id, label }))}
        disabled={busy}
        onChange={(option) => {
          if (!mounted.current) return;
          const kind = String(option.data);
          setStatus((current) => current ? { ...current, controller: kind, controller_trial: null } : current);
          void enqueue(() => setController(kind), `${CONTROLLER_LABEL}: ${controllerLabel(status, kind)}.`, "controller");
        }}
      />
    </PanelSectionRow>
    {status.controller_trial && <PanelSectionRow>
      <ButtonItem layout="below" label={`${KEEP_TITLE} · ${trialLeft(status)}`}
        onClick={() => void enqueue(() => keepController(), "Controller type saved.", "controller")}>
        Keep
      </ButtonItem>
    </PanelSectionRow>}
    {infoRow(LIMITS_TITLE, limitsNote(status))}
  </PanelSection>}
  </>;
};
