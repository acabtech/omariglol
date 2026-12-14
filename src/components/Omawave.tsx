/**
 * Omawave: the digital waveform view.
 *
 * Draws a downsampled `DigitalRender` on a canvas: one row per channel, a
 * high/low band per column (a filled band marks an edge inside that column),
 * a time ruler, the trigger marker and a cursor. It is a pure view: the
 * capture controls and the view window live in `OmawaveSection`, and the
 * cursor is owned by the caller.
 *
 * The render already covers a sample window (`start..end`), so zooming and
 * panning only change that window; the canvas maps absolute sample indices
 * onto it.
 */

import { useCallback, useEffect, useRef } from "react";

import type { DigitalRender } from "@/lib/types";

export interface OmawaveProps {
  /** The render to draw, or null before the first capture. */
  render: DigitalRender | null;
  /** Selected sample index, or null. */
  cursor: number | null;
  /** Called with the clicked sample index (or null left of the gutter). */
  onCursor: (sample: number | null) => void;
  /** Called on wheel zoom with a factor and the absolute anchor sample. */
  onZoom?: (factor: number, anchor: number) => void;
  /** Called while dragging with a signed sample delta. */
  onPan?: (delta: number) => void;
}

/** Left gutter for channel labels. */
const GUTTER = 56;
/** Outer padding. */
const PADDING = 8;
/** Height reserved for the time ruler. */
const RULER = 22;
/** Minimum row height per channel. */
const ROW = 26;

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
  cursor,
  onCursor,
  onZoom,
  onPan,
}: OmawaveProps) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const dragRef = useRef<{ x: number; moved: boolean } | null>(null);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const parentWidth = canvas.parentElement?.clientWidth ?? 800;
    const rows = render?.traces.length ?? 1;
    const height = PADDING * 2 + RULER + Math.max(ROW, rows * ROW);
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

    if (!render || render.samples === 0) {
      ctx.fillStyle = muted;
      ctx.font = "12px sans-serif";
      ctx.fillText("No capture loaded", left, top + 16);
      return;
    }

    const span = render.end - render.start;
    if (span <= 0) return;
    const rate = render.sample_rate_hz;
    const xFor = (sample: number) =>
      left + ((sample - render.start) / span) * plotWidth;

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
      const sample = render.start + fraction * span;
      ctx.fillText(
        formatTime(rate > 0 ? sample / rate : 0),
        Math.min(x + 2, width - 48),
        height - 6,
      );
    }

    // One row per channel.
    const rowHeight = plotHeight / render.traces.length;
    const columnWidth = plotWidth / render.width;
    for (const [index, trace] of render.traces.entries()) {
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
      render.trigger !== undefined &&
      render.trigger !== null &&
      render.trigger >= render.start &&
      render.trigger < render.end
    ) {
      const x = xFor(render.trigger);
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

    // Cursor.
    if (cursor !== null && cursor >= render.start && cursor < render.end) {
      const x = xFor(cursor);
      ctx.strokeStyle = accent;
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(x, top);
      ctx.lineTo(x, top + plotHeight);
      ctx.stroke();
      ctx.fillStyle = accent;
      ctx.font = "10px monospace";
      const label = `${cursor} · ${formatTime(rate > 0 ? cursor / rate : 0)}`;
      ctx.fillText(label, Math.min(x + 3, width - 90), top + 10);
    }
  }, [render, cursor]);

  // Wheel zoom needs a non-passive native listener to prevent scrolling.
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas || !onZoom || !render || render.samples === 0) return;
    const handler = (event: WheelEvent) => {
      event.preventDefault();
      const rect = canvas.getBoundingClientRect();
      const plotWidth = Math.max(1, rect.width - GUTTER - PADDING);
      const fraction = Math.min(
        1,
        Math.max(0, (event.clientX - rect.left - GUTTER) / plotWidth),
      );
      const anchor = Math.round(
        render.start + fraction * (render.end - render.start),
      );
      onZoom(event.deltaY < 0 ? 0.5 : 2, anchor);
    };
    canvas.addEventListener("wheel", handler, { passive: false });
    return () => canvas.removeEventListener("wheel", handler);
  }, [render, onZoom]);

  const placeCursor = useCallback(
    (clientX: number) => {
      if (!render || render.samples === 0) return;
      const canvas = canvasRef.current;
      if (!canvas) return;
      const rect = canvas.getBoundingClientRect();
      const plotWidth = Math.max(1, rect.width - GUTTER - PADDING);
      const x = clientX - rect.left;
      if (x < GUTTER) {
        onCursor(null);
        return;
      }
      const fraction = Math.min(1, Math.max(0, (x - GUTTER) / plotWidth));
      const span = render.end - render.start;
      const sample = Math.min(
        render.end - 1,
        render.start + Math.round(fraction * span),
      );
      onCursor(sample);
    },
    [render, onCursor],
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
      if (!drag || !render || !onPan) return;
      const dx = event.clientX - drag.x;
      if (Math.abs(dx) < 3) return;
      const rect = event.currentTarget.getBoundingClientRect();
      const plotWidth = Math.max(1, rect.width - GUTTER - PADDING);
      const span = render.end - render.start;
      drag.moved = true;
      drag.x = event.clientX;
      // Dragging right pulls earlier samples into view.
      onPan(-Math.round((dx / plotWidth) * span));
    },
    [render, onPan],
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
      aria-label="Digital waveform view"
      onMouseDown={onMouseDown}
      onMouseMove={onMouseMove}
      onMouseUp={onMouseUp}
      onMouseLeave={() => {
        dragRef.current = null;
      }}
    />
  );
}
