/**
 * Omawave: the waveform view.
 *
 * Draws a downsampled render on a canvas. Digital renders get one row per
 * channel with a high/low band per column (a filled band marks an edge inside
 * that column); analog renders get a min/max envelope plus a trend line on a
 * voltage-scaled plot. Both share a time ruler, the trigger marker (digital),
 * and a cursor.
 *
 * It is a pure view: the capture controls and the view window live in
 * `OmawaveSection`, and the cursor is owned by the caller. The render already
 * covers a sample window (`start..end`), so zooming and panning only change
 * that window; the canvas maps absolute sample indices onto it.
 */

import { useCallback, useEffect, useRef } from "react";

import type { AnalogRender, DigitalRender } from "@/lib/types";

export interface OmawaveProps {
  /** The digital render to draw, or null. */
  render: DigitalRender | null;
  /** The analog render to draw, or null. */
  analog?: AnalogRender | null;
  /** Selected sample index, or null. */
  cursor: number | null;
  /** Called with the clicked sample index (or null left of the gutter). */
  onCursor: (sample: number | null) => void;
  /** Called on wheel zoom with a factor and the absolute anchor sample. */
  onZoom?: (factor: number, anchor: number) => void;
  /** Called while dragging with a signed sample delta. */
  onPan?: (delta: number) => void;
}

/** Left gutter for axis labels. */
const GUTTER = 56;
/** Outer padding. */
const PADDING = 8;
/** Height reserved for the time ruler. */
const RULER = 22;
/** Minimum row height per digital channel. */
const ROW = 26;
/** Height of the analog plot. */
const ANALOG_HEIGHT = 180;

/** A short time label. */
function formatTime(seconds: number): string {
  if (seconds === 0) return "0";
  if (seconds >= 1) return `${seconds.toFixed(2)} s`;
  if (seconds >= 1e-3) return `${(seconds * 1e3).toFixed(2)} ms`;
  if (seconds >= 1e-6) return `${(seconds * 1e6).toFixed(1)} µs`;
  return `${(seconds * 1e9).toFixed(0)} ns`;
}

export function Omawave({
  render,
  analog,
  cursor,
  onCursor,
  onZoom,
  onPan,
}: OmawaveProps) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const dragRef = useRef<{ x: number; moved: boolean } | null>(null);

  const digital = render && render.samples > 0 ? render : null;
  const analogView = analog && analog.samples > 0 ? analog : null;
  const totalSamples = digital?.samples ?? analogView?.samples ?? 0;
  const viewStart = digital?.start ?? analogView?.start ?? 0;
  const viewEnd = digital?.end ?? analogView?.end ?? 0;
  const viewSpan = viewEnd - viewStart;

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const parentWidth = canvas.parentElement?.clientWidth ?? 800;
    const rows = digital?.traces.length ?? 0;
    const height =
      PADDING * 2 +
      RULER +
      (analogView ? ANALOG_HEIGHT : Math.max(ROW, rows * ROW));
    const dpr = window.devicePixelRatio || 1;
    canvas.width = Math.max(1, parentWidth) * dpr;
    canvas.height = height * dpr;
    canvas.style.width = "100%";
    canvas.style.height = `${height}px`;

    const ctx = canvas.getContext("2d");
    if (!ctx) return;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    const width = Math.max(1, parentWidth);

    const styles = getComputedStyle(canvas);
    const css = (name: string, fallback: string) =>
      styles.getPropertyValue(name).trim() || fallback;
    const muted = css("--om-ui-text-muted", "#8a8f98");
    const primary = css("--om-ui-text-primary", "#e6e6e6");
    const accent = css("--om-ui-accent", "#7aa2f7");
    const warn = css("--om-ui-status-warn", "#e0af68");
    const grid = css("--om-ui-border-subtle", "#33363b");

    ctx.clearRect(0, 0, width, height);
    const left = GUTTER;
    const plotWidth = Math.max(1, width - left - PADDING);
    const top = PADDING;
    const plotHeight = height - PADDING * 2 - RULER;

    if (!digital && !analogView) {
      ctx.fillStyle = muted;
      ctx.font = "12px sans-serif";
      ctx.fillText("No capture loaded", left, top + 16);
      return;
    }
    if (viewSpan <= 0) return;

    const rate = digital?.sample_rate_hz ?? analogView?.sample_rate_hz ?? 0;
    const xFor = (sample: number) =>
      left + ((sample - viewStart) / viewSpan) * plotWidth;

    // Time ruler and column grid, labelled with absolute capture time.
    ctx.font = "10px monospace";
    ctx.fillStyle = muted;
    const ticks = 5;
    for (let tick = 0; tick < ticks; tick += 1) {
      const fraction = tick / (ticks - 1);
      const x = left + fraction * plotWidth;
      ctx.strokeStyle = grid;
      ctx.beginPath();
      ctx.moveTo(x, top);
      ctx.lineTo(x, top + plotHeight);
      ctx.stroke();
      const sample = viewStart + fraction * viewSpan;
      ctx.fillText(
        formatTime(rate > 0 ? sample / rate : 0),
        Math.min(x + 2, width - 48),
        height - 6,
      );
    }

    if (digital) {
      // One row per channel.
      const rowHeight = plotHeight / digital.traces.length;
      const columnWidth = plotWidth / digital.width;
      for (const [index, trace] of digital.traces.entries()) {
        const rowTop = top + index * rowHeight;
        const highY = rowTop + rowHeight * 0.3;
        const lowY = rowTop + rowHeight * 0.72;

        ctx.fillStyle = muted;
        ctx.font = "11px monospace";
        ctx.fillText(`CH${trace.channel}`, PADDING, rowTop + rowHeight / 2 + 4);

        ctx.fillStyle = primary;
        for (const [columnIndex, column] of trace.columns.entries()) {
          const x = left + columnIndex * columnWidth;
          const w = Math.max(1, columnWidth);
          if (column.high && column.low) {
            // An edge inside this column: fill the band.
            ctx.fillRect(x, highY, w, lowY - highY);
          } else if (column.high) {
            ctx.fillRect(x, highY, w, 1);
          } else if (column.low) {
            ctx.fillRect(x, lowY, w, 1);
          }
        }
      }

      // Trigger marker.
      if (
        digital.trigger !== undefined &&
        digital.trigger !== null &&
        digital.trigger >= digital.start &&
        digital.trigger < digital.end
      ) {
        const x = xFor(digital.trigger);
        ctx.strokeStyle = warn;
        ctx.setLineDash([4, 3]);
        ctx.beginPath();
        ctx.moveTo(x, top);
        ctx.lineTo(x, top + plotHeight);
        ctx.stroke();
        ctx.setLineDash([]);
        ctx.fillStyle = warn;
        ctx.font = "10px monospace";
        ctx.fillText("T", Math.min(x + 2, width - 12), top + 10);
      }
    }

    if (analogView) {
      const range = analogView.max - analogView.min;
      const yFor = (value: number) =>
        range > 0
          ? top + (1 - (value - analogView.min) / range) * plotHeight
          : top + plotHeight / 2;

      // Voltage scale: max, middle and min, with grid lines.
      ctx.font = "10px monospace";
      for (const value of [
        analogView.max,
        (analogView.max + analogView.min) / 2,
        analogView.min,
      ]) {
        const y = yFor(value);
        ctx.strokeStyle = grid;
        ctx.beginPath();
        ctx.moveTo(left, y);
        ctx.lineTo(left + plotWidth, y);
        ctx.stroke();
        ctx.fillStyle = muted;
        ctx.fillText(
          `${value.toFixed(3)} V`,
          PADDING,
          Math.min(top + plotHeight - 2, Math.max(top + 8, y + 3)),
        );
      }

      ctx.fillStyle = muted;
      ctx.font = "11px monospace";
      ctx.fillText(analogView.source, left + 4, top + 12);

      for (const trace of analogView.traces) {
        const columnWidth = plotWidth / analogView.width;
        // Min/max envelope for each column.
        ctx.strokeStyle = primary;
        ctx.lineWidth = 1;
        ctx.beginPath();
        for (const [index, column] of trace.columns.entries()) {
          const x = left + (index + 0.5) * columnWidth;
          ctx.moveTo(x, yFor(column.max));
          ctx.lineTo(x, yFor(column.min));
        }
        ctx.stroke();
        // Trend line through the column midpoints.
        ctx.strokeStyle = accent;
        ctx.beginPath();
        for (const [index, column] of trace.columns.entries()) {
          const x = left + (index + 0.5) * columnWidth;
          const y = yFor((column.min + column.max) / 2);
          if (index === 0) ctx.moveTo(x, y);
          else ctx.lineTo(x, y);
        }
        ctx.stroke();
      }
    }

    // Cursor.
    if (cursor !== null && cursor >= viewStart && cursor < viewEnd) {
      const x = xFor(cursor);
      ctx.strokeStyle = accent;
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(x, top);
      ctx.lineTo(x, top + plotHeight);
      ctx.stroke();
      ctx.fillStyle = accent;
      ctx.font = "10px monospace";
      let label = `${cursor} · ${formatTime(rate > 0 ? cursor / rate : 0)}`;
      if (analogView) {
        const column = Math.min(
          analogView.width - 1,
          Math.floor(
            ((cursor - analogView.start) * analogView.width) /
              Math.max(1, analogView.end - analogView.start),
          ),
        );
        const cell = analogView.traces[0]?.columns[column];
        if (cell) label = `${cursor} · ${cell.min.toFixed(3)} V`;
      }
      ctx.fillText(label, Math.min(x + 3, width - 90), top + 10);
    }
  }, [render, analog, cursor]);

  // Wheel zoom needs a non-passive native listener to prevent scrolling.
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas || !onZoom || totalSamples === 0 || viewSpan <= 0) return;
    const handler = (event: WheelEvent) => {
      event.preventDefault();
      const rect = canvas.getBoundingClientRect();
      const plotWidth = Math.max(1, rect.width - GUTTER - PADDING);
      const fraction = Math.min(
        1,
        Math.max(0, (event.clientX - rect.left - GUTTER) / plotWidth),
      );
      const anchor = Math.round(viewStart + fraction * viewSpan);
      onZoom(event.deltaY < 0 ? 0.5 : 2, anchor);
    };
    canvas.addEventListener("wheel", handler, { passive: false });
    return () => canvas.removeEventListener("wheel", handler);
  }, [onZoom, totalSamples, viewStart, viewSpan]);

  const placeCursor = useCallback(
    (clientX: number) => {
      const canvas = canvasRef.current;
      if (!canvas || totalSamples === 0 || viewSpan <= 0) return;
      const rect = canvas.getBoundingClientRect();
      const plotWidth = Math.max(1, rect.width - GUTTER - PADDING);
      const x = clientX - rect.left;
      if (x < GUTTER) {
        onCursor(null);
        return;
      }
      const fraction = Math.min(1, Math.max(0, (x - GUTTER) / plotWidth));
      const sample = Math.min(
        viewEnd - 1,
        viewStart + Math.round(fraction * viewSpan),
      );
      onCursor(sample);
    },
    [onCursor, totalSamples, viewEnd, viewSpan, viewStart],
  );

  const onMouseDown = useCallback(
    (event: React.MouseEvent<HTMLCanvasElement>) => {
      dragRef.current = { x: event.clientX, moved: false };
    },
    [],
  );

  const onMouseMove = useCallback(
    (event: React.MouseEvent<HTMLCanvasElement>) => {
      const drag = dragRef.current;
      if (!drag || !onPan || viewSpan <= 0) return;
      const dx = event.clientX - drag.x;
      if (Math.abs(dx) < 3) return;
      const rect = event.currentTarget.getBoundingClientRect();
      const plotWidth = Math.max(1, rect.width - GUTTER - PADDING);
      drag.moved = true;
      drag.x = event.clientX;
      // Dragging right pulls earlier samples into view.
      onPan(-Math.round((dx / plotWidth) * viewSpan));
    },
    [onPan, viewSpan],
  );

  const onMouseUp = useCallback(
    (event: React.MouseEvent<HTMLCanvasElement>) => {
      const drag = dragRef.current;
      dragRef.current = null;
      if (!drag?.moved) placeCursor(event.clientX);
    },
    [placeCursor],
  );

  return (
    <canvas
      ref={canvasRef}
      className="omawave"
      role="img"
      aria-label="Waveform view"
      onMouseDown={onMouseDown}
      onMouseMove={onMouseMove}
      onMouseUp={onMouseUp}
      onMouseLeave={() => {
        dragRef.current = null;
      }}
    />
  );
}
