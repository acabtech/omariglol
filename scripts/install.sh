#!/usr/bin/env bash
# Install omariglol for the invoking user.
#
# Installs the CLI, the Omarchy theme template, and the shell plugin, sets up a
# default configuration, and registers the plugin with the running shell. The
# install is per-user and idempotent: re-running it after a pull replaces the
# plugin tree and keeps an existing configuration. Steps that need to write
# outside the user's home (e.g. --system) escalate to root with sudo.
#
# Usage:
#   scripts/install.sh [options]
#
# Options:
#   --system            Install the CLI to /usr/local/bin (escalates to root).
#   --no-build          Do not build; use the binaries already in target/release.
#   --theme-only        Install only the Omarchy theme template.
#   --plugin-only       Install only the shell plugin.
#   --plugin-section S  Bar section for the plugin widget (default: right).
#   --force             Overwrite an existing configuration file.
#   -h, --help          Show this help.
#
# Examples:
#   scripts/install.sh
#   scripts/install.sh --no-build
#   sudo scripts/install.sh --system
set -euo pipefail

orig_args=("$@")

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$here"

# --- Shared conventions -----------------------------------------------------
# Resolve the invoking user and their home so per-user paths and the shared log
# directory stay correct even after escalating to root with sudo.
target_user="${SUDO_USER:-${USER:-$(id -un)}}"
target_home="$(getent passwd "$target_user" 2>/dev/null | cut -d: -f6 || true)"
[[ -n "$target_home" ]] || target_home="${HOME:-/root}"
state_dir="${OMARIGLOL_STATE_DIR:-$target_home/.local/state/omariglol}"
log_dir="$state_dir/logs"
mkdir -p "$log_dir"
log_file="$log_dir/install.log"

# Every message is mirrored into the shared log directory with a timestamp.
_log() {
  [[ -n "$log_file" ]] || return 0
  printf '%s %s\n' "$(date -Is)" "$*" >>"$log_file" 2>/dev/null || true
}
log() {
  printf '\033[1;34m==>\033[0m %s\n' "$*"
  _log "INFO  $*"
}
warn() {
  printf '\033[1;33m==>\033[0m %s\n' "$*" >&2
  _log "WARN  $*"
}
die() {
  printf '\033[1;31m==>\033[0m %s\n' "$*" >&2
  _log "ERROR $*"
  exit 1
}

# Re-exec the whole script under sudo when a step needs root. The state dir and
# the resolved omarchy path are passed through so the escalated run logs to the
# same place and can still register the plugin (sudo resets PATH).
ensure_root() {
  [[ "$(id -u)" -eq 0 ]] && return 0
  command -v sudo >/dev/null 2>&1 || die "root is required but sudo was not found"
  log "escalating to root (sudo)"
  exec sudo env OMARIGLOL_STATE_DIR="$state_dir" \
    OMARIGLOL_OMARCHY_BIN="$omarchy_bin" \
    "$here/scripts/$(basename "$0")" "${orig_args[@]}"
}

# When running as root, hand a freshly written path back to the invoking user so
# a `sudo scripts/install.sh` does not leave root-owned files in their home.
own() {
  [[ "$(id -u)" -eq 0 && -n "$target_user" && "$target_user" != "root" ]] || return 0
  chown -R "$target_user" "$@" 2>/dev/null || true
}

have() { command -v "$1" >/dev/null 2>&1; }

# Resolve the Omarchy CLI once, before any sudo re-exec can reset PATH.
# `sudo` uses its own secure_path, which normally drops the user's
# ~/.local/bin, so capturing the absolute path here is what keeps the plugin
# registration step from silently skipping under `--system`.
omarchy_bin="${OMARIGLOL_OMARCHY_BIN:-$(command -v omarchy 2>/dev/null || true)}"

# Run a command as the invoking user. When the script is escalated to root,
# omarchy must still write into the target user's shell config, not root's.
run_as_target() {
  if [[ "$(id -u)" -eq 0 && -n "$target_user" && "$target_user" != "root" ]]; then
    sudo -u "$target_user" -- "$@"
  else
    "$@"
  fi
}

# --- Argument parsing -------------------------------------------------------
system_install=0
do_build=1
theme_only=0
plugin_only=0
force=0
plugin_enabled=1
plugin_section="${OMARIGLOL_PLUGIN_SECTION:-right}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --system)
      system_install=1
      shift
      ;;
    --no-build)
      do_build=0
      shift
      ;;
    --theme-only)
      theme_only=1
      shift
      ;;
    --plugin-only)
      plugin_only=1
      shift
      ;;
    --force)
      force=1
      shift
      ;;
    --plugin-section)
      plugin_section="${2:?--plugin-section requires a value}"
      shift 2
      ;;
    -h | --help)
      sed -n '2,24p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      die "unknown option: $1"
      ;;
  esac
done

# --- Dependency resolution --------------------------------------------------
# The build needs cargo; the GUI build needs node/npm; the plugin registration
# needs omarchy. Missing optional tools are warnings; a missing required tool is
# fatal only when the step that needs it will actually run.
resolve_deps() {
  log "resolving dependencies"
  local missing=0
  if [[ "$do_build" == 1 ]]; then
    if have cargo; then
      log "cargo: $(cargo --version 2>/dev/null)"
    else
      warn "cargo not found; install Rust (https://rustup.rs) or pass --no-build"
      missing=1
    fi
  fi
  if have node; then log "node: $(node --version 2>/dev/null)"; else warn "node not found; the GUI build will be skipped"; fi
  if have npm; then log "npm: $(npm --version 2>/dev/null)"; else warn "npm not found; the GUI build will be skipped"; fi
  if have python3; then log "python3: $(python3 --version 2>/dev/null)"; else warn "python3 not found; scripting support will be unavailable"; fi
  if have omarchy; then log "omarchy: found"; else warn "omarchy not found; the plugin cannot be registered automatically"; fi
  if have git; then log "git: $(git --version 2>/dev/null)"; else warn "git not found"; fi
  [[ "$missing" == 0 ]] || die "required dependencies are missing"
}

# --- Build ------------------------------------------------------------------
build_binaries() {
  [[ "$do_build" == 1 ]] || {
    log "skipping build (--no-build)"
    return 0
  }
  log "building the CLI (release)"
  # `make build` compiles the workspace and publishes the binaries to bin/;
  # fall back to a plain cargo build when make is unavailable.
  if have make; then
    make build
  else
    cargo build --release --locked --workspace
  fi
  if have npm; then
    log "building the desktop frontend"
    npm install --no-audit --no-fund
    npm run build
  else
    warn "npm not found; skipping the desktop frontend build"
  fi
}

# --- Install steps ----------------------------------------------------------
install_cli() {
  # A source checkout builds into target/release; a release bundle ships the
  # prebuilt binary in bin/. Accept either so `--no-build` works from both.
  local src="$here/target/release/riglol"
  if [[ ! -x "$src" && -x "$here/bin/riglol" ]]; then
    src="$here/bin/riglol"
  fi
  [[ -x "$src" ]] || die "CLI binary not found at target/release/riglol or bin/riglol; run without --no-build"
  if [[ "$system_install" == 1 ]]; then
    ensure_root
    log "installing the CLI to /usr/local/bin/riglol"
    install -Dm755 "$src" /usr/local/bin/riglol
  else
    log "installing the CLI to $target_home/.local/bin/riglol"
    install -Dm755 "$src" "$target_home/.local/bin/riglol"
    own "$target_home/.local/bin/riglol"
  fi
}

setup_config() {
  local cfg_dir="$target_home/.config/omariglol"
  local cfg="$cfg_dir/config.toml"
  if [[ -f "$cfg" && "$force" != 1 ]]; then
    log "keeping existing $cfg"
    return 0
  fi
  log "writing default configuration to $cfg"
  mkdir -p "$cfg_dir"
  cat >"$cfg" <<'TOML'
# omariglol configuration.
# See docs/architecture.md for the full reference.

[discovery]
timeout_ms = 2000
mdns = true

[transport]
default = "vxi11"
port = 5025

[ui]
theme = "omarchy"
TOML
  own "$cfg_dir"
}

install_theme() {
  local src="$here/omarchy/themed/omariglol-theme.toml.tpl"
  [[ -f "$src" ]] || die "theme template not found at $src"
  local dest="$target_home/.config/omarchy/themed"
  log "installing the theme template to $dest"
  mkdir -p "$dest"
  install -m644 "$src" "$dest/omariglol-theme.toml.tpl"
  own "$dest"
  if have omarchy-theme-refresh; then
    log "regenerating themed configs"
    omarchy-theme-refresh >/dev/null 2>&1 || warn "theme refresh failed; switch theme once manually"
  else
    warn "omarchy-theme-refresh not found; switch theme once to generate the config"
  fi
}

install_plugin() {
  local src="$here/omarchy/plugin"
  [[ -d "$src" ]] || die "plugin directory not found at $src"
  local dest="$target_home/.config/omarchy/plugins/tech.alatcerdas.omariglol"
  local section="$plugin_section"
  # The repository root has a manifest for `omarchy plugin add`, but the
  # installer deliberately copies the plugin tree directly: it must also work
  # from a release bundle and must not depend on omarchy's clone cache.
  log "installing the shell plugin to $dest"
  mkdir -p "$(dirname "$dest")"
  # Replace the plugin tree wholesale so a newer version's dropped files do not
  # linger next to the freshly installed ones.
  rm -rf "$dest"
  cp -r "$src" "$dest"
  # Remove the pre-rename plugin tree so it cannot stay enabled alongside the
  # new id and show a duplicate widget in the bar.
  rm -rf "$target_home/.config/omarchy/plugins/acabtech.omariglol"
  own "$(dirname "$dest")"

  if [[ -z "$omarchy_bin" ]]; then
    plugin_enabled=0
    warn "omarchy not found; enable the plugin via Setup > Plugins"
    return 0
  fi

  log "enabling tech.alatcerdas.omariglol in the bar (--section $section)"

  # A bar widget needs a *section*. `omarchy plugin enable <id>` with no
  # placement marks it enabled but never adds it to the bar layout, so the
  # widget is silently absent. Always pass --section.
  #
  # Do not `omarchy shell rescanPlugins` first: `plugin enable` reads the
  # plugins directory directly and rewrites shell.json itself, and a rescan
  # issued just before it can race with that write and make enable fail
  # intermittently ("could not enable the plugin" on a plugin that is
  # otherwise discovered). Retry a couple of times to absorb a transient
  # shell.json lock.
  local attempt=1
  local max_attempts=3
  until run_as_target "$omarchy_bin" plugin enable tech.alatcerdas.omariglol --section "$section"; do
    if [[ "$attempt" -ge "$max_attempts" ]]; then
      plugin_enabled=0
      warn "could not enable the plugin after $attempt attempts"
      warn "run: omarchy plugin enable tech.alatcerdas.omariglol --section $section"
      warn "or use Setup > Plugins in the Omarchy menu"
      return 1
    fi
    warn "enable failed (attempt $attempt/$max_attempts); retrying"
    attempt=$((attempt + 1))
    sleep 0.5
  done

  log "plugin enabled; it appears in the $section bar section after a shell restart"
}

restart_shell() {
  if [[ -n "$omarchy_bin" ]]; then
    log "restarting the shell"
    run_as_target "$omarchy_bin" restart shell >/dev/null 2>&1 ||
      warn "could not restart the shell; run 'omarchy restart shell'"
  elif have omarchy-shell; then
    omarchy-shell shell rescanPlugins >/dev/null 2>&1 || warn "could not rescan plugins"
  else
    warn "omarchy not found; restart the shell manually"
  fi
}

# Confirm the plugin ended up enabled and in the bar, and say plainly what to do
# if it did not. A plugin that is installed but not placed is invisible, which
# is the failure this guards against.
verify_plugin() {
  [[ -n "$omarchy_bin" ]] || return 0
  local listing
  listing="$(run_as_target "$omarchy_bin" plugin list --json 2>/dev/null || true)"
  case "$listing" in
    *'"id":"tech.alatcerdas.omariglol"'*)
      if printf '%s' "$listing" | grep -q '"id":"tech.alatcerdas.omariglol"[^}]*"enabled":true'; then
        log "verified: tech.alatcerdas.omariglol is enabled"
      else
        warn "tech.alatcerdas.omariglol is installed but disabled"
        warn "run: omarchy plugin enable tech.alatcerdas.omariglol right"
      fi
      ;;
    *)
      warn "tech.alatcerdas.omariglol was not discovered by omarchy"
      ;;
  esac
}

# --- Main -------------------------------------------------------------------
log "installing omariglol for $target_user"

if [[ "$theme_only" == 0 ]]; then
  resolve_deps
  build_binaries
fi

if [[ "$plugin_only" == 0 ]]; then
  install_theme
fi

if [[ "$theme_only" == 0 ]]; then
  install_cli
  setup_config
  if ! install_plugin; then
    plugin_enabled=0
  fi
  restart_shell
  if [[ "$plugin_enabled" == 1 ]]; then
    verify_plugin
  fi
fi

log "omariglol installed"
if [[ "$system_install" == 1 ]]; then
  echo "  CLI:    /usr/local/bin/riglol"
else
  echo "  CLI:    $target_home/.local/bin/riglol"
fi
echo "  config: $target_home/.config/omariglol/config.toml"
echo "  plugin: $target_home/.config/omarchy/plugins/tech.alatcerdas.omariglol"
echo "  logs:   $log_dir"
if [[ "$plugin_enabled" == 0 ]]; then
  warn "the bar widget is NOT active; run 'omarchy plugin enable tech.alatcerdas.omariglol --section $plugin_section' (or use Setup > Plugins in the Omarchy menu) and restart the shell"
fi
