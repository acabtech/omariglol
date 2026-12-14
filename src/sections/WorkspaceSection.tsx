/**
 * Workspace manager (concepts.md §2.4).
 *
 * The single source of truth for "what is currently being worked on": create,
 * switch and delete workspaces, and manage the instruments within the active
 * one. This replaces the single-instrument Connection section.
 */

import { useCallback, useState } from "react";

import { Field, Select, TextInput } from "@/components/Field";
import { Section } from "@/components/Section";
import { Badge, Button, ConfirmButton, EmptyState, ErrorAlert } from "@/components/ui";
import { statusFor, stateLabel } from "@/components/TopologyView";
import { StatusDot } from "@/components/ui";
import type { InstrumentView, Transport } from "@/lib/types";
import { useWorkspace } from "@/state/workspace";

/** The editable fields of one instrument. */
interface InstrumentDraft {
  label: string;
  transport: Transport;
  port: string;
  timeout: string;
  /** USB instruments can only use the USBTMC transport, and vice versa. */
  usb: boolean;
}

/** Parse an optional port field, rejecting anything outside 1..=65535. */
function parsePort(text: string): { valid: boolean; value?: number } {
  const trimmed = text.trim();
  if (trimmed === "") return { valid: true };
  const value = Number(trimmed);
  if (!Number.isInteger(value) || value < 1 || value > 65535) {
    return { valid: false };
  }
  return { valid: true, value };
}

export default function WorkspaceSection() {
  const {
    workspace,
    workspaces,
    instruments,
    selectedId,
    select,
    loading,
    error,
    clearError,
    createWorkspace,
    openWorkspace,
    renameWorkspace,
    saveWorkspace,
    deleteWorkspace,
    connectInstrument,
    disconnectInstrument,
    removeInstrument,
    updateInstrument,
  } = useWorkspace();

  const [newName, setNewName] = useState("");
  const [renameName, setRenameName] = useState("");
  const [busyId, setBusyId] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [editing, setEditing] = useState<string | null>(null);
  const [draft, setDraft] = useState<InstrumentDraft>({
    label: "",
    transport: "vxi11",
    port: "",
    timeout: "3",
    usb: false,
  });

  const startEdit = useCallback((instrument: InstrumentView) => {
    setEditing(instrument.id);
    setDraft({
      label: instrument.label,
      transport: instrument.transport,
      port: instrument.port != null ? String(instrument.port) : "",
      timeout: String(instrument.timeout_secs),
      usb: instrument.address.startsWith("usb:"),
    });
  }, []);

  const saveEdit = useCallback(async () => {
    if (!editing) return;
    const parsedPort = parsePort(draft.port);
    const timeout = Number(draft.timeout);
    if (!parsedPort.valid || !Number.isFinite(timeout) || timeout <= 0) return;
    const saved = await updateInstrument({
      instrumentId: editing,
      label: draft.label,
      transport: draft.transport,
      port: parsedPort.value,
      // A USB instrument has no port, and an empty field means "default".
      clearPort: draft.transport === "usb" || parsedPort.value === undefined,
      timeoutSecs: Math.max(1, Math.round(timeout)),
    });
    if (saved) setEditing(null);
  }, [draft, editing, updateInstrument]);

  const portField = parsePort(draft.port);
  const timeoutField = Number(draft.timeout);
  const editValid =
    portField.valid && Number.isFinite(timeoutField) && timeoutField > 0;

  const onCreate = useCallback(async () => {
    const name = newName.trim();
    if (!name) return;
    if (await createWorkspace(name)) setNewName("");
  }, [createWorkspace, newName]);

  const onRename = useCallback(async () => {
    const name = renameName.trim();
    if (!workspace || !name) return;
    if (await renameWorkspace(workspace.id, name)) setRenameName("");
  }, [workspace, renameName, renameWorkspace]);

  const onSave = useCallback(async () => {
    if (!workspace) return;
    setSaving(true);
    await saveWorkspace();
    setSaving(false);
  }, [saveWorkspace, workspace]);

  const onConnect = useCallback(
    async (id: string) => {
      setBusyId(id);
      await connectInstrument(id);
      setBusyId(null);
    },
    [connectInstrument],
  );

  const onDisconnect = useCallback(
    async (id: string) => {
      setBusyId(id);
      await disconnectInstrument(id);
      setBusyId(null);
    },
    [disconnectInstrument],
  );

  return (
    <Section
      id="workspace"
      title="Workspace"
      description="The unit of work: a named collection of instruments and automation."
      actions={
        <Button onClick={() => void onSave()} busy={saving} disabled={!workspace}>
          Save
        </Button>
      }
    >
      {error && (
        <ErrorAlert title="Workspace error" error={error} onDismiss={clearError} />
      )}

      <div className="form-grid">
        <Field label="Active workspace" htmlFor="workspace-select">
          <Select
            id="workspace-select"
            value={workspace?.id ?? ""}
            disabled={loading || workspaces.length === 0}
            onChange={(event) => void openWorkspace(event.target.value)}
          >
            {workspaces.length === 0 && <option value="">No workspaces</option>}
            {workspaces.map((summary) => (
              <option key={summary.id} value={summary.id}>
                {summary.name} ({summary.instrument_count})
              </option>
            ))}
          </Select>
        </Field>
        <Field label="New workspace" htmlFor="workspace-name">
          <TextInput
            id="workspace-name"
            placeholder="Frequency Sweep Feedback"
            value={newName}
            onChange={(event) => setNewName(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter") void onCreate();
            }}
          />
        </Field>
        <Field label="Rename workspace" htmlFor="workspace-rename">
          <TextInput
            id="workspace-rename"
            placeholder={workspace?.name ?? "Active workspace name"}
            value={renameName}
            onChange={(event) => setRenameName(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter") void onRename();
            }}
          />
        </Field>
      </div>

      <div className="action-row">
        <Button
          variant="primary"
          disabled={newName.trim() === ""}
          onClick={() => void onCreate()}
        >
          Create
        </Button>
        <Button
          disabled={!workspace || renameName.trim() === ""}
          onClick={() => void onRename()}
        >
          Rename
        </Button>
        <ConfirmButton
          confirmLabel="Confirm delete"
          disabled={!workspace}
          onConfirm={() => workspace && void deleteWorkspace(workspace.id)}
        >
          Delete workspace
        </ConfirmButton>
        {workspace && (
          <span className="action-row__hint">
            {workspace.instruments.length} instruments ·{" "}
            {workspace.timeline_len} timeline events
          </span>
        )}
      </div>

      <div className="divider" />

      <div className="subgroup">
        <h3 className="subgroup__title">Instruments</h3>
        {instruments.length === 0 ? (
          <EmptyState
            title="No instruments yet"
            action={
              <Button
                variant="primary"
                onClick={() =>
                  document
                    .getElementById("discovery")
                    ?.scrollIntoView({ block: "start" })
                }
              >
                Open Discovery
              </Button>
            }
          >
            Add one from the Discovery panel, or connect directly there.
          </EmptyState>
        ) : (
          <div className="table-wrap">
            <table className="table table--selectable">
              <thead>
                <tr>
                  <th scope="col">Instrument</th>
                  <th scope="col">Address</th>
                  <th scope="col">Type</th>
                  <th scope="col">State</th>
                  <th scope="col">Actions</th>
                </tr>
              </thead>
              <tbody>
                {instruments.map((instrument) => {
                  const isSelected = instrument.id === selectedId;
                  const connected = instrument.state === "connected";
                  return (
                    <tr
                      key={instrument.id}
                      tabIndex={0}
                      aria-selected={isSelected}
                      className={isSelected ? "is-selected" : undefined}
                      onClick={() => select(instrument.id)}
                      onKeyDown={(event) => {
                        if (event.key === "Enter" || event.key === " ") {
                          event.preventDefault();
                          select(instrument.id);
                        }
                      }}
                    >
                      <td>{instrument.label}</td>
                      <td className="mono">
                        {instrument.address}
                        {instrument.port != null ? `:${instrument.port}` : ""}
                      </td>
                      <td>
                        <Badge>{instrument.instrument_type}</Badge>
                      </td>
                      <td>
                        <span className="state-cell">
                          <StatusDot state={statusFor(instrument.state)} />
                          {stateLabel(instrument.state)}
                        </span>
                      </td>
                      <td>
                        <span className="row-actions">
                          {connected ? (
                            <Button
                              variant="danger"
                              busy={busyId === instrument.id}
                              onClick={(event) => {
                                event.stopPropagation();
                                void onDisconnect(instrument.id);
                              }}
                            >
                              Disconnect
                            </Button>
                          ) : (
                            <Button
                              variant="primary"
                              busy={busyId === instrument.id}
                              onClick={(event) => {
                                event.stopPropagation();
                                void onConnect(instrument.id);
                              }}
                            >
                              Connect
                            </Button>
                          )}
                          <span
                            onClick={(event) => event.stopPropagation()}
                            onKeyDown={(event) => event.stopPropagation()}
                          >
                            <Button
                              variant="ghost"
                              onClick={() => startEdit(instrument)}
                            >
                              Edit
                            </Button>
                          </span>
                          <span
                            onClick={(event) => event.stopPropagation()}
                            onKeyDown={(event) => event.stopPropagation()}
                          >
                            <ConfirmButton
                              variant="ghost"
                              confirmLabel="Confirm"
                              onConfirm={() => void removeInstrument(instrument.id)}
                            >
                              Remove
                            </ConfirmButton>
                          </span>
                        </span>
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        )}

        {editing && (
          <div className="instrument-editor">
            <h4 className="subgroup__title">Edit instrument</h4>
            <div className="form-grid">
              <Field label="Label" htmlFor="instrument-edit-label">
                <TextInput
                  id="instrument-edit-label"
                  placeholder="Leave empty to use the address"
                  value={draft.label}
                  onChange={(event) =>
                    setDraft((prev) => ({ ...prev, label: event.target.value }))
                  }
                />
              </Field>
              <Field label="Transport" htmlFor="instrument-edit-transport">
                <Select
                  id="instrument-edit-transport"
                  value={draft.transport}
                  onChange={(event) =>
                    setDraft((prev) => ({
                      ...prev,
                      transport: event.target.value as Transport,
                    }))
                  }
                >
                  <option value="vxi11" disabled={draft.usb}>
                    VXI-11
                  </option>
                  <option value="raw" disabled={draft.usb}>
                    Raw TCP
                  </option>
                  <option value="hislip" disabled={draft.usb}>
                    HiSLIP
                  </option>
                  <option value="usb" disabled={!draft.usb}>
                    USB (USBTMC)
                  </option>
                </Select>
              </Field>
              <Field label="Port" htmlFor="instrument-edit-port">
                <TextInput
                  id="instrument-edit-port"
                  className="mono"
                  placeholder="transport default"
                  value={draft.port}
                  onChange={(event) =>
                    setDraft((prev) => ({ ...prev, port: event.target.value }))
                  }
                />
              </Field>
              <Field label="Timeout (s)" htmlFor="instrument-edit-timeout">
                <TextInput
                  id="instrument-edit-timeout"
                  type="number"
                  min={1}
                  value={draft.timeout}
                  onChange={(event) =>
                    setDraft((prev) => ({ ...prev, timeout: event.target.value }))
                  }
                />
              </Field>
            </div>
            <div className="action-row">
              <Button
                variant="primary"
                disabled={!editValid}
                onClick={() => void saveEdit()}
              >
                Save changes
              </Button>
              <Button onClick={() => setEditing(null)}>Cancel</Button>
              <span className="action-row__hint">
                {editValid
                  ? "Changing the transport re-keys the instrument; presets, rules and triggers follow it."
                  : "Enter a port between 1 and 65535 and a timeout above 0."}
              </span>
            </div>
          </div>
        )}
      </div>
    </Section>
  );
}
