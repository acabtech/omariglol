/**
 * Omawave panel (plans/0.2.0-usb-omawave.md §M7–M8).
 *
 * Loads either a raw digital sample file through the bounded capture session
 * or an analog waveform CSV, and shows the downsampled result in the Omawave
 * canvas. The view window (`start..end`) is what zooming and panning change:
 * the canvas re-renders that window from the source, so zooming reveals real
 * samples instead of stretching pixels.
 */

import { useCallback, useEffect, useRef, useState } from "react";

import { Field, NumberInput, Select, TextInput } from "@/components/Field";
import { Omawave } from "@/components/Omawave";
import { Section } from "@/components/Section";
import { Button, ErrorAlert, ProgressBar } from "@/components/ui";
import * as api from "@/lib/api";
import { toCommandError } from "@/lib/api";
import type {
  AnalogRender,
  CaptureProgress,
  CommandError,
  DigitalRender,
  RenderBlock,
} from "@/lib/types";

type Mode = "digital" | "analog";

/** One opened source; re-renders reuse it. */
interface CaptureInput {
  mode: Mode;
  path: string;
  channels: number;
  sampleRate: number;
}

/** The smallest window zooming will go to, in samples. */
const MIN_WINDOW = 16;

/**
 * Fold one live column block into the running render.
 *
 * Blocks arrive in order (`from_column` is the previous `to_column`), so the
 * existing columns are kept and the new slice overwrites its range.
 */
function mergeBlock(
  current: DigitalRender | null,
  block: RenderBlock,
): DigitalRender {
  const base: DigitalRender =
    current && current.width === block.width && current.samples === block.total
      ? current
      : {
          sample_rate_hz: block.sample_rate_hz,
          samples: block.total,
          start: 0,
          end: block.total,
          width: block.width,
          traces: block.traces.map((trace) => ({
            channel: trace.channel,
            columns: Array.from({ length: block.width }, () => ({
              high: false,
              low: false,
            })),
          })),
        };
  const traces = base.traces.map((trace) => ({
    ...trace,
    columns: trace.columns.slice(),
  }));
  block.traces.forEach((incoming, traceIndex) => {
    const target = traces[traceIndex];
    if (!target) return;
    incoming.columns.forEach((column, offset) => {
      const index = block.from_column + offset;
      if (index < target.columns.length) target.columns[index] = column;
    });
  });
  return { ...base, traces };
}

export default function OmawaveSection() {
  const [mode, setMode] = useState<Mode>("digital");
  const [path, setPath] = useState("");
  const [channels, setChannels] = useState(8);
  const [sampleRate, setSampleRate] = useState(1_000_000);
  const [width, setWidth] = useState(800);

  const [capture, setCapture] = useState<CaptureInput | null>(null);
  const [view, setView] = useState<{ start: number; end: number } | null>(null);
  const [trigger, setTrigger] = useState<number | null>(null);
  const [render, setRender] = useState<DigitalRender | null>(null);
  const [live, setLive] = useState<DigitalRender | null>(null);
  const [analog, setAnalog] = useState<AnalogRender | null>(null);
  const [cursor, setCursor] = useState<number | null>(null);
  const [progress, setProgress] = useState<CaptureProgress | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<CommandError | null>(null);
  // True while a streaming capture is in flight, so late block events after
  // the final render cannot overwrite it.
  const streamingRef = useRef(false);

  useEffect(() => {
    let stops: Array<() => void> = [];
    let disposed = false;
    void Promise.all([
      api.onCaptureProgress((next) => setProgress(next)),
      api.onCaptureBlock((block) => {
        if (!streamingRef.current) return;
        setLive((current) => mergeBlock(current, block));
      }),
    ]).then((unlisteners) => {
      if (disposed) unlisteners.forEach((stop) => stop());
      else stops = unlisteners;
    });
    return () => {
      disposed = true;
      stops.forEach((stop) => stop());
    };
  }, []);

  // One debounced render per window/trigger/width change. The first render
  // (capture just set, view null) establishes the full window.
  useEffect(() => {
    if (!capture) return;
    const timer = setTimeout(() => {
      const streaming = capture.mode === "digital" && view === null;
      streamingRef.current = streaming;
      if (streaming) setLive(null);
      setBusy(true);
      void (async () => {
        try {
          if (capture.mode === "digital") {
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
            setLive(null);
            setAnalog(null);
            setView(
              (current) =>
                current ?? {
                  start: next.start,
                  end: Math.max(next.start + 1, next.end),
                },
            );
          } else {
            const next = await api.waveformRenderFile({
              path: capture.path,
              width,
              start: view?.start,
              end: view?.end,
            });
            setAnalog(next);
            setRender(null);
            setLive(null);
            setView(
              (current) =>
                current ?? {
                  start: next.start,
                  end: Math.max(next.start + 1, next.end),
                },
            );
          }
        } catch (err) {
          setLive(null);
          setError(toCommandError(err));
        } finally {
          streamingRef.current = false;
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
    setLive(null);
    setAnalog(null);
    setView(null);
    setTrigger(null);
    setCursor(null);
    setProgress(null);
    setCapture({ mode, path: file, channels, sampleRate });
  }, [mode, path, channels, sampleRate]);

  const totalSamples = render?.samples ?? analog?.samples ?? 0;

  const zoom = useCallback(
    (factor: number, anchor?: number) => {
      setView((current) => {
        if (!current || totalSamples === 0) return current;
        const span = current.end - current.start;
        const at = anchor ?? Math.round((current.start + current.end) / 2);
        const nextSpan = Math.max(
          MIN_WINDOW,
          Math.min(totalSamples, Math.round(span * factor)),
        );
        const fraction = span > 0 ? (at - current.start) / span : 0.5;
        let start = Math.round(at - fraction * nextSpan);
        start = Math.max(0, Math.min(start, totalSamples - nextSpan));
        return { start, end: start + nextSpan };
      });
    },
    [totalSamples],
  );

  const pan = useCallback(
    (delta: number) => {
      setView((current) => {
        if (!current || totalSamples === 0) return current;
        const span = current.end - current.start;
        const start = Math.max(
          0,
          Math.min(current.start + delta, totalSamples - span),
        );
        return { start, end: start + span };
      });
    },
    [totalSamples],
  );

  const fit = useCallback(() => {
    if (totalSamples > 0) setView({ start: 0, end: totalSamples });
  }, [totalSamples]);

  const span = view ? view.end - view.start : 0;
  const step = Math.max(1, Math.round(span / 4));
  const percent =
    progress && progress.total
      ? Math.min(100, Math.round((progress.samples / progress.total) * 100))
      : null;
  const digital = capture?.mode !== "analog";

  return (
    <Section
      id="omawave"
      title="Omawave"
      description="View a digital capture or an analog waveform file."
      actions={
        <Button
          variant="primary"
          onClick={load}
          disabled={busy || !path.trim()}
        >
          {busy ? "Loading…" : "Render"}
        </Button>
      }
    >
      {error && <ErrorAlert title="Capture failed" error={error} />}

      <div className="omawave__controls">
        <Field label="Source" htmlFor="omawave-mode">
          <Select
            id="omawave-mode"
            value={mode}
            onChange={(event) => setMode(event.target.value as Mode)}
          >
            <option value="digital">Digital sample file</option>
            <option value="analog">Analog waveform CSV</option>
          </Select>
        </Field>
        <Field
          label="File"
          htmlFor="omawave-path"
          help={
            digital
              ? "Raw interleaved bytes, one per time step (SUMP wire format)."
              : "A time_s,voltage_v CSV, as `riglol capture --csv` writes."
          }
        >
          <TextInput
            id="omawave-path"
            value={path}
            placeholder={digital ? "/tmp/capture.bin" : "/tmp/ch1.csv"}
            onChange={(event) => setPath(event.target.value)}
          />
        </Field>
        {digital && (
          <Field label="Channels" htmlFor="omawave-channels">
            <NumberInput
              id="omawave-channels"
              min={1}
              max={8}
              value={channels}
              onChange={(event) => setChannels(Number(event.target.value) || 1)}
            />
          </Field>
        )}
        {digital && (
          <Field label="Sample rate (Hz)" htmlFor="omawave-rate">
            <NumberInput
              id="omawave-rate"
              min={1}
              value={sampleRate}
              onChange={(event) =>
                setSampleRate(Number(event.target.value) || 1)
              }
            />
          </Field>
        )}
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
        <Button onClick={() => zoom(0.5)} disabled={!render && !analog}>
          Zoom in
        </Button>
        <Button onClick={() => zoom(2)} disabled={!render && !analog}>
          Zoom out
        </Button>
        <Button onClick={fit} disabled={totalSamples === 0}>
          Fit
        </Button>
        <Button onClick={() => pan(-step)} disabled={totalSamples === 0}>
          ◀ Pan
        </Button>
        <Button onClick={() => pan(step)} disabled={totalSamples === 0}>
          Pan ▶
        </Button>
        {digital && (
          <>
            <Button
              onClick={() => setTrigger(cursor)}
              disabled={cursor === null}
            >
              Trigger at cursor
            </Button>
            <Button
              onClick={() => setTrigger(null)}
              disabled={trigger === null}
            >
              Clear trigger
            </Button>
          </>
        )}
        {view && totalSamples > 0 && (
          <span className="panel__count mono">
            {view.start}–{view.end} of {totalSamples}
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
        render={live ?? render}
        analog={analog}
        cursor={cursor}
        onCursor={setCursor}
        onZoom={zoom}
        onPan={pan}
      />
    </Section>
  );
}
