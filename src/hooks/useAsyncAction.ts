/**
 * The control state machine (UX journey §3.9).
 *
 * Every async control follows the same lifecycle:
 *
 *   idle ──activate──▶ busy ──success──▶ ok
 *                       │
 *                       └──failure──▶ error
 *
 * This hook owns that lifecycle so no control is ever silently inert: a caller
 * gets `busy` to disable itself, `error` to render a translated message, and
 * `reset` to return to idle.
 */

import { useCallback, useEffect, useRef, useState } from "react";

import { toCommandError } from "@/lib/api";
import type { CommandError } from "@/lib/types";

export type ActionStatus = "idle" | "busy" | "ok" | "error";

export interface AsyncAction<Args extends unknown[], T> {
  status: ActionStatus;
  /** True while the action is running. */
  busy: boolean;
  /** The last error, translated at the call site. */
  error: CommandError | null;
  /** The last successful result, or `null`. */
  result: T | null;
  /** Run the action. Resolves to the result, or `null` on failure. */
  run: (...args: Args) => Promise<T | null>;
  /** Return to idle, clear the error, and drop any in-flight run's result. */
  reset: () => void;
}

export function useAsyncAction<Args extends unknown[], T>(
  action: (...args: Args) => Promise<T>,
): AsyncAction<Args, T> {
  const [status, setStatus] = useState<ActionStatus>("idle");
  const [error, setError] = useState<CommandError | null>(null);
  const [result, setResult] = useState<T | null>(null);

  // Bumped by `reset` so an in-flight run that resolves afterwards knows its
  // result is no longer wanted (e.g. the selected instrument changed) and is
  // dropped instead of repopulating the reset state.
  const generationRef = useRef(0);

  // Keep the latest action without making `run` change identity every render,
  // so callers can safely list `run` in their own dependency arrays.
  const actionRef = useRef(action);
  useEffect(() => {
    actionRef.current = action;
  });

  const run = useCallback(async (...args: Args): Promise<T | null> => {
    const requestGeneration = generationRef.current;
    setStatus("busy");
    setError(null);
    try {
      const value = await actionRef.current(...args);
      // A `reset` since this run started means the result is no longer
      // wanted; drop it instead of overwriting the reset state.
      if (generationRef.current !== requestGeneration) return null;
      setResult(value);
      setStatus("ok");
      return value;
    } catch (err) {
      if (generationRef.current !== requestGeneration) return null;
      setError(toCommandError(err));
      setStatus("error");
      return null;
    }
  }, []);

  const reset = useCallback(() => {
    // Invalidate any in-flight run first: it belongs to state this reset
    // clears, so its late resolve must not repopulate the result.
    generationRef.current += 1;
    setStatus("idle");
    setError(null);
  }, []);

  return { status, busy: status === "busy", error, result, run, reset };
}
