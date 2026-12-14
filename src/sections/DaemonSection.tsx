/**
 * Daemon panel.
 *
 * Starts and stops an in-app daemon (the same `Daemon` the CLI serves), lists
 * the instrument sessions it shares, and sends SCPI through it so scripts and
 * the app can reuse one connection.
 */

import { useCallback, useEffect, useState } from "react";

import { Field, NumberInput, Select, TextInput } from "@/components/Field";
import { Section } from "@/components/Section";
import { Badge, Button, ErrorAlert } from "@/components/ui";
import * as api from "@/lib/api";
import { toCommandError } from "@/lib/api";
import type { CommandError, DaemonSession, Transport } from "@/lib/types";

export default function DaemonSection() {
  const [socket, setSocket] = useState("");
  const [running, setRunning] = useState<string | null>(null);
  const [sessions, setSessions] = useState<DaemonSession[]>([]);

  const [address, setAddress] = useState("");
  const [command, setCommand] = useState("*IDN?");
  const [transport, setTransport] = useState<Transport>("vxi11");
  const [timeoutSecs, setTimeoutSecs] = useState(3);

  const [response, setResponse] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<CommandError | null>(null);

  const refresh = useCallback(async (path?: string | null) => {
    try {
      const current = path ?? (await api.daemonStatus());
      setRunning(current);
      setSessions(current ? await api.daemonSessions(current) : []);
    } catch (err) {
      setError(toCommandError(err));
    }
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const start = useCallback(async () => {
    setBusy(true);
    setError(null);
    try {
      const path = await api.daemonStart(socket.trim() || undefined);
      setSocket(path);
      await refresh(path);
    } catch (err) {
      setError(toCommandError(err));
    } finally {
      setBusy(false);
    }
  }, [socket, refresh]);

  const stop = useCallback(async () => {
    setBusy(true);
    setError(null);
    try {
      await api.daemonStop();
      setRunning(null);
      setSessions([]);
      setResponse("");
    } catch (err) {
      setError(toCommandError(err));
    } finally {
      setBusy(false);
    }
  }, []);

  const send = useCallback(async () => {
    if (!address.trim() || !command.trim()) return;
    setBusy(true);
    setError(null);
    try {
      const reply = await api.daemonScpi({
        socket: running ?? undefined,
        address: address.trim(),
        command: command.trim(),
        transport,
        timeout: timeoutSecs,
      });
      setResponse(
        reply.response === null
          ? "(write sent, no response)"
          : reply.hex
            ? `0x${reply.response}`
            : reply.response,
      );
      await refresh();
    } catch (err) {
      setError(toCommandError(err));
    } finally {
      setBusy(false);
    }
  }, [address, command, running, transport, timeoutSecs, refresh]);

  const closeSession = useCallback(
    async (target: string) => {
      try {
        await api.daemonClose(target, running ?? undefined);
        await refresh();
      } catch (err) {
        setError(toCommandError(err));
      }
    },
    [running, refresh],
  );

  return (
    <Section
      id="daemon"
      title="Daemon"
      description="Share instrument connections between scripts and the app."
      actions={
        running ? (
          <Button variant="danger" onClick={() => void stop()} disabled={busy}>
            Stop daemon
          </Button>
        ) : (
          <Button
            variant="primary"
            onClick={() => void start()}
            disabled={busy}
          >
            Start daemon
          </Button>
        )
      }
    >
      {error && <ErrorAlert title="Daemon failed" error={error} />}

      <div className="daemon__status">
        <Badge tone={running ? "ok" : "neutral"}>
          {running ? "running" : "stopped"}
        </Badge>
        {running ? (
          <code>{running}</code>
        ) : (
          <span className="section__description">
            Start the daemon to share sessions with scripts.
          </span>
        )}
      </div>

      {!running && (
        <Field
          label="Socket"
          htmlFor="daemon-socket"
          help="Blank uses $XDG_RUNTIME_DIR/riglol.sock."
        >
          <TextInput
            id="daemon-socket"
            value={socket}
            placeholder="/run/user/1000/riglol.sock"
            onChange={(event) => setSocket(event.target.value)}
          />
        </Field>
      )}

      {running && (
        <>
          <ul className="daemon__sessions" aria-label="Shared sessions">
            {sessions.length === 0 ? (
              <li className="daemon__session daemon__session--empty">
                No shared sessions.
              </li>
            ) : (
              sessions.map((session) => (
                <li key={session.address} className="daemon__session">
                  <code>{session.address}</code>
                  <span className="section__description">
                    {session.description}
                  </span>
                  <Button
                    variant="danger"
                    onClick={() => void closeSession(session.address)}
                  >
                    Close
                  </Button>
                </li>
              ))
            )}
          </ul>

          <div className="daemon__controls">
            <Field label="Address" htmlFor="daemon-address">
              <TextInput
                id="daemon-address"
                value={address}
                placeholder="192.168.1.50"
                onChange={(event) => setAddress(event.target.value)}
              />
            </Field>
            <Field label="Transport" htmlFor="daemon-transport">
              <Select
                id="daemon-transport"
                value={transport}
                onChange={(event) =>
                  setTransport(event.target.value as Transport)
                }
              >
                <option value="vxi11">vxi11</option>
                <option value="raw">raw</option>
                <option value="hislip">hislip</option>
                <option value="usb">usb</option>
              </Select>
            </Field>
            <Field label="Timeout (s)" htmlFor="daemon-timeout">
              <NumberInput
                id="daemon-timeout"
                min={0}
                value={timeoutSecs}
                onChange={(event) =>
                  setTimeoutSecs(Number(event.target.value) || 0)
                }
              />
            </Field>
            <Field label="Command" htmlFor="daemon-command">
              <TextInput
                id="daemon-command"
                value={command}
                placeholder="*IDN?"
                onChange={(event) => setCommand(event.target.value)}
              />
            </Field>
          </div>

          <div className="daemon__send">
            <Button
              variant="primary"
              onClick={() => void send()}
              disabled={busy || !address.trim() || !command.trim()}
            >
              Send
            </Button>
            <pre className="daemon__response" aria-live="polite">
              {response || "No response yet."}
            </pre>
          </div>
        </>
      )}
    </Section>
  );
}
