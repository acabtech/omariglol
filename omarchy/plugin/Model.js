// omariglol — bar widget state and formatting.
//
// Pure functions only: no I/O, no process launching, no state beyond what is
// passed in. The QML stays declarative and the `Process` calls live in
// Panel.qml. See plans/omarchy-integration.md §4.3.
//
// QML's JS engine is not an ES module loader: top-level `var` and `function`
// declarations are exposed through `import "Model.js" as Model`, and `export`
// is a syntax error. Keep this file free of `export`.

// Nerd Font glyphs. Written as escapes so the file stays plain ASCII.
var GLYPH = "\uF201"; // nf-fa-chart_line — the widget's own mark
var GLYPH_BOLT = "\uF0E7"; // nf-fa-bolt
var GLYPH_GAUGE = "\uF0E4"; // nf-fa-tachometer
var GLYPH_SIGNAL = "\uF012"; // nf-fa-signal
var GLYPH_PLUG = "\uF1E6"; // nf-fa-plug
var GLYPH_UNKNOWN = "\uF128"; // nf-fa-question

/** The argv for `riglol measure --json`. */
function measureCommand(binary, workspace, command) {
  var args = [binary || "riglol", "measure", "--json"];
  if (workspace) args.push("--workspace", String(workspace));
  if (command) args.push("--command", String(command));
  return args;
}

/** The argv for `riglol measure --json` of one workspace instrument. */
function instrumentMeasureCommand(binary, workspace, instrumentId) {
  var args = [
    binary || "riglol",
    "measure",
    "--json",
    "--instrument",
    String(instrumentId),
  ];
  if (workspace) args.push("--workspace", String(workspace));
  return args;
}

/** The argv for `riglol workspace remove <instrument>`. */
function removeCommand(binary, workspace, instrumentId) {
  // The panel is not a terminal, so the CLI's confirmation guard needs
  // --yes; the panel itself asks for a second tap before calling this.
  var args = [binary || "riglol", "workspace", "remove", String(instrumentId), "--yes"];
  if (workspace) args.push("--workspace", String(workspace));
  return args;
}

/** The argv for `riglol autoscale --json`. */
function autoscaleCommand(binary, workspace) {
  var args = [binary || "riglol", "autoscale", "--json"];
  if (workspace) args.push("--workspace", String(workspace));
  return args;
}

/**
 * The argv for a full discovery pass, including mDNS and the subnet scan.
 *
 * Read-only: detection lists what it finds and the panel adds an instrument
 * only when the user taps Add, so a scan can never change the workspace.
 */
function discoverCommand(binary) {
  return [
    binary || "riglol",
    "discover",
    "--json",
    "--mdns",
    "--timeout",
    "3",
  ];
}

/** The argv for `riglol workspace add` for one discovered instrument. */
function addCommand(binary, workspace, instrument) {
  var entry = instrument || {};
  var device = entry.device || {};
  var args = [binary || "riglol", "workspace", "add", discoveryAddress(entry)];
  if (device.usb) {
    args.push("--usb");
  } else if (device.vxi11_port) {
    args.push("--port", String(device.vxi11_port));
  } else if (device.raw_port) {
    args.push("--raw", "--port", String(device.raw_port));
  }
  if (workspace) args.push("--workspace", String(workspace));
  return args;
}

/** The argv for `riglol workspace edit` with the given options. */
function editCommand(binary, workspace, instrumentId, options) {
  var opts = options || {};
  var args = [binary || "riglol", "workspace", "edit", String(instrumentId)];
  if (opts.label !== undefined) args.push("--label", String(opts.label));
  if (opts.timeout !== undefined && opts.timeout !== null)
    args.push("--timeout", String(opts.timeout));
  if (opts.port === null) args.push("--clear-port");
  else if (opts.port !== undefined) args.push("--port", String(opts.port));
  if (opts.transport) args.push("--" + String(opts.transport));
  if (workspace) args.push("--workspace", String(workspace));
  return args;
}

/** The argv for the native folder picker (zenity ships with Omarchy). */
function filePickerCommand() {
  return [
    "zenity",
    "--file-selection",
    "--title=omariglol - choose a Python script",
    "--file-filter=Python scripts | *.py",
    "--file-filter=All files | *",
  ];
}

/** The argv for `riglol run <script>`. */
function scriptCommand(binary, path) {
  return [binary || "riglol", "run", String(path)];
}

/**
 * Parse a `riglol measure --json` report.
 *
 * Returns the report object, or null when the text is not a report (a CLI
 * error, a partial write, an empty stream).
 */
function parseReport(text) {
  var raw = String(text || "").trim();
  if (!raw) return null;
  try {
    var parsed = JSON.parse(raw);
    if (!parsed || !Array.isArray(parsed.results)) return null;
    return parsed;
  } catch (e) {
    return null;
  }
}

/**
 * Parse a `riglol discover --json` report.
 *
 * Returns the report object, or null when the text is not a discovery report.
 */
function parseDiscovery(text) {
  var raw = String(text || "").trim();
  if (!raw) return null;
  try {
    var parsed = JSON.parse(raw);
    if (!parsed || !Array.isArray(parsed.found)) return null;
    return parsed;
  } catch (e) {
    return null;
  }
}

/** The first non-empty line of a blob of text, for error messages. */
function firstLine(text) {
  var lines = String(text || "").split("\n");
  for (var i = 0; i < lines.length; i++) {
    var line = lines[i].trim();
    if (line) return line;
  }
  return "";
}

/** The basename of a path, for the script button. */
function scriptName(path) {
  var value = String(path || "");
  if (!value) return "";
  var parts = value.split("/");
  return parts[parts.length - 1] || value;
}

/** Format a number with an SI prefix, e.g. 1234567 -> "1.23 M". */
function formatMeasurement(value, unit) {
  var n = Number(value);
  if (!isFinite(n)) return String(value);
  if (n === 0) return "0 " + (unit || "");

  var abs = Math.abs(n);
  var prefixes = [
    [1e9, "G"],
    [1e6, "M"],
    [1e3, "k"],
    [1, ""],
    [1e-3, "m"],
    [1e-6, "\u00B5"],
    [1e-9, "n"],
  ];
  for (var i = 0; i < prefixes.length; i++) {
    if (abs >= prefixes[i][0] || i === prefixes.length - 1) {
      var scaled = n / prefixes[i][0];
      var magnitude = Math.abs(scaled);
      var text =
        magnitude >= 100
          ? scaled.toFixed(0)
          : magnitude >= 10
            ? scaled.toFixed(1)
            : scaled.toFixed(2);
      return text + " " + prefixes[i][1] + (unit || "");
    }
  }
  return String(value);
}

/** The glyph for an instrument type (kebab-case, as the CLI emits it). */
function instrumentGlyph(type) {
  switch (String(type || "")) {
    case "oscilloscope":
    case "spectrum-analyzer":
      return GLYPH;
    case "multimeter":
      return GLYPH_GAUGE;
    case "power-supply":
    case "electronic-load":
      return GLYPH_BOLT;
    case "signal-generator":
      return GLYPH_SIGNAL;
    case "switch-module":
      return GLYPH_PLUG;
    default:
      return GLYPH_UNKNOWN;
  }
}

/** A best-effort instrument type from a discovery entry's model/IDN. */
function discoveredType(instrument) {
  var source = instrument || {};
  var text = String(source.model || source.idn || "").toLowerCase();
  var capabilities = Array.isArray(source.capabilities)
    ? source.capabilities.join(" ").toLowerCase()
    : "";
  var haystack = text + " " + capabilities;

  if (haystack.indexOf("multimeter") >= 0 || haystack.indexOf("dmm") >= 0)
    return "multimeter";
  if (haystack.indexOf("electronic-load") >= 0 || haystack.indexOf("electronic load") >= 0)
    return "electronic-load";
  if (haystack.indexOf("power-supply") >= 0 || haystack.indexOf("power supply") >= 0 || haystack.indexOf("psu") >= 0)
    return "power-supply";
  if (haystack.indexOf("signal-generator") >= 0 || haystack.indexOf("signal generator") >= 0)
    return "signal-generator";
  if (haystack.indexOf("spectrum") >= 0 || haystack.indexOf("analyzer") >= 0)
    return "spectrum-analyzer";
  if (haystack.indexOf("switch") >= 0 || haystack.indexOf("matrix") >= 0)
    return "switch-module";
  if (haystack.indexOf("oscilloscope") >= 0 || haystack.indexOf("scope") >= 0
      || haystack.indexOf("dso") >= 0 || haystack.indexOf("mso") >= 0)
    return "oscilloscope";
  return "unknown";
}

/** The glyph for a discovery entry. */
function discoveredGlyph(instrument) {
  return instrumentGlyph(discoveredType(instrument));
}

/** A display name for a discovery entry. */
function discoveryName(instrument) {
  var entry = instrument || {};
  var device = entry.device || {};
  var name = entry.model || entry.product || device.mdns_name || device.hostname || "";
  var cleaned = String(name || "").replace(/\uFFFD/g, "").replace(/[^\x20-\x7E\u00A0-\uFFFF]/g, "").trim();
  if (cleaned) return cleaned;
  var addr = discoveryAddress(entry);
  return addr || "Unknown device";
}

/** Format a USB selector object from a serialized device. */
function usbSelectorString(usb) {
  if (!usb) return "";
  var vid = Number(usb.vendor || 0);
  var pid = Number(usb.product || 0);
  var hex = function(n) {
    var s = n.toString(16).toUpperCase();
    while (s.length < 4) s = "0" + s;
    return "0x" + s;
  };
  var out = "usb:" + hex(vid) + ":" + hex(pid);
  if (usb.serial) out += ":" + usb.serial;
  else if (usb.bus !== undefined && usb.bus !== null
      && usb.address !== undefined && usb.address !== null)
    out += ":" + usb.bus + "." + usb.address;
  return out;
}

/** The address of a discovery entry. */
function discoveryAddress(instrument) {
  var entry = instrument || {};
  var device = entry.device || {};
  if (device.usb) return usbSelectorString(device.usb);
  var addr = String(device.address || "");
  if (addr === "0.0.0.0" || addr === "::") return "";
  return addr;
}

/** The discovery method, in the CLI's kebab-case form. */
function discoveryMethod(instrument) {
  var device = (instrument && instrument.device) || {};
  return String(device.method || "");
}

/** The secondary line for a discovery row. */
function discoveryMeta(instrument) {
  var entry = instrument || {};
  var parts = [];
  var address = discoveryAddress(entry);
  var method = discoveryMethod(entry);
  if (address) parts.push(address);
  if (method) parts.push(method);
  var vendor = String(entry.vendor || "").replace(/\uFFFD/g, "").trim();
  var serial = String(entry.serial || "").replace(/\uFFFD/g, "").trim();
  if (vendor) parts.push(vendor);
  if (serial) parts.push(serial);
  return parts.filter(function(p) { return p && p !== "0.0.0.0"; }).join(" \u00B7 ");
}

/** A one-line summary of a discovery report. */
function discoverySummary(report) {
  if (!report || !Array.isArray(report.found)) return "";
  var parts = [report.found.length + " found"];
  if (typeof report.probed_hosts === "number")
    parts.push(report.probed_hosts + " probed");
  if (typeof report.elapsed_ms === "number")
    parts.push(Math.round(report.elapsed_ms) + " ms");
  return parts.join(" \u00B7 ");
}

/** The value cell for one result: the reading, or the error. */
function resultValue(result) {
  if (!result) return "-";
  if (result.error) return "! " + result.error;
  if (result.value === undefined || result.value === null || result.value === "")
    return "-";
  return String(result.value);
}

/** Merge a per-instrument measure report into an existing report. */
function mergeReport(report, fresh) {
  if (!report || !fresh || !Array.isArray(fresh.results)) return report;
  var results = Array.isArray(report.results) ? report.results.slice() : [];
  for (var i = 0; i < fresh.results.length; i++) {
    var item = fresh.results[i];
    var replaced = false;
    for (var j = 0; j < results.length; j++) {
      if (results[j].instrument_id === item.instrument_id) {
        results[j] = item;
        replaced = true;
        break;
      }
    }
    if (!replaced) results.push(item);
  }
  var merged = {};
  for (var key in report) merged[key] = report[key];
  merged.results = results;
  return merged;
}

/** A one-line summary of an autoscale report. */
function autoscaleSummary(report) {
  if (!report || !Array.isArray(report.results)) return "";
  var total = report.results.length;
  var executed = 0;
  var skipped = 0;
  var failed = 0;
  for (var i = 0; i < total; i++) {
    var r = report.results[i];
    if (r.error) failed++;
    else if (r.executed) executed++;
    else skipped++;
  }
  var parts = [executed + " autoscaled"];
  if (skipped > 0) parts.push(skipped + " skipped");
  if (failed > 0) parts.push(failed + " failed");
  return parts.join(" \u00B7 ");
}

/** A one-line summary of a report, e.g. "3 measured · 1 failed". */
function summarize(report) {
  if (!report || !Array.isArray(report.results)) return "";
  var total = report.results.length;
  var measured = 0;
  var failed = 0;
  for (var i = 0; i < total; i++) {
    var r = report.results[i];
    if (r.error) failed++;
    else if (r.is_measurement) measured++;
  }
  var parts = [measured + " measured"];
  if (failed > 0) parts.push(failed + " failed");
  parts.push(total + " total");
  return parts.join(" \u00B7 ");
}

/** Visual state for the widget: "idle" | "measuring" | "error". */
function widgetState(measuring, lastError) {
  if (lastError) return "error";
  if (measuring) return "measuring";
  return "idle";
}

/**
 * The compact bar label.
 *
 * A glyph plus the measured/total count once a report exists, a glyph plus an
 * ellipsis while measuring, a glyph plus a bang on error, and the bare glyph
 * before the first run.
 */
function barLabel(report, measuring, lastError) {
  if (lastError) return GLYPH + " !";
  if (measuring) return GLYPH + " \u2026";
  if (!report || !Array.isArray(report.results)) return GLYPH;
  var total = report.results.length;
  var measured = 0;
  for (var i = 0; i < total; i++) {
    if (report.results[i].is_measurement && !report.results[i].error) measured++;
  }
  return GLYPH + " " + measured + "/" + total;
}
