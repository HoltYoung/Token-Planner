<h1 align="center">Token Planner</h1>

<p align="center">
  <b>The ultimate observability overlay for Claude, Codex and Antigravity plan usage.</b><br/>
  Always-on — a top-bar indicator on GNOME, a translucent overlay elsewhere — and accurate to the digit — know whether you're <i>on schedule</i> before a surge blindsides you.
</p>

<p align="center">
  <img alt="Platform" src="https://img.shields.io/badge/platform-macOS%20%7C%20Windows%20%7C%20Linux-555" />
  <img alt="Built with Rust" src="https://img.shields.io/badge/engine-Rust-CE412B?logo=rust" />
  <img alt="Built with Tauri" src="https://img.shields.io/badge/overlay-Tauri%20v2-24C8DB?logo=tauri" />
  <img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-green" />
</p>

---

## Why

Claude's Pro/Max plans meter you against a **weekly limit** (plus a rolling 5‑hour window). Codex exposes similar account rate-limit buckets through its local app-server API. The built‑in usage pages tell you a number — but not whether you're *pacing* to run out early or leaving tokens unspent. Token Planner answers the real question:

> **At my current burn, do I need to ease off, or can I push harder?**

It reads the **exact account‑wide number Anthropic reports** (the same figure shown at `claude.ai/settings/usage` and by Claude Code's `/usage`), the **Codex account rate-limit buckets** returned by `codex app-server`, and the **per-model quota a running Antigravity reports**, then layers pacing, projection, and burn‑rate on top — in a glanceable widget that floats over your editor (or sits in your GNOME top bar) and gets out of the way when you're not looking at it.

<!-- Add screenshots to docs/ and uncomment:
<p align="center">
  <img src="docs/collapsed.png" width="240" alt="Collapsed"/>
  <img src="docs/expanded.png" width="360" alt="Expanded"/>
</p>
-->

## Features

- **Exact, account‑wide number.** Mirrors Anthropic's own server‑side aggregate across every surface (this machine, other machines, web) — not a local estimate.
- **Codex plan visibility.** Shows Codex weekly and 5-hour usage percent, reset timers, plan type, credits, and reset-credit count from the local Codex app-server account API.
- **Antigravity quotas.** Shows how much of each model family's quota is used in Google's Antigravity and when it resets, read from the Antigravity app running on the same machine (GNOME indicator and CLI).
- **GNOME top-bar indicator.** On Fedora/Ubuntu GNOME the numbers live in the top bar: a small ring gauge and percentage per tracker. Hover for a detail card, click to pin it, and flip each tracker on or off with a switch.
- **Pace engine.** For each limit it shows the *on‑pace target* (where a steady spender would be), your over/under delta, and a projected‑exhaustion time (*"on track to hit 100% by Thu 4pm"*).
- **Live stock-style chart.** Tick-by-tick weekly **and** 5-hour utilization on a zoomable timeline (`1H / 6H / 1D / 1W`), auto-scaled like a stock price, with a hover crosshair, gaps where you were away, and the ideal pace line in the weekly view.
- **Weekly burn tracker.** How much of your weekly budget you've burned in the last **15 min / 30 min / 1 hour** (persisted across restarts).
- **All the buckets.** Weekly (all models), the 5‑hour session window, and the Sonnet / Opus weekly caps when present.
- **Built to disappear.** Translucent, frameless, always‑on‑top; **hover‑aware click‑through** on Windows (ghosts out so your clicks pass through to your editor, solidifies the instant you reach for it); drag anywhere; `Ctrl+Alt+U` to summon/hide; collapse to a tiny watch‑face.
- **Featherweight.** A single Rust/Tauri binary, ~35 MB RAM idle — not a 100 MB+ Electron app.
- **Private by design.** 100% local. The only outside network call is to Anthropic's own API, authenticated with the token already on your machine; Codex and Antigravity are read from their own apps on this machine. Nothing is sent anywhere else.

## Install

> **Requires [Claude Code](https://claude.ai/code) installed and logged in** for the Claude panel. The Codex panel requires `codex` installed and logged in on the same machine. The Antigravity tracker needs the Antigravity app to be running. Token Planner reads your local credentials only through each tool's own local usage API path. Nothing else leaves your computer.

### macOS / Linux — one command
Builds from source and starts it. Nothing to download, no Gatekeeper prompt. Linux build packages are installed for **Fedora** (`dnf`) and **Debian/Ubuntu** (`apt`):

```sh
curl -fsSL https://raw.githubusercontent.com/HoltYoung/Token-Planner/master/install.sh | bash
```

It installs Rust for you (and, on macOS, the Xcode Command Line Tools if missing; on Linux, the build packages, asking for `sudo` only if some are missing). The first build takes a few minutes. What you get depends on the desktop:

| Where | What is installed |
|---|---|
| macOS | The floating overlay, started at login |
| Linux with GNOME (Fedora Workstation, Ubuntu) | The **top-bar indicator** — see below |
| Other Linux desktops | The floating overlay, an app-menu entry, started at login |

### Fedora / GNOME: the top-bar indicator
On GNOME, Token Planner is a GNOME Shell extension rather than a window. It shows one ring gauge and percentage per tracker, in this order: **Claude** (orange ring, weekly limit used), **Codex** (green ring, weekly limit used), **Antigravity** (blue ring, quota used on its most-used model). A number turns amber or red when it needs attention.

| Action | How |
|---|---|
| See details | Hover the indicator: pace, on-pace target, projection, reset times, the other limits, burn rate and a 24-hour trend |
| Keep details open | Click the indicator |
| Turn a tracker on or off | Click the indicator, then use the **Track Claude / Codex / Antigravity** switches. A tracker that is off is not polled at all |
| Refresh now | Click the indicator → **Refresh now** (it refreshes by itself every minute) |

GNOME only loads a newly added extension at login, so after the **first** install, log out and back in once. Updates (re-running the installer) apply immediately. It supports GNOME 46 and later and was tested on Fedora 45 with GNOME 51.

The installer also links the CLI to `~/.local/bin/tokplan`. To get the floating overlay as well, run the installer with `TOKPLAN_OVERLAY=1`:

```sh
curl -fsSL https://raw.githubusercontent.com/HoltYoung/Token-Planner/master/install.sh | TOKPLAN_OVERLAY=1 bash
```

To uninstall: `gnome-extensions uninstall token-planner@holtyoung.github.io`, then delete `~/.token-planner` and `~/.local/bin/tokplan`.

### The overlay on Linux
Wayland does not let an ordinary window keep itself on top, pick its own position, or grab a global hotkey, so on a Wayland session the overlay runs through **XWayland**, where that works (set `TOKPLAN_NATIVE_WAYLAND=1` to opt out). On GNOME the installer binds **`Ctrl+Alt+U`** as a regular GNOME keyboard shortcut; it works by running the app a second time with a flag, which signals the copy already running. Bind these to a key on other desktops:

```sh
~/.token-planner/src-tauri/target/release/app --toggle   # show/hide
~/.token-planner/src-tauri/target/release/app --show
~/.token-planner/src-tauri/target/release/app --hide
```

The Linux overlay is less polished than the GNOME indicator: it has had little testing on multi-monitor Wayland setups, where it may not open on the primary screen, and it shows Claude and Codex only.

### Windows
Download **`Token Planner_*_x64-setup.exe`** from the [Releases](../../releases) page and run it. (WebView2 is preinstalled on Windows 11.)

### …or just ask Claude Code
Not comfortable with a terminal? Paste this into Claude Code and let it handle everything:

> **Set up and run this for me:** https://github.com/HoltYoung/Token-Planner

### Prebuilt downloads
Every [release](../../releases) also ships a macOS `.dmg` (Apple Silicon + Intel) and the Windows installer. The macOS app is **unsigned**, so on first launch right‑click it → **Open** (or `xattr -dr com.apple.quarantine "/Applications/Token Planner.app"`). The one‑command install above avoids this entirely.

### Build manually
Prerequisites: [Rust](https://rustup.rs); macOS needs Xcode CLT; Windows needs WebView2 (preinstalled on Win 11). On Linux the CLI needs only a C toolchain; the overlay also needs WebKitGTK 4.1:

```sh
# Fedora
sudo dnf install gcc gcc-c++ make pkgconf-pkg-config webkit2gtk4.1-devel openssl-devel libappindicator-gtk3-devel librsvg2-devel libxdo-devel
# Debian / Ubuntu
sudo apt-get install build-essential libwebkit2gtk-4.1-dev libxdo-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev
```


```sh
cargo build --release --manifest-path src-tauri/Cargo.toml   # overlay
cargo build --release --bin tokplan                          # CLI

# GNOME indicator: copy the extension, then log out and in, then enable it
cp -r gnome-extension/token-planner@holtyoung.github.io ~/.local/share/gnome-shell/extensions/
gnome-extensions enable token-planner@holtyoung.github.io
```

The indicator looks for `tokplan` in `~/.token-planner/target/release/`, `~/.local/bin/`, `~/.cargo/bin/` and on `PATH`.

## Usage

### Overlay
| Action | How |
|---|---|
| Move it | Click‑and‑hold anywhere, drag |
| Expand / collapse | Click the `+` / `-` |
| Hide / show | `Ctrl+Alt+U` (on Linux also `app --toggle`) |
| Interact | Just point at it — on Windows it solidifies on hover and ghosts when you leave; on macOS/Linux it is always interactive |

### CLI
```sh
tokplan                 # one-shot readout
tokplan --watch         # live terminal dashboard (default 120s poll)
tokplan --watch -i 180  # custom poll interval (min 30s)
tokplan --json          # raw usage JSON
tokplan --status        # Claude + Codex + Antigravity with pacing, as one JSON document
tokplan --status --only claude,codex   # just these trackers
```

## How it works

```
Claude Code credential (file on Win/Linux · Keychain on macOS) ─┐
                                                                ▼
                         GET https://api.anthropic.com/api/oauth/usage
                                                                │  (authoritative %)
                          ┌─────────────────────────────────────┘
                          ▼
   token_planner (Rust engine): parse buckets → pace math → burn history
                          │
              ┌───────────┼───────────────────────┐
              ▼           ▼                       ▼
         tokplan (CLI)   Tauri overlay     GNOME top-bar indicator
                         (watch-face)      (runs `tokplan --status`)
```

The endpoint returns a pre‑weighted `utilization` percentage per bucket — Anthropic does all the model/cache weighting server‑side, so the displayed number is authoritative and we never re‑derive it from local logs. The engine adds a rolling history of samples to compute burn‑rate and the trend, polls conservatively with exponential back‑off, and fails soft to the last good value (shown with a "stale" badge) if a fetch fails.

For Codex, the overlay starts a hidden `codex app-server` process over stdio and calls `account/rateLimits/read` once per poll. Codex returns plan buckets with `usedPercent`, `windowDurationMins`, `resetsAt`, plan type, credit balance, and reset-credit count. Token Planner maps the 300-minute bucket to the 5-hour display and the 10,080-minute bucket to the weekly display. If Codex is unavailable, only the Codex panel goes stale; Claude keeps updating.

For Antigravity, the engine reads the discovery file the running app writes for its own windows (`~/.gemini/antigravity/daemon/hub_<port>.json`: a loopback port and a per-launch token) and asks that local server for the user status, which lists the fraction of quota remaining and the reset time for each model. Thinking levels of the same model are grouped into one line; the headline is the most-used model family. Antigravity does not report a window length, so there is no pace for it — the colour follows how much is used. If Antigravity is not running, the last reading is shown, dimmed. The Codex binary is found on `PATH`, in the usual per-user install locations, or inside the ChatGPT desktop package (`/usr/lib/chatgpt/resources/codex`); set `CODEX_BIN` to override.

The GNOME indicator does no fetching of its own: once a minute it runs `tokplan --status --only <trackers that are on>` and draws the JSON it gets back. Your on/off choices are stored in `~/.config/token-planner/indicator.json`.

> **Note / fair use.** This reuses your *own* Claude credential to read your *own* usage, read‑only, at a polite cadence. The usage endpoint is undocumented and Anthropic's consumer terms scope plan tokens to Claude Code / claude.ai, so treat this as a personal, local tool. Endpoint, headers, and User‑Agent are config‑driven (`ANTHROPIC_BASE_URL`, `TOKPLAN_USER_AGENT`) so it can be pointed elsewhere or disabled.

## Architecture

| Path | What |
|---|---|
| `src/lib.rs` | `token_planner` engine — credentials, fetch, tolerant parsing, pace math (UI‑free) |
| `src/codex.rs` | Codex app-server client |
| `src/antigravity.rs` | Antigravity local quota reader |
| `src/status.rs` | Combined status for indicators (`tokplan --status`): all trackers, history, burn rate, last-good fallback |
| `src/main.rs` | `tokplan` CLI — terminal renderer + watch loop |
| `src-tauri/` | Tauri v2 overlay — polls the engine, renders the watch‑face |
| `ui/` | Static frontend (no bundler) — canvas trend chart + donut |
| `gnome-extension/` | GNOME Shell extension — the top-bar indicator |

## Roadmap

- Prebuilt Linux packages (`.rpm` / `.deb`) — Linux currently installs from source
- Antigravity in the overlay (today it is in the GNOME indicator and CLI)
- Hover‑aware click‑through on macOS / Linux
- System‑tray mode + threshold notifications
- Sub‑poll interpolation for a smoother live feel
- Per‑project/model attribution ("where did my week go") from local Claude Code logs

## License

MIT — see [LICENSE](LICENSE).
