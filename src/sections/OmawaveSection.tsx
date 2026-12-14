/**
 * Omawave panel (plans/0.2.0-usb-omawave.md §M7–M8).
 *
 * Opens a raw sample file as a capture source, streams it through the bounded
 * capture session (progress arrives as `capture:progress` events) and shows
 * the downsampled result in the Omawave canvas.
 */

import { useCallback, useEffect, useState } from "react";

import { Field, NumberInput, TextInput } from "@/components/Field";
import { Omawave } from "@/components/Omawave";
import { Section } from "@/components/Section";
import { Button, ErrorAlert, ProgressBar } from "@/components/ui";
import * as api from "@/lib/api";
import { toCommandError } from "@/lib/api";
import type { CaptureProgress, CommandError, DigitalRender } from "@/lib/types";

export default function OmawaveSection() {
  const [path, setPath] = useState("");
  const [channels, setChannels] = useState(8);
  const [sampleRate, setSampleRate] = useState(1_000_000);
  const [width, setWidth] = useState(800);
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

  const load = useCallback(async () => {
    const file = path.trim();
    if (!file) return;
    setBusy(true);
    setError(null);
    setRender(null);
    setCursor(null);
    setProgress(null);
    try {
      setRender(
        await api.captureRenderFile({
          path: file,
          channels,
          sample_rate_hz: sampleRate,
          width,
        }),
      );
    } catch (err) {
      setError(toCommandError(err));
    } finally {
      setBusy(false);
    }
  }, [path, channels, sampleRate, width]);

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
          onClick={() => void load()}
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

      <Omawave render={render} cursor={cursor} onCursor={setCursor} />
    </Section>
  );
}
