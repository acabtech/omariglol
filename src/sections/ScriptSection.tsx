/**
 * Script panel (UX journey §4.5, §6.5; concepts.md §5.2).
 *
 * A Python editor, a streaming output console and live charts. Scripts can use
 * the single-instrument `connect()` API or the multi-instrument `Workspace`
 * API. `print()` output, `sample` events and `status` events all arrive as
 * `script:event` events, so the console and charts update while the script runs.
 */

import { useCallback, useEffect, useRef, useState } from "react";

import { Chart, type ChartSample, type ChartType } from "@/components/Chart";
import { Console, type ConsoleLine } from "@/components/Console";
import { Section } from "@/components/Section";
import { Alert, Button, ErrorAlert } from "@/components/ui";
import * as api from "@/lib/api";
import { toCommandError } from "@/lib/api";
import { fileTimestamp } from "@/lib/format";
import type { CommandError, PanelProps, ScriptEvent, Snippet } from "@/lib/types";
import { useWorkspace } from "@/state/workspace";

const DEFAULT_SOURCE = `from omariglol import Workspace

# This always runs. Switch to Workspace.open("<name>") to use a saved bench.
ws = Workspace.create("scratch")
print(ws)

# Once instruments are in the workspace, address them by name:
# scope = ws.instruments["Rigol DS1054Z"]
# print(scope.query("*IDN?"))
`;

const CHART_TYPES: ChartType[] = ["line", "scatter", "gauge"];

export default function ScriptSection({ onGoToTopology }: PanelProps) {
  const { instruments, refreshTimeline } = useWorkspace();

  const [source, setSource] = useState(DEFAULT_SOURCE);
  const [lines, setLines] = useState<ConsoleLine[]>([]);
  const [samples, setSamples] = useState<ChartSample[]>([]);
  const [status, setStatus] = useState("");
  const [exitStatus, setExitStatus] = useState<string | null>(null);
  const [running, setRunning] = useState(false);
  const [error, setError] = useState<CommandError | null>(null);
  const [chartType, setChartType] = useState<ChartType>("line");

  // The saved script library.
  const [snippets, setSnippets] = useState<Snippet[]>([]);
  const [snippetName, setSnippetName] = useState("");
  const [selectedSnippet, setSelectedSnippet] = useState("");
  const [snippetStatus, setSnippetStatus] = useState("");

  const nextId = useRef(0);
  const fileInputRef = useRef<HTMLInputElement>(null);

  const pushLine = useCallback((text: string, tone?: ConsoleLine["tone"]) => {
    setLines((prev) => [...prev, { id: nextId.current++, text, tone }]);
  }, []);

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let disposed = false;
    void (async () => {
      const stop = await api.onScriptEvent((event: ScriptEvent) => {
        switch (event.kind) {
          case "stdout":
            pushLine(event.text);
            break;
          case "stderr":
            pushLine(event.text, "error");
            break;
          case "sample":
            setSamples((prev) => [
              ...prev,
              { series: event.series, value: event.value },
            ]);
            break;
          case "status":
            setStatus(event.message);
            break;
        }
      });
      if (disposed) stop();
      else unlisten = stop;
    })();
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [pushLine]);

  const run = useCallback(async () => {
    setLines([]);
    setSamples([]);
    setStatus("");
    setExitStatus(null);
    setError(null);
    setRunning(true);
    try {
      await api.runScript(source);
      setExitStatus("exited with code 0");
      await refreshTimeline();
    } catch (err) {
      const commandError = toCommandError(err);
      if (commandError.kind === "cancelled") {
        setExitStatus("cancelled");
      } else {
        setError(commandError);
        setExitStatus("exited with code 1");
      }
    } finally {
      setRunning(false);
    }
  }, [source, refreshTimeline]);

  const cancel = useCallback(async () => {
    try {
      await api.cancelScript();
    } catch (err) {
      setError(toCommandError(err));
    }
  }, []);

  // Ctrl+Enter runs, Esc cancels (§3.8).
  useEffect(() => {
    const handler = (event: KeyboardEvent) => {
      if ((event.ctrlKey || event.metaKey) && event.key === "Enter") {
        event.preventDefault();
        if (!running) void run();
      } else if (event.key === "Escape" && running) {
        event.preventDefault();
        void cancel();
      }
    };
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, [running, run, cancel]);

  const onOpen = useCallback(() => fileInputRef.current?.click(), []);

  const onFileChosen = useCallback(
    async (event: React.ChangeEvent<HTMLInputElement>) => {
      const file = event.target.files?.[0];
      if (!file) return;
      try {
        setSource(await file.text());
      } catch (err) {
        setError(toCommandError(err));
      } finally {
        event.target.value = "";
      }
    },
    [],
  );

  const onSave = useCallback(() => {
    const blob = new Blob([source], { type: "text/x-python" });
    const url = URL.createObjectURL(blob);
    const anchor = document.createElement("a");
    anchor.href = url;
    anchor.download = `omariglol-script-${fileTimestamp()}.py`;
    document.body.appendChild(anchor);
    anchor.click();
    anchor.remove();
    URL.revokeObjectURL(url);
  }, [source]);

  // --- the saved script library -----------------------------------------

  const refreshSnippets = useCallback(async () => {
    try {
      setSnippets(await api.snippetList());
    } catch (err) {
      setError(toCommandError(err));
    }
  }, []);

  useEffect(() => {
    void refreshSnippets();
  }, [refreshSnippets]);

  const loadSnippet = useCallback(() => {
    const snippet = snippets.find((candidate) => candidate.name === selectedSnippet);
    if (!snippet) return;
    setSource(snippet.code);
    setSnippetName(snippet.name);
    setSnippetStatus(`loaded ${snippet.name}`);
  }, [snippets, selectedSnippet]);

  const saveSnippet = useCallback(async () => {
    const name = snippetName.trim();
    if (!name) {
      setSnippetStatus("name the snippet first");
      return;
    }
    try {
      await api.snippetSave(name, source);
      await refreshSnippets();
      setSelectedSnippet(name);
      setSnippetStatus(`saved ${name}`);
    } catch (err) {
      setError(toCommandError(err));
    }
  }, [snippetName, source, refreshSnippets]);

  const deleteSnippet = useCallback(async () => {
    if (!selectedSnippet) return;
    try {
      await api.snippetRemove(selectedSnippet);
      setSnippetStatus(`deleted ${selectedSnippet}`);
      setSelectedSnippet("");
      await refreshSnippets();
    } catch (err) {
      setError(toCommandError(err));
    }
  }, [selectedSnippet, refreshSnippets]);

  return (
    <Section
      id="script"
      title="Script"
      description="Write and run a Python measurement."
      actions={
        <>
          {running ? (
            <Button variant="danger" onClick={() => void cancel()}>
              Cancel
            </Button>
          ) : (
            <Button variant="primary" onClick={() => void run()}>
              Run
            </Button>
          )}
          <Button onClick={onOpen} disabled={running}>
            Open
          </Button>
          <Button onClick={onSave} disabled={running}>
            Save
          </Button>
        </>
      }
    >
      {instruments.length === 0 && (
        <Alert tone="info">
          No instruments in this workspace. Scripts can open their own
          connection with <code>omariglol.connect()</code>, or{" "}
          <button
            type="button"
            className="link-button"
            onClick={onGoToTopology}
          >
            add an instrument
          </button>
          .
        </Alert>
      )}

      {error && <ErrorAlert title="Script failed" error={error} />}

      <div className="script__snippets" role="group" aria-label="Saved snippets">
        <select
          className="select"
          aria-label="Saved snippets"
          value={selectedSnippet}
          disabled={running}
          onChange={(event) => setSelectedSnippet(event.target.value)}
        >
          <option value="">Saved snippets…</option>
          {snippets.map((snippet) => (
            <option key={snippet.id} value={snippet.name}>
              {snippet.name}
            </option>
          ))}
        </select>
        <Button onClick={loadSnippet} disabled={running || !selectedSnippet}>
          Load
        </Button>
        <input
          className="input"
          type="text"
          placeholder="Snippet name"
          aria-label="Snippet name"
          value={snippetName}
          disabled={running}
          onChange={(event) => setSnippetName(event.target.value)}
        />
        <Button onClick={() => void saveSnippet()} disabled={running}>
          Save snippet
        </Button>
        <Button
          variant="danger"
          onClick={() => void deleteSnippet()}
          disabled={running || !selectedSnippet}
        >
          Delete
        </Button>
        {snippetStatus && (
          <span className="script__hint" aria-live="polite">
            {snippetStatus}
          </span>
        )}
      </div>

      <div className="script">
        <div className="script__editor">
          <label className="visually-hidden" htmlFor="script-editor">
            Python script
          </label>
          <textarea
            id="script-editor"
            className="editor mono"
            spellCheck={false}
            value={source}
            disabled={running}
            onChange={(event) => setSource(event.target.value)}
          />
          <span className="script__hint">Ctrl+Enter to run</span>
        </div>

        <div className="script__output">
          <div className="script__output-head">
            <span className="subgroup__title">Output</span>
            {status && (
              <span className="progress-line" aria-live="polite">
                {status}
              </span>
            )}
            {exitStatus && (
              <span className="panel__count mono">{exitStatus}</span>
            )}
          </div>
          <Console
            lines={lines}
            label="Script output"
            empty="Run the script to see its output here."
          />
          <div className="script__charts">
            <div className="segmented" role="group" aria-label="Chart type">
              {CHART_TYPES.map((type) => (
                <button
                  key={type}
                  type="button"
                  className="segmented__item"
                  aria-pressed={chartType === type}
                  onClick={() => setChartType(type)}
                >
                  {type}
                </button>
              ))}
            </div>
            <Chart
              samples={samples}
              type={chartType}
              label="Script sample data"
            />
          </div>
        </div>
      </div>

      <input
        ref={fileInputRef}
        type="file"
        accept=".py,text/x-python"
        className="visually-hidden"
        onChange={onFileChosen}
      />
    </Section>
  );
}
