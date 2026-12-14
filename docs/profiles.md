# Instrument profiles

The compiled driver table covers the instrument families the project ships.
A **profile** extends it from data: a small JSON document that describes an
instrument by its `*IDN?` prefix and gives it a type and a named command
surface, loaded from `~/.config/omariglol/profiles/*.json`. No rebuild needed.

## A profile

```json
{
  "name": "Acme Spectrum",
  "manufacturer": "Acme",
  "idn_prefixes": ["ACME,ASPECTRUM"],
  "instrument_type": "spectrum-analyzer",
  "notes": "Bench unit, firmware 2.0",
  "commands": [
    { "name": "peak_search", "scpi": ":PEAK", "query": false,
      "group": "measure", "description": "Find the peak marker" },
    { "name": "measure_peak", "scpi": ":MEAS:PEAK?", "query": true,
      "group": "measure", "description": "Peak frequency and level" }
  ]
}
```

| Field | Meaning |
| --- | --- |
| `name` | Unique display name; also the file name (slugified) |
| `manufacturer` | Vendor label |
| `idn_prefixes` | Upper-case prefixes of the instrument's `*IDN?` reply |
| `instrument_type` | `oscilloscope`, `power-supply`, `signal-generator`, `multimeter`, `spectrum-analyzer`, `electronic-load`, `switch-module`, `vector-network-analyzer`, `data-acquisition` or `unknown` |
| `commands` | Named operations: `name`, `scpi`, `query`, optional `group`/`description` |
| `notes` | Optional free text |

## Using it

```bash
riglol profile add my-scope.json      # validate and save
riglol profile list
riglol profile show "Acme Spectrum"
riglol profile show "ACME,ASPECTRUM,1,2.0"   # or match by *IDN?
riglol profile remove "Acme Spectrum" --yes
```

Once saved, the profile is consulted by `riglol driver` and by the desktop
instrument views whenever no compiled profile matches the `*IDN?` string.
Lookup uses the longest matching prefix, so a user profile can specialise a
broader one; a later-loaded profile wins a tie.

## Rules

- A profile needs a non-empty name and at least one non-empty `*IDN?` prefix.
- Command names must be unique within a profile, and every command needs a
  name and a SCPI string.
- Files that are corrupt or invalid are skipped on load, and duplicate names
  are ignored, so one bad profile cannot hide the rest.
- Compiled profiles take precedence over the database.
