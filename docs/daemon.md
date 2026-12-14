# The headless daemon

`riglol daemon` owns instrument connections so several clients can share them.
That matters twice: opening a VXI-11 session per command is wasteful, and on USB
two processes cannot both claim the same USBTMC instrument. With the daemon the
first client opens the address and every later client reuses that session.

```bash
riglol daemon serve &                       # foreground server
riglol daemon scpi 192.168.1.50 '*IDN?'      # opens the session, queries
riglol daemon scpi 192.168.1.50 ':RUN'       # same connection, writes
riglol daemon list                          # open sessions
riglol daemon close 192.168.1.50
riglol daemon stop
```

The socket defaults to `$XDG_RUNTIME_DIR/riglol.sock` (falling back to
`~/.config/omariglol/daemon.sock`); pass `--socket PATH` to any subcommand to
use another one. `serve` replaces a stale socket left by a crashed daemon and
refuses a live one.

## Wire protocol

Newline-delimited JSON over a Unix socket: one request object per line, one
response object per line. Requests are tagged by `op`:

```json
{"op":"open","address":"192.168.1.50","transport":"raw","port":5555,"timeout":3.0}
{"op":"query","address":"192.168.1.50","command":"*IDN?"}
{"op":"query_raw","address":"192.168.1.50","command":":WAV:DATA?"}
{"op":"write","address":"192.168.1.50","command":":RUN"}
{"op":"timeout","address":"192.168.1.50","timeout":5.0}
{"op":"list"}
{"op":"close","address":"192.168.1.50"}
{"op":"shutdown"}
```

Responses carry `ok`, and on failure an `error` string:

```json
{"ok":true,"data":"RIGOL TECHNOLOGIES,DS1054Z,..."}
{"ok":true,"data_hex":"00ff10"}
{"ok":true,"sessions":[{"address":"192.168.1.50","description":"VXI-11 ..."}]}
{"ok":false,"error":"instrument '192.168.1.50' is not open; send an open request first"}
```

`transport` is `auto` (default: `usb:` prefix means USBTMC, otherwise VXI-11),
`vxi11`, `raw` or `usb`. Byte payloads use hex so binary responses survive JSON.

## From Python

`omariglol.connect()` uses the daemon when a socket is configured, so every
script that connects to the same address shares one instrument session:

```python
import omariglol

# Explicit socket...
scope = omariglol.connect("192.168.1.50", daemon="/run/user/1000/riglol.sock")
# ...or export OMARIGLOL_DAEMON and omit the argument:
#   scope = omariglol.connect("192.168.1.50")
# An empty value (daemon="") disables the daemon for one connection.
print(scope.idn())
scope.write(":RUN")
print(scope.query(":MEAS:VPP?"))
```

`query_raw()` still returns bytes (hex on the wire), and the `timeout` property
maps to the shared session's timeout.

## Concurrency

Each client connection is served on its own thread, while every session is
guarded by its own lock: two clients can hold the daemon open, but their
instrument traffic is serialized so a query and its response never interleave
on the wire.

## Limits

The daemon is a Unix-socket service, so it is only compiled on Unix targets.
The desktop app does not use `DaemonClient` yet; it opens its own sessions.
