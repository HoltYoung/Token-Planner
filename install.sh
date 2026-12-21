#!/usr/bin/env bash
# Token Planner one-line installer for macOS / Linux.
#   curl -fsSL https://raw.githubusercontent.com/HoltYoung/Token-Planner/master/install.sh | bash
#
# Builds from source (no Gatekeeper quarantine) into ~/.token-planner and starts it.
#
#   macOS            floating overlay, started at login (LaunchAgent)
#   Linux + GNOME    top-bar indicator (a GNOME Shell extension) — no window at all
#   other Linux      floating overlay, app-menu entry, started at login
#
# Linux build packages are installed for Fedora (dnf) and Debian/Ubuntu (apt).
#
# Environment:
#   TOKPLAN_OVERLAY=1   on GNOME, install the floating overlay as well
#   TOKPLAN_REPO=URL    build from another clone/fork
set -euo pipefail

REPO="${TOKPLAN_REPO:-https://github.com/HoltYoung/Token-Planner}"
DIR="$HOME/.token-planner"
OS="$(uname -s)"
EXT_UUID="token-planner@holtyoung.github.io"
say() { printf "\033[36m==>\033[0m %s\n" "$1"; }

# What gets installed on this machine.
INDICATOR=0   # GNOME top-bar indicator
OVERLAY=1     # floating Tauri overlay
if [ "$OS" = "Linux" ]; then
  case "${XDG_CURRENT_DESKTOP:-}" in *GNOME*)
    if command -v gnome-extensions >/dev/null 2>&1; then
      INDICATOR=1
      [ "${TOKPLAN_OVERLAY:-0}" = "1" ] || OVERLAY=0
    fi ;;
  esac
fi

# --- macOS: need Xcode command line tools (compiler/linker) ---
if [ "$OS" = "Darwin" ]; then
  if ! xcode-select -p >/dev/null 2>&1; then
    say "Installing Xcode Command Line Tools — click 'Install' in the popup, then re-run this command."
    xcode-select --install || true
    exit 1
  fi
fi

# --- Linux: build packages. The indicator only needs a C toolchain; the
#     overlay also needs WebKitGTK. ---
if [ "$OS" = "Linux" ]; then
  if command -v dnf >/dev/null 2>&1; then
    DEPS="gcc git curl"
    [ "$OVERLAY" = 1 ] && DEPS="$DEPS gcc-c++ make pkgconf-pkg-config webkit2gtk4.1-devel openssl-devel libappindicator-gtk3-devel librsvg2-devel libxdo-devel"
    # Only ask for sudo when something is actually missing.
    # shellcheck disable=SC2086
    if ! rpm -q $DEPS >/dev/null 2>&1; then
      say "Installing Fedora build packages (sudo)…"
      # shellcheck disable=SC2086
      sudo dnf install -y $DEPS
    fi
  elif command -v apt-get >/dev/null 2>&1; then
    DEPS="build-essential git curl"
    [ "$OVERLAY" = 1 ] && DEPS="$DEPS wget file libwebkit2gtk-4.1-dev libxdo-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev"
    # shellcheck disable=SC2086
    if ! dpkg -s $DEPS >/dev/null 2>&1; then
      say "Installing Linux build packages (sudo)…"
      sudo apt-get update -y
      # shellcheck disable=SC2086
      sudo apt-get install -y $DEPS || true
    fi
  else
    say "Unknown Linux distro — if the build fails, install git, a C toolchain and (for the overlay) the WebKitGTK 4.1 development packages."
  fi
fi

# --- Rust toolchain ---
if ! command -v cargo >/dev/null 2>&1 && [ ! -x "$HOME/.cargo/bin/cargo" ]; then
  say "Installing Rust (rustup)…"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
fi
# shellcheck disable=SC1091
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
export PATH="$HOME/.cargo/bin:$PATH"

# --- Source ---
if [ -d "$DIR/.git" ]; then
  say "Updating source in $DIR…"
  git -C "$DIR" pull --ff-only
else
  say "Cloning into $DIR…"
  git clone --depth 1 "$REPO" "$DIR"
fi
cd "$DIR"

say "Building (first build takes a few minutes)…"
cargo build --release --bin tokplan
CLI="$DIR/target/release/tokplan"
BIN="$DIR/src-tauri/target/release/app"
if [ "$OVERLAY" = 1 ]; then
  cargo build --release --manifest-path src-tauri/Cargo.toml
  chmod +x "$BIN" 2>/dev/null || true
fi
chmod +x "$CLI" 2>/dev/null || true

# Put the CLI on PATH.
if [ "$OS" = "Linux" ]; then
  mkdir -p "$HOME/.local/bin"
  ln -sfn "$CLI" "$HOME/.local/bin/tokplan"
fi

# --- GNOME: top-bar indicator ---
RELOGIN=0
if [ "$INDICATOR" = 1 ]; then
  EXT_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/gnome-shell/extensions/$EXT_UUID"
  say "Installing the top-bar indicator…"
  mkdir -p "$EXT_DIR"
  cp -f "$DIR/gnome-extension/$EXT_UUID/"* "$EXT_DIR/"
  if gnome-extensions info "$EXT_UUID" >/dev/null 2>&1; then
    # Already known to GNOME (an update): switch it off and on to reload it.
    gnome-extensions disable "$EXT_UUID" >/dev/null 2>&1 || true
    gnome-extensions enable "$EXT_UUID" >/dev/null 2>&1 || true
  else
    # Brand new: GNOME only discovers extensions at login, so switch it on
    # for the next one.
    RELOGIN=1
    LIST="$(gsettings get org.gnome.shell enabled-extensions 2>/dev/null || echo "@as []")"
    case "$LIST" in
      *"$EXT_UUID"*) ;;
      "@as []"|"[]") gsettings set org.gnome.shell enabled-extensions "['$EXT_UUID']" ;;
      *) gsettings set org.gnome.shell enabled-extensions "${LIST%]}, '$EXT_UUID']" ;;
    esac
  fi
fi

# --- macOS: start the overlay at login via LaunchAgent ---
if [ "$OS" = "Darwin" ]; then
  PLIST="$HOME/Library/LaunchAgents/com.tokplan.overlay.plist"
  mkdir -p "$HOME/Library/LaunchAgents"
  cat > "$PLIST" <<PLISTEOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>com.tokplan.overlay</string>
  <key>ProgramArguments</key><array><string>$BIN</string></array>
  <key>RunAtLoad</key><true/>
</dict></plist>
PLISTEOF
  launchctl unload "$PLIST" >/dev/null 2>&1 || true
  launchctl load "$PLIST" >/dev/null 2>&1 || true
  say "Set to start automatically at login."
fi

# --- Linux overlay: app-menu entry, start at login, and a desktop hotkey ---
if [ "$OS" = "Linux" ] && [ "$OVERLAY" = 1 ]; then
  APPS="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
  mkdir -p "$APPS"
  cat > "$APPS/token-planner.desktop" <<DESKTOPEOF
[Desktop Entry]
Type=Application
Name=Token Planner
Comment=Claude, Codex and Antigravity plan usage overlay
Exec="$BIN"
Icon=$DIR/src-tauri/icons/128x128.png
Terminal=false
Categories=Utility;
StartupNotify=false
DESKTOPEOF
  if [ "$INDICATOR" = 0 ]; then
    AUTOSTART="${XDG_CONFIG_HOME:-$HOME/.config}/autostart"
    mkdir -p "$AUTOSTART"
    cp "$APPS/token-planner.desktop" "$AUTOSTART/token-planner.desktop"
    say "Added to the app menu and set to start automatically at login."
  else
    say "Added the overlay to the app menu (the top-bar indicator is what starts at login)."
  fi

  # Under Wayland an app cannot grab a global hotkey itself, so on GNOME bind
  # Ctrl+Alt+U to "app --toggle", which signals the running overlay.
  case "${XDG_CURRENT_DESKTOP:-}" in *GNOME*)
    if command -v gsettings >/dev/null 2>&1; then
      KSCHEMA="org.gnome.settings-daemon.plugins.media-keys"
      KPATH="/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/token-planner/"
      KLIST="$(gsettings get "$KSCHEMA" custom-keybindings 2>/dev/null || echo "@as []")"
      case "$KLIST" in
        *"$KPATH"*) ;;
        "@as []"|"[]") gsettings set "$KSCHEMA" custom-keybindings "['$KPATH']" ;;
        *) gsettings set "$KSCHEMA" custom-keybindings "${KLIST%]}, '$KPATH']" ;;
      esac
      gsettings set "$KSCHEMA.custom-keybinding:$KPATH" name "Token Planner: show/hide"
      gsettings set "$KSCHEMA.custom-keybinding:$KPATH" command "\"$BIN\" --toggle"
      gsettings set "$KSCHEMA.custom-keybinding:$KPATH" binding "<Control><Alt>u"
      say "Bound Ctrl+Alt+U to show/hide the overlay (GNOME keyboard shortcut)."
    fi ;;
  esac

  # Stop a copy from a previous install so the fresh build is the one running.
  pkill -f "^$BIN" >/dev/null 2>&1 || true
fi

# --- Launch the overlay (the indicator needs no launching) ---
if [ "$OVERLAY" = 1 ] && [ "$INDICATOR" = 0 ]; then
  say "Launching Token Planner…"
  if [ "$OS" = "Linux" ] && command -v setsid >/dev/null 2>&1; then
    setsid "$BIN" >/dev/null 2>&1 < /dev/null &
  else
    "$BIN" >/dev/null 2>&1 &
  fi
fi

echo
if [ "$INDICATOR" = 1 ]; then
  if [ "$RELOGIN" = 1 ]; then
    echo "  ✓ Token Planner is installed. Log out and back in once, and it appears in"
    echo "    the top bar (GNOME only loads a newly added extension at login)."
  else
    echo "  ✓ Token Planner is in your top bar."
  fi
  echo "    Hover it for details; click it to pin them and to switch trackers on or off."
  [ "$OVERLAY" = 1 ] && echo "  Floating overlay:     $BIN   (show/hide: Ctrl+Alt+U)"
else
  echo "  ✓ Token Planner is running — look at the top-right of your screen."
  echo "    (Hover it, click the + to expand. Toggle with Ctrl/Cmd-Alt-U.)"
  echo
  echo "  Launch again later:   $BIN"
  [ "$OS" = "Linux" ] && echo "  Show / hide:          $BIN --toggle"
fi
cat <<DONE
  CLI readout:          $CLI
  Update / reinstall:   re-run this command.

  Claude needs Claude Code installed and logged in on this machine; Codex and
  Antigravity are picked up when they are installed.
DONE
