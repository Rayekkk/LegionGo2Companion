// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Helpers shared by the Decky pages: D2 calls, edit queues and the running app watcher (render helpers are in ui.tsx).
import { callable } from "@decky/api";
import { watchRunningApp as watch, type GameClient } from "@rayek/deckykit/frontend/steamInternals";
import { settle, type Result } from "@rayek/deckykit/frontend/result";

/**
 * callable() through the backend's D2 answers ({ok, error?, state?}): the state, also of a refusal that carries one
 * (a status read whose error stays on screen, e.g. battery or WiFi); any other refusal or failed call is thrown as an
 * Error with its text, as a rejected call was.
 */
export const rpc = <A extends unknown[], T>(name: string) => {
  const call = callable<A, Result<T>>(name);
  return (...args: A): Promise<T> => settle(call(...args)).then((answer) => {
    if (answer.ok || "state" in answer) return answer.state as T;
    throw new Error(answer.error || "Unknown error");
  });
};

/** Longer than a module start (START_LIMIT in backend/src/core/life.rs, 15 s), the longest an RPC waits before the
 * backend answers: a caller that sends one call at a time stops waiting for an older one after this. */
export const CALL_LIMIT_MS = 20000;

/** An Error's message; anything else as the fallback, or as text when there is none. */
export const errorText = (error: unknown, fallback?: string) =>
  error instanceof Error ? error.message : fallback ?? String(error);

/**
 * Accepted edits outlive the page that made them. Each module keeps one queue;
 * later snapshot reads wait for it with `if (queue.pending) await queue.tail`
 * (synchronous when idle). An operation calls `queue.done()` once it settles.
 */
export const mutationQueue = () => {
  const queue = {
    tail: Promise.resolve() as Promise<unknown>,
    pending: 0,
    push<T>(run: () => Promise<T>): Promise<T> {
      queue.pending += 1;
      const queued = queue.tail.then(run, run);
      queue.tail = queued.catch(() => undefined);
      return queued;
    },
    done() { queue.pending -= 1; },
  };
  return queue;
};

// ── Running app watcher (Steam internals: shared steamInternals.ts) ────────────────────

export { runningApp, type RunningApp } from "@rayek/deckykit/frontend/steamInternals";
/** The shared watcher, its console warnings tagged with this plugin. */
export const watchRunningApp = (client: GameClient) => watch("legiongo2companion", client);
