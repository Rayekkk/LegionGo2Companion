// SPDX-License-Identifier: BSD-3-Clause
// Shared from DeckyKit (shared/frontend/steamInternals.ts): change it there, then `kit sync`.
//
// Sources: LegionGo2Companion and Ayaneo3Companion src/shared.tsx (running app watcher, resume from suspend through
// SleepManager with the legacy call as a fallback), their RGB sliders (Steam's SliderTrack class).
// Steam client internals that are not Decky's API, in one place: after a Steam update breaks one of them, fix it here
// and `kit sync`. Types are in steam.d.ts.
// Guarantees: watchRunningApp feeds every client the foreground app now, every 2 s, after app lifetime events and
// on resume from suspend, with one timer and one set of Steam subscriptions for all clients, all released when the
// last client leaves; runningApp never throws (null when nothing runs or the router is missing); a missing resume
// notification is said in the console once per start instead of failing silently; a Steam registration answered
// with an object or a function is unsubscribed either way.
// Deliberately not here: what a client does with the app (gating, RPC), Steam APIs typed in steam.d.ts that a plugin
// calls once (launch options, store URLs).
import { findModuleExport, gamepadSliderClasses, Router } from "@decky/ui";

/** Steam's slider track class. @decky/ui 5 dropped it from its types; Steam still has it (Decky 3.3.1, 2026-12-08). */
export const SLIDER_TRACK = (gamepadSliderClasses as Record<string, string>).SliderTrack;

export type RunningApp = { appid: string | number; display_name?: string };
/** A module fed by the game watcher; it keeps its own state, gating and RPC. */
export type GameClient = { check(app: RunningApp | null): Promise<void>; resume(): void };

const gameClients = new Set<GameClient>();
let gameGeneration = 0;
let gameTimer: ReturnType<typeof setInterval> | undefined;
let gameUnsubs: Array<() => void> = [];
const lateChecks = new Set<ReturnType<typeof setTimeout>>();

/** Router.MainRunningApp, or null when nothing runs or the router is unavailable. */
export const runningApp = (): RunningApp | null => {
  try {
    const app = (Router as any)?.MainRunningApp;
    return app?.appid ? app : null;
  } catch {
    return null;
  }
};

/** One Router read, handed to every watching module. */
const checkRunningApp = () => {
  const app = runningApp();
  return Promise.all([...gameClients].map((client) => client.check(app)));
};

/** Steam's registration as an unsubscribe function: it returns an object with unregister() or a plain function. */
const asUnsub = (reg: SteamUnregister | null | undefined): (() => void) | null => {
  if (typeof reg === "function") return reg;
  if (typeof reg?.unregister === "function") return () => reg.unregister();
  return null;
};

/**
 * Subscribe to resume-from-suspend. Returns an unsubscribe function, or null
 * when the client offers no way to hear about it.
 *
 * `SteamClient.System.RegisterForOnResumeFromSuspend` was removed from the
 * Steam client in the September 2025 beta. Optional chaining meant calling it
 * silently did nothing - confirmed on the device, where two suspend cycles
 * produced no callback and no error. The replacement lives on a SleepManager
 * module, reachable either as a global or through the webpack exports; the
 * legacy call stays as a fallback for older clients.
 */
function onResumeFromSuspend(log: string, handler: () => void): (() => void) | null {
  const isSleepManager = (e: unknown) => {
    const candidate = e as SteamSleepManager | null;
    return !!candidate && typeof candidate === "object" &&
      (typeof candidate.RegisterForNotifyResumeFromSuspend === "function" ||
        typeof candidate.NotifyResumeFromSuspend === "function");
  };

  try {
    const mgr: SteamSleepManager | undefined = window.SleepManager ?? findModuleExport(isSleepManager);
    const unsub = asUnsub(mgr?.RegisterForNotifyResumeFromSuspend?.(handler));
    if (unsub) return unsub;
  } catch (e) {
    console.warn(`[${log}] game_watcher.resume_lookup_failed`);
  }

  try {
    const unsub = asUnsub(window.SteamClient?.System?.RegisterForOnResumeFromSuspend?.(handler));
    if (unsub) return unsub;
  } catch (e) {
    console.warn(`[${log}] game_watcher.legacy_resume_registration_failed`);
  }

  // Said out loud rather than swallowed: this going quiet again is exactly how
  // the previous registration rotted unnoticed.
  console.warn(`[${log}] no resume-from-suspend notification available; `
    + "TDP and vibration will be restored by the backend loops instead");
  return null;
}

function startGameWatch(log: string) {
  const generation = ++gameGeneration;
  const live = () => generation === gameGeneration;
  try {
    const reg = window.SteamClient?.GameSessions?.RegisterForAppLifetimeNotifications?.(() => {
      if (!live()) return;
      // Router.MainRunningApp lags the notification slightly.
      const timer = setTimeout(() => {
        lateChecks.delete(timer);
        if (live()) void checkRunningApp();
      }, 300);
      lateChecks.add(timer);
    });
    const unsub = asUnsub(reg);
    if (unsub) gameUnsubs.push(unsub);
  } catch (e) {
    console.warn(`[${log}] game_watcher.app_notifications_unavailable`);
  }
  // Decky has no backend resume hook, so this notification is the only way to
  // restore SMU limits and controller settings before the backend loops notice.
  const offResume = onResumeFromSuspend(log, () => {
    if (live()) gameClients.forEach((client) => client.resume());
  });
  if (offResume) gameUnsubs.push(offResume);
  // Router.MainRunningApp can change without a lifetime event firing.
  gameTimer = setInterval(() => void checkRunningApp(), 2000);
}

function stopGameWatch() {
  gameGeneration += 1;
  for (const timer of lateChecks) clearTimeout(timer);
  lateChecks.clear();
  if (gameTimer) clearInterval(gameTimer);
  gameTimer = undefined;
  for (const off of gameUnsubs) {
    try {
      off();
    } catch {
      /* the subscription may already be gone */
    }
  }
  gameUnsubs = [];
}

/**
 * Feed `client` the foreground app: now, every 2 s and after app lifetime
 * events, plus resume-from-suspend. One timer and one set of Steam
 * subscriptions serve every module. `log` names the plugin in console warnings.
 * Returns the unsubscribe.
 */
export function watchRunningApp(log: string, client: GameClient): () => void {
  if (!gameClients.size) startGameWatch(log);
  gameClients.add(client);
  void client.check(runningApp());
  return () => {
    if (gameClients.delete(client) && !gameClients.size) stopGameWatch();
  };
}
