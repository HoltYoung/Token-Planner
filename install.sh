#!/usr/bin/env bash
# Token Planner one-line installer for macOS / Linux.
#   curl -fsSL https://raw.githubusercontent.com/HoltYoung/Token-Planner/master/install.sh | bash
#
# Builds from source (no Gatekeeper quarantine), installs to ~/.token-planner,
# launches it, and on macOS sets it to start automatically at login.
set -euo pipefail

REPO="https://github.com/HoltYoung/Token-Planner"
DIR="$HOME/.token-planner"
OS="$(uname -s)"
say() { printf "\033[36m==>\033[0m %s\n" "$1"; }

# --- macOS: need Xcode command line tools (compiler/linker) ---
if [ "$OS" = "Darwin" ]; then
  if ! xcode-select -p >/dev/null 2>&1; then
    say "Installing Xcode Command Line Tools — click 'Install' in the popup, then re-run this command."
    xcode-select --install || true
    exit 1
  fi
fi

# --- Rust toolchain ---
if ! command -v cargo >/dev/null 2>&1; then
  say "Installing Rust (rustup)…"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
fi
# shellcheck disable=SC1091
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
export PATH="$HOME/.cargo/bin:$PATH"

# --- Linux: WebKitGTK + build deps (Debian/Ubuntu) ---
if [ "$OS" = "Linux" ] && command -v apt-get >/dev/null 2>&1; then
  say "Installing Linux build dependencies (sudo)…"
  sudo apt-get update -y
  sudo apt-get install -y libwebkit2gtk-4.1-dev build-essential curl wget file \
    libxdo-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev || true
fi

# --- Source ---
if [ -d "$DIR/.git" ]; then
  say "Updating source in ${DIR}…"
  git -C "$DIR" pull --ff-only
else
  say "Cloning into ${DIR}…"
  git clone --depth 1 "$REPO" "$DIR"
fi
cd "$DIR"

say "Building (first build takes a few minutes)…"
cargo build --release --manifest-path src-tauri/Cargo.toml
cargo build --release --bin tokplan

if [ "$OS" = "Darwin" ]; then BIN="$DIR/src-tauri/target/release/app"; else BIN="$DIR/src-tauri/target/release/app"; fi
chmod +x "$BIN" "$DIR/target/release/tokplan" 2>/dev/null || true

# --- Auto-start on macOS via LaunchAgent ---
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

say "Launching Token Planner…"
"$BIN" >/dev/null 2>&1 &

cat <<DONE

  ✓ Token Planner is running — look at the top-right of your screen.
    (Hover it, click the ▾ to expand. Toggle with Ctrl/Cmd-Alt-U.)

  Launch again later:   $BIN
  CLI readout:          $DIR/target/release/tokplan
  Update / reinstall:   re-run this command.

  Requires Claude Code to be installed and logged in on this machine.
DONE
