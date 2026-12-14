/**
 * Omawave panel (plans/0.2.0-usb-omawave.md §M7–M8).
 *
 * Opens a raw sample file as a capture source, streams it through the bounded
 * capture session (progress arrives as `capture:progress` events) and shows
 * the downsampled result in the Omawave canvas. The view window (`start..end`)
 * is what zooming and panning change: the canvas re-renders that window from
 * the same file, so zooming reveals real samples instead of stretching pixels.
 */

import { useCallback, useEffect, useState } from "react";

import { Field, NumberInput, TextInput } from "@/components/Field";
import { Omawave } from "@/components/Omawave";
import { Section } from "@/components/Section";
import { Button, ErrorAlert, ProgressBar } from "@/components/ui";
import * as api from "@/lib/api";
import { toCommandError } from "@/lib/api";
import type { CaptureProgress, CommandError, DigitalRender } from "@/lib/types";

/** One opened sample file; re-renders reuse it. */
interface CaptureInput {
  path: string;
  channels: number;
  sampleRate: number;
}

/** The smallest window zooming will go to, in samples. */
const MIN_WINDOW = 16;

export default function OmawaveSection() {
  const [path, setPath] = useState("");
  const [channels, setChannels] = useState(8);
  const [sampleRate, setSampleRate] = useState(1_000_000);
  const [width, setWidth] = useState(800);

  const [capture, setCapture] = useState<CaptureInput | null>(null);
  const [view, setView] = useState<{ start: number; end: number } | null>(null);
  const [trigger, setTrigger] = useState<number | null>(null);
  const [render, setRender] = useState<DigitalRender | null>(null);
  const [cursor, setCursor] = useState<number | null>(null);
  const [progress, setProgress] = useState<CaptureProgress | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<CommandError | null>(null);

  useEffect(() => {
    let stop: (() => void) | undefined;
    let disposed = false;
    void api
      .onCaptureProgress((next) => setProgress(next))
      .then((unlisten) => {
        if (disposed) unlisten();
        else stop = unlisten;
      });
    return () => {
      disposed = true;
      stop?.();
    };
  }, []);

  // One debounced render per window/trigger/width change. The first render
  // (capture just set, view null) establishes the full window.
  useEffect(() => {
    if (!capture) return;
    const timer = setTimeout(() => {
      setBusy(true);
      void (async () => {
        try {
          const next = await api.captureRenderFile({
            path: capture.path,
            channels: capture.channels,
            sample_rate_hz: capture.sampleRate,
            width,
            start: view?.start,
            end: view?.end,
            trigger: trigger ?? undefined,
          });
          setRender(next);
          setView(
            (current) =>
              current ?? {
                start: next.start,
                end: Math.max(next.start + 1, next.end),
              },
          );
        } catch (err) {
          setError(toCommandError(err));
        } finally {
          setBusy(false);
        }
      })();
    }, 60);
    return () => clearTimeout(timer);
  }, [capture, view, trigger, width]);

  const load = useCallback(() => {
    const file = path.trim();
    if (!file) return;
    setError(null);
    setRender(null);
    setView(null);
    setTrigger(null);
    setCursor(null);
    setProgress(null);
    setCapture({ path: file, channels, sampleRate });
  }, [path, channels, sampleRate]);

  const zoom = useCallback(
    (factor: number, anchor?: number) => {
      setView((current) => {
        if (!current || !render || render.samples === 0) return current;
        const span = current.end - current.start;
        const at = anchor ?? Math.round((current.start + current.end) / 2);
        const nextSpan = Math.max(
          MIN_WINDOW,
          Math.min(render.samples, Math.round(span * factor)),
        );
        const fraction = span > 0 ? (at - current.start) / span : 0.5;
        let start = Math.round(at - fraction * nextSpan);
        start = Math.max(0, Math.min(start, render.samples - nextSpan));
        return { start, end: start + nextSpan };
      });
    },
    [render],
  );

  const pan = useCallback(
    (delta: number) => {
      setView((current) => {
        if (!current || !render) return current;
        const span = current.end - current.start;
        const start = Math.max(
          0,
          Math.min(current.start + delta, render.samples - span),
        );
        return { start, end: start + span };
      });
    },
    [render],
  );

  const fit = useCallback(() => {
    if (render) setView({ start: 0, end: render.samples });
  }, [render]);

  const span = view ? view.end - view.start : 0;
  const step = Math.max(1, Math.round(span / 4));
  const percent =
    progress && progress.total
      ? Math.min(100, Math.round((progress.samples / progress.total) * 100))
      : null;

  return (
    <Section
      id="omawave"
      title="Omawave"
      description="View a logic capture from a raw sample file."
      actions={
        <Button
          variant="primary"
          onClick={load}
          disabled={busy || !path.trim()}
        >
          {busy ? "Capturing…" : "Render"}
        </Button>
      }
    >
      {error && <ErrorAlert title="Capture failed" error={error} />}

      <div className="omawave__controls">
        <Field
          label="Sample file"
          htmlFor="omawave-path"
          help="Raw interleaved bytes, one per time step (SUMP wire format)."
        >
          <TextInput
            id="omawave-path"
            value={path}
            placeholder="/tmp/capture.bin"
            onChange={(event) => setPath(event.target.value)}
          />
        </Field>
        <Field label="Channels" htmlFor="omawave-channels">
          <NumberInput
            id="omawave-channels"
            min={1}
            max={8}
            value={channels}
            onChange={(event) => setChannels(Number(event.target.value) || 1)}
          />
        </Field>
        <Field label="Sample rate (Hz)" htmlFor="omawave-rate">
          <NumberInput
            id="omawave-rate"
            min={1}
            value={sampleRate}
            onChange={(event) => setSampleRate(Number(event.target.value) || 1)}
          />
        </Field>
        <Field label="Width (columns)" htmlFor="omawave-width">
          <NumberInput
            id="omawave-width"
            min={1}
            value={width}
            onChange={(event) => setWidth(Number(event.target.value) || 1)}
          />
        </Field>
      </div>

      <div className="omawave__toolbar">
        <Button onClick={() => zoom(0.5)} disabled={!render}>
          Zoom in
        </Button>
        <Button onClick={() => zoom(2)} disabled={!render}>
          Zoom out
        </Button>
        <Button onClick={fit} disabled={!render}>
          Fit
        </Button>
        <Button onClick={() => pan(-step)} disabled={!render}>
          ◀ Pan
        </Button>
        <Button onClick={() => pan(step)} disabled={!render}>
          Pan ▶
        </Button>
        <Button
          onClick={() => setTrigger(cursor)}
          disabled={cursor === null}
        >
          Trigger at cursor
        </Button>
        <Button onClick={() => setTrigger(null)} disabled={trigger === null}>
          Clear trigger
        </Button>
        {view && render && (
          <span className="panel__count mono">
            {view.start}–{view.end} of {render.samples}
          </span>
        )}
      </div>

      {progress && (
        <div className="omawave__progress">
          <ProgressBar
            value={progress.samples}
            max={progress.total ?? Math.max(1, progress.samples)}
            label="Capture progress"
          />
          <span className="panel__count mono">
            {progress.samples} samples
            {percent !== null ? ` (${percent}%)` : ""}
          </span>
        </div>
      )}

      <Omawave
        render={render}
        cursor={cursor}
        onCursor={setCursor}
        onZoom={zoom}
        onPan={pan}
      />
    </Section>
  );
}
