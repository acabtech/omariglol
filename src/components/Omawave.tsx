/**
 * Omawave: the digital waveform view.
 *
 * Draws a downsampled `DigitalRender` on a canvas: one row per channel, a
 * high/low band per column (a filled band marks an edge inside that column),
 * a time ruler derived from the sample rate, and a click-to-place cursor.
 *
 * It is a pure view: the capture controls live in `OmawaveSection`, and the
 * cursor is owned by the caller so other views can share it later.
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
}

/** Left gutter for channel labels. */
const GUTTER = 56;
/** Outer padding. */
const PADDING = 8;
/** Height reserved for the time ruler. */
const RULER = 22;
/** Minimum row height per channel. */
const ROW = 26;

/** A short time label for a fraction of the capture. */
function formatTime(seconds: number): string {
  if (seconds === 0) return "0";
  if (seconds >= 1) return `${seconds.toFixed(2)} s`;
  if (seconds >= 1e-3) return `${(seconds * 1e3).toFixed(2)} ms`;
  if (seconds >= 1e-6) return `${(seconds * 1e6).toFixed(1)} µs`;
  return `${(seconds * 1e9).toFixed(0)} ns`;
}

export function Omawave({ render, cursor, onCursor }: OmawaveProps) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);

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

    const duration = render.sample_rate_hz > 0 ? render.samples / render.sample_rate_hz : 0;

    // Time ruler and column grid.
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
      const label = formatTime(fraction * duration);
      ctx.fillText(label, Math.min(x + 2, width - 48), height - 6);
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

    // Cursor.
    if (cursor !== null && cursor < render.samples) {
      const x = left + (cursor / render.samples) * plotWidth;
      ctx.strokeStyle = accent;
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(x, top);
      ctx.lineTo(x, top + plotHeight);
      ctx.stroke();
      ctx.fillStyle = accent;
      ctx.font = "10px monospace";
      const label = `${cursor} · ${formatTime(
        render.sample_rate_hz > 0 ? cursor / render.sample_rate_hz : 0,
      )}`;
      ctx.fillText(label, Math.min(x + 3, width - 90), top + 10);
    }
  }, [render, cursor]);

  const onClick = useCallback(
    (event: React.MouseEvent<HTMLCanvasElement>) => {
      if (!render || render.samples === 0) return;
      const canvas = canvasRef.current;
      if (!canvas) return;
      const rect = canvas.getBoundingClientRect();
      const left = GUTTER;
      const plotWidth = Math.max(1, rect.width - left - PADDING);
      const x = event.clientX - rect.left;
      if (x < left) {
        onCursor(null);
        return;
      }
      const fraction = Math.min(1, (x - left) / plotWidth);
      onCursor(Math.min(render.samples - 1, Math.round(fraction * render.samples)));
    },
    [render, onCursor],
  );

  return (
    <canvas
      ref={canvasRef}
      className="omawave"
      role="img"
      aria-label="Digital waveform view"
      onClick={onClick}
    />
  );
}
