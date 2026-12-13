/**
 * The activity drawer (Ctrl+`).
 *
 * The shared timeline, reachable from anywhere without scrolling away from the
 * workbench. It is a modal overlay: focus moves into it on open, Tab is trapped
 * inside, Escape closes it, and focus returns to the invoker.
 */

import { useEffect, useRef } from "react";

import { TimelineView } from "@/components/TimelineView";
import type { TimelineEvent } from "@/lib/types";

export interface ActivityDrawerProps {
  open: boolean;
  onClose: () => void;
  events: TimelineEvent[];
  instrumentLabels: Record<string, string>;
  onRefresh: () => void;
}

const FOCUSABLE =
  'a[href], button:not([disabled]), input, select, textarea, [tabindex]:not([tabindex="-1"])';

export function ActivityDrawer({
  open,
  onClose,
  events,
  instrumentLabels,
  onRefresh,
}: ActivityDrawerProps) {
  const panelRef = useRef<HTMLElement>(null);

  useEffect(() => {
    if (!open) return;
    const previous = document.activeElement as HTMLElement | null;
    panelRef.current?.focus();

    const handler = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        onClose();
        return;
      }
      if (event.key !== "Tab" || !panelRef.current) return;
      const focusable = Array.from(
        panelRef.current.querySelectorAll<HTMLElement>(FOCUSABLE),
      );
      if (focusable.length === 0) {
        event.preventDefault();
        panelRef.current.focus();
        return;
      }
      const first = focusable[0];
      const last = focusable[focusable.length - 1];
      const active = document.activeElement;
      if (event.shiftKey && (active === first || active === panelRef.current)) {
        event.preventDefault();
        last.focus();
      } else if (!event.shiftKey && active === last) {
        event.preventDefault();
        first.focus();
      }
    };

    window.addEventListener("keydown", handler);
    return () => {
      window.removeEventListener("keydown", handler);
      previous?.focus();
    };
  }, [open, onClose]);

  if (!open) return null;

  return (
    <>
      <div className="drawer-scrim" role="presentation" onClick={onClose} />
      <aside
        ref={panelRef}
        tabIndex={-1}
        className="activity-drawer"
        role="dialog"
        aria-modal="true"
        aria-label="Activity timeline"
      >
        <header className="activity-drawer__head">
          <h2 className="activity-drawer__title">Activity</h2>
          <button className="btn" type="button" onClick={onClose}>
            Close
          </button>
        </header>
        <div className="activity-drawer__body">
          <TimelineView
            events={events}
            instrumentLabels={instrumentLabels}
            onRefresh={onRefresh}
          />
        </div>
      </aside>
    </>
  );
}
