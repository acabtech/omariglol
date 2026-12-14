/**
 * Global command palette (Ctrl+K).
 *
 * One fuzzy-ish list over the two things a user navigates in this shell:
 * instruments and panels. It is deliberately small: no command execution, just
 * jumping, which is what the keyboard-first journey needs.
 */

import { useEffect, useMemo, useRef, useState } from "react";

import { cx } from "@/lib/cx";
import { PANELS, type InstrumentView } from "@/lib/types";

export interface CommandPaletteProps {
  open: boolean;
  onClose: () => void;
  instruments: InstrumentView[];
  onSelectInstrument: (id: string) => void;
  onSelectPanel: (id: string) => void;
}

interface PaletteItem {
  key: string;
  label: string;
  hint: string;
  run: () => void;
}

export function CommandPalette({
  open,
  onClose,
  instruments,
  onSelectInstrument,
  onSelectPanel,
}: CommandPaletteProps) {
  const [query, setQuery] = useState("");
  const [index, setIndex] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);

  const items = useMemo<PaletteItem[]>(() => {
    const instrumentItems = instruments.map((instrument) => ({
      key: `instrument:${instrument.id}`,
      label: instrument.label,
      hint: `${instrument.instrument_type} · ${instrument.state}`,
      run: () => onSelectInstrument(instrument.id),
    }));
    const panelItems = PANELS.map((panel) => ({
      key: `panel:${panel.id}`,
      label: panel.label,
      hint: "panel",
      run: () => onSelectPanel(panel.id),
    }));
    return [...instrumentItems, ...panelItems];
  }, [instruments, onSelectInstrument, onSelectPanel]);

  const filtered = useMemo(() => {
    const needle = query.trim().toLowerCase();
    if (!needle) return items;
    return items.filter(
      (item) =>
        item.label.toLowerCase().includes(needle) ||
        item.hint.toLowerCase().includes(needle),
    );
  }, [items, query]);

  // Reset and focus each time the palette opens.
  useEffect(() => {
    if (!open) return;
    setQuery("");
    setIndex(0);
    const frame = requestAnimationFrame(() => inputRef.current?.focus());
    return () => cancelAnimationFrame(frame);
  }, [open]);

  if (!open) return null;

  const active = Math.min(index, Math.max(0, filtered.length - 1));

  const onKeyDown = (event: React.KeyboardEvent<HTMLInputElement>) => {
    if (event.key === "ArrowDown") {
      event.preventDefault();
      setIndex((current) => Math.min(current + 1, filtered.length - 1));
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      setIndex((current) => Math.max(current - 1, 0));
    } else if (event.key === "Enter") {
      event.preventDefault();
      const item = filtered[active];
      if (item) {
        item.run();
        onClose();
      }
    } else if (event.key === "Escape") {
      event.preventDefault();
      onClose();
    }
  };

  return (
    <div className="palette-scrim" role="presentation" onMouseDown={onClose}>
      <div
        className="palette"
        role="dialog"
        aria-modal="true"
        aria-label="Command palette"
        onMouseDown={(event) => event.stopPropagation()}
      >
        <input
          ref={inputRef}
          className="palette__input"
          placeholder="Jump to an instrument or panel…"
          aria-label="Search instruments and panels"
          autoComplete="off"
          spellCheck={false}
          value={query}
          onChange={(event) => {
            setQuery(event.target.value);
            setIndex(0);
          }}
          onKeyDown={onKeyDown}
        />
        <ul className="palette__list" role="listbox" aria-label="Matches">
          {filtered.map((item, itemIndex) => (
            <li key={item.key} role="option" aria-selected={itemIndex === active}>
              <button
                type="button"
                className={cx("palette__item", itemIndex === active && "is-active")}
                onMouseEnter={() => setIndex(itemIndex)}
                onClick={() => {
                  item.run();
                  onClose();
                }}
              >
                <span className="palette__label">{item.label}</span>
                <span className="palette__hint">{item.hint}</span>
              </button>
            </li>
          ))}
          {filtered.length === 0 && (
            <li className="palette__empty">No matching instrument or panel.</li>
          )}
        </ul>
      </div>
    </div>
  );
}
