#!/usr/bin/env bash
# Per-user install of the benchit-telemetry logger and the desktop panel with its taskbar
# indicator. No sudo. Safe to re-run; it replaces binaries (previous ones kept as *.prev) and the
# panel unit (previous one kept as *.bak).
#
#   contrib/install.sh [--data-dir DIR] [--no-build] [--no-panel] [--no-extension]
#
# Steps: build (release) unless target/release has the binaries, copy them to ~/.local/bin,
# install and start the user units, and on GNOME make sure the AppIndicator extension
# (appindicatorsupport@rgcjonas.gmail.com) is installed and enabled, because stock GNOME Shell
# does not draw tray items without it.
set -euo pipefail

UUID="appindicatorsupport@rgcjonas.gmail.com"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${HOME}/.local/bin"
UNITS="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
DEFAULT_DIR='%h/.local/state/benchit-telemetry'
DATA_DIR=""
BUILD=1
PANEL=1
EXT=1

while [ $# -gt 0 ]; do
  case "$1" in
    --data-dir) DATA_DIR="${2:?--data-dir needs a path}"; shift ;;
    --no-build) BUILD=0 ;;
    --no-panel) PANEL=0 ;;
    --no-extension) EXT=0 ;;
    -h | --help) sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
  shift
done

say() { printf 'install: %s\n' "$*"; }
warn() { printf 'install: WARNING: %s\n' "$*" >&2; }

# Data directory: --data-dir, else whatever an installed unit already uses (so an older
# ~/telemetry layout keeps working), else the standard state directory.
existing_dir() {
  local f
  for f in "$UNITS/benchit-panel.service" "$UNITS/benchit-telemetry.service"; do
    [ -f "$f" ] || continue
    sed -n 's/^Environment=BENCHIT_TELEMETRY_DIR=//p' "$f" | head -n1 | grep . && return 0
  done
  return 1
}
if [ -z "$DATA_DIR" ]; then
  DATA_DIR="$(existing_dir || true)"
  [ -n "$DATA_DIR" ] || DATA_DIR="$DEFAULT_DIR"
fi

# 1. binaries
want=(benchit-telemetry)
[ "$PANEL" = 1 ] && want+=(benchit-panel)
missing=0
for b in "${want[@]}"; do [ -x "$ROOT/target/release/$b" ] || missing=1; done
if [ "$BUILD" = 1 ] && [ "$missing" = 1 ]; then
  say "building (cargo build --release --locked)"
  (cd "$ROOT" && cargo build --release --locked)
fi
mkdir -p "$BIN" "$UNITS"
for b in "${want[@]}"; do
  src="$ROOT/target/release/$b"
  [ -x "$src" ] || { echo "install: $src not found (build first or drop --no-build)" >&2; exit 1; }
  if [ -f "$BIN/$b" ] && ! cmp -s "$src" "$BIN/$b"; then cp -p "$BIN/$b" "$BIN/$b.prev"; fi
  # a running binary cannot be overwritten in place; rename over it instead
  install -m755 "$src" "$BIN/$b.new" && mv -f "$BIN/$b.new" "$BIN/$b"
  say "installed $BIN/$b"
done

# 2. units
render() { # unit file -> stdout, with the data directory set
  local f="$1"
  if [ "$DATA_DIR" = "$DEFAULT_DIR" ]; then cat "$f"; return; fi
  # escape the path for use in a sed replacement (backslash, the | delimiter and &)
  local esc
  esc="$(printf '%s' "$DATA_DIR" | sed -e 's/[\\|&]/\\&/g')"
  sed "s|^Environment=BENCHIT_TELEMETRY_DIR=.*|Environment=BENCHIT_TELEMETRY_DIR=$esc|" "$f" |
    if grep -q '^ProtectSystem=' "$f"; then sed "/^Environment=BENCHIT_TELEMETRY_DIR=/a ReadWritePaths=$esc"; else cat; fi
}
put_unit() { # name, replace-if-present
  local name="$1" replace="$2" dst="$UNITS/$1" tmp
  tmp="$(mktemp)"
  render "$ROOT/contrib/systemd/$name" >"$tmp"
  if [ -f "$dst" ]; then
    if cmp -s "$tmp" "$dst"; then rm -f "$tmp"; return; fi
    if [ "$replace" != 1 ]; then rm -f "$tmp"; say "kept existing $name"; return; fi
    cp -p "$dst" "$dst.bak"
  fi
  install -m644 "$tmp" "$dst"; rm -f "$tmp"
  say "installed $dst"
}
put_unit benchit-telemetry.service 0   # may carry local flags (--panel-json, data dir): never overwritten
[ "$PANEL" = 1 ] && put_unit benchit-panel.service 1

# 2b. desktop application entry, launcher, and icon
if [ "$PANEL" = 1 ] && [ -d "$ROOT/contrib/desktop" ]; then
  data_home="${XDG_DATA_HOME:-$HOME/.local/share}"
  apps="$data_home/applications"
  icons="$data_home/icons/hicolor/scalable/apps"
  mkdir -p "$apps" "$icons"
  install -m755 "$ROOT/contrib/desktop/benchit-panel-launch" "$BIN/benchit-panel-launch"
  install -m644 "$ROOT/contrib/desktop/benchit-telemetry.svg" "$icons/benchit-telemetry.svg"
  esc_bin="$(printf '%s' "$BIN" | sed -e 's/[\\|&]/\\&/g')"
  esc_dir="$(printf '%s' "$DATA_DIR" | sed -e 's|^%h|'"$HOME"'|; s/[\\|&]/\\&/g')"
  sed -e "s|@BIN@|$esc_bin|g" "$ROOT/contrib/desktop/benchit-telemetry.desktop" > "$apps/benchit-telemetry.desktop"
  chmod 644 "$apps/benchit-telemetry.desktop"
  sed -i "s|^export BENCHIT_TELEMETRY_DIR=.*|export BENCHIT_TELEMETRY_DIR=\"\${BENCHIT_TELEMETRY_DIR:-$esc_dir}\"|" "$BIN/benchit-panel-launch"
  if command -v update-desktop-database >/dev/null; then
    update-desktop-database "$apps" >/dev/null 2>&1 || true
  fi
  if command -v gtk-update-icon-cache >/dev/null; then
    gtk-update-icon-cache -f -t "$data_home/icons/hicolor" >/dev/null 2>&1 || true
  fi
  say "installed desktop entry $apps/benchit-telemetry.desktop"
fi

# 3. start with the session. The panel needs the graphical session's variables in the manager.
for v in DISPLAY WAYLAND_DISPLAY XAUTHORITY DBUS_SESSION_BUS_ADDRESS; do
  if [ -n "${!v:-}" ] && ! systemctl --user show-environment | grep -q "^$v="; then
    systemctl --user import-environment "$v"
  fi
done
systemctl --user daemon-reload
systemctl --user enable --now benchit-telemetry.service
systemctl --user restart benchit-telemetry.service
if [ "$PANEL" = 1 ]; then
  systemctl --user enable benchit-panel.service
  if systemctl --user is-active --quiet graphical-session.target; then
    systemctl --user restart benchit-panel.service
  else
    say "no graphical session now; the panel starts at your next login"
  fi
fi

# 4. GNOME: the AppIndicator extension
need_relogin=0
gnome_major() { gnome-shell --version 2>/dev/null | sed -n 's/^GNOME Shell \([0-9]\{1,\}\).*/\1/p'; }
ext_dir() {
  local d
  for d in "$HOME/.local/share/gnome-shell/extensions/$UUID" "/usr/share/gnome-shell/extensions/$UUID"; do
    [ -d "$d" ] && { echo "$d"; return 0; }
  done
  return 1
}
gsettings_enable() { # works without a running shell, takes effect at next login
  local cur
  cur="$(gsettings get org.gnome.shell enabled-extensions)"
  case "$cur" in *"'$UUID'"*) return 0 ;; esac
  if [ "$cur" = "@as []" ] || [ "$cur" = "[]" ]; then cur="['$UUID']"; else cur="${cur%]}, '$UUID']"; fi
  gsettings set org.gnome.shell enabled-extensions "$cur"
}
fetch_extension() {
  local major="$1" info url zip
  command -v curl >/dev/null || return 1
  info="$(curl -fsSL --max-time 30 "https://extensions.gnome.org/extension-info/?uuid=$UUID&shell_version=$major")" || return 1
  if command -v jq >/dev/null; then url="$(printf '%s' "$info" | jq -r '.download_url // empty')"
  else url="$(printf '%s' "$info" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("download_url",""))')"; fi
  [ -n "$url" ] || return 1
  zip="$(mktemp --suffix=.zip)"
  curl -fsSL --max-time 120 -o "$zip" "https://extensions.gnome.org$url" || { rm -f "$zip"; return 1; }
  gnome-extensions install --force "$zip"; rm -f "$zip"
}
extension_hint() {
  warn "the AppIndicator extension is not set up, so the taskbar indicator has no host."
  warn "install it with your package manager, then log out and in once:"
  warn "  Oracle/RHEL (EPEL): sudo dnf install gnome-shell-extension-appindicator"
  warn "  Fedora:             sudo dnf install gnome-shell-extension-appindicator"
  warn "  Debian/Ubuntu:      sudo apt install gnome-shell-extension-appindicator"
}
if [ "$EXT" = 1 ] && [ "$PANEL" = 1 ] && command -v gnome-shell >/dev/null && command -v gnome-extensions >/dev/null; then
  if gnome-extensions list --enabled 2>/dev/null | grep -qx "$UUID"; then
    say "AppIndicator extension is enabled"
  elif gnome-extensions list 2>/dev/null | grep -qx "$UUID"; then
    gnome-extensions enable "$UUID" && say "enabled the AppIndicator extension"
  else
    # Not known to the running shell: missing, or installed after this session started.
    if ext_dir >/dev/null; then
      say "AppIndicator extension is installed but the running shell has not loaded it"
    else
      major="$(gnome_major)"
      say "installing the AppIndicator extension for GNOME Shell ${major:-?} (user level)"
      if [ -n "$major" ] && fetch_extension "$major"; then :; else extension_hint; fi
    fi
    if ext_dir >/dev/null; then
      gsettings_enable
      need_relogin=1
    fi
  fi
fi

# 5. check the indicator registered with a host
if [ "$PANEL" = 1 ] && systemctl --user is-active --quiet benchit-panel.service; then
  ok=0
  for _ in $(seq 1 20); do
    items="$(busctl --user get-property org.kde.StatusNotifierWatcher /StatusNotifierWatcher \
      org.kde.StatusNotifierWatcher RegisteredStatusNotifierItems 2>/dev/null || true)"
    case "$items" in *StatusNotifierItem-*) ok=1; break ;; esac
    sleep 0.5
  done
  if [ "$ok" = 1 ]; then
    say "taskbar indicator registered"
  elif [ "$need_relogin" = 1 ]; then
    say "log out and back in once: GNOME loads the AppIndicator extension at login, then the"
    say "indicator (live CPU/GPU temperatures in the top bar) appears on its own"
  else
    warn "taskbar indicator is not registered with a host yet; see the messages above"
  fi
fi
say "done"
