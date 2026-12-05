# AdMute (Windows / Rust)

A lightweight Windows system-tray utility written in Rust that **mutes** ads per-application using Windows audio APIs (WASAPI) instead of blocking network requests or requiring a browser extension.

## How It Works

### 1. Spotify Ad Detection (Reliable)
- Polls Windows **SMTC** (`GlobalSystemMediaTransportControlsSessionManager`) and Spotify window titles (`Spotify.exe`).
- When Spotify plays an ad (`"Advertisement"`, or `"Spotify"` / `"Spotify Free"` while audio is actively outputting), AdMute mutes **only `Spotify.exe`** via `ISimpleAudioVolume`.
- As soon as playback returns to a real track, AdMute unmutes `Spotify.exe`.

### 2. YouTube Browser Ad Detection — **Experimental / Unstable (UI Automation)**
> **Note:** Detecting YouTube ads in a browser *without* a browser extension is inherently fragile and marked experimental.
>
> Because browsers do not expose YouTube ad state in window titles or SMTC media metadata, AdMute uses **Windows UI Automation (UIA)** to inspect visible browser windows (`chrome.exe`, `msedge.exe`, `brave.exe`, `firefox.exe`, `opera.exe`, `vivaldi.exe`, `zen.exe`) whose title contains `"- YouTube"`.
>
> **Known limitations:**
> - **Does not work if the browser window is minimized** or if the YouTube tab is not the active tab in that window.
> - **Depends on YouTube UI & language** (looks for `"Skip"`, `"Skip Ad"`, `"Skip Ads"`, `"Sponsored"`, etc.).
> - **Short delay:** UIA polling runs only when a visible YouTube window exists, so you may hear ~0.5–1s of an ad before it mutes.
> - For 100% reliable YouTube ad handling, a browser extension (like uBlock / SponsorBlock) is always superior.

### 3. Safety & Resource Usage
- **Per-app muting only:** Other apps (Discord, games, calls) are never muted.
- **Respects manual mutes:** AdMute only unmutes processes that AdMute itself muted.
- **Clean exit:** Unmutes any AdMute-muted apps automatically when you exit.
- **Minimal footprint:** Pure Win32 + COM + WinRT (`windows` crate), no Chromium/Electron/WebView runtime.

## Usage

```powershell
# Run in system tray mode (no console window)
cargo run --release

# Run with live terminal logs (great for debugging detection)
cargo run -- --console
```

### CLI Flags
- `--console`: Attach to parent terminal and print live state/ad-detection logs.
- `--diag`: Print active WASAPI audio sessions, SMTC metadata, and visible Spotify windows, then exit.
- `--update`: Check GitHub Releases immediately, download & swap `admute.exe` if a newer version exists, and restart.
- `--no-youtube`: Start with experimental YouTube UIA detection disabled.
- `--no-spotify`: Start with Spotify detection disabled.

## Auto-Updates & On-Request GitHub Releases
- **In-App Auto-Updater (`src/updater.rs`):** Checks `https://api.github.com/repos/<owner>/admute/releases/latest` via native Windows WinHTTP 5 seconds after startup, every 6 hours, or when you click **Check for Updates** in the tray menu. If a newer tag has an `admute.exe` asset, it downloads it, swaps the running binary, unmutes any muted apps, and restarts into the new version.
- **On-Request Releases (`.github/workflows/release.yml`):** Triggered manually via GitHub Actions (**Actions → Release AdMute → Run workflow**), optionally entering a version like `0.1.1`. It runs `cargo test`, builds `admute.exe` on `windows-latest`, and publishes a GitHub Release with `admute.exe` attached.

## Cross-Platform Roadmap Notes
- **Windows (implemented):** WASAPI (`ISimpleAudioVolume`) + SMTC + UI Automation.
- **Linux (future):** PipeWire/PulseAudio per-sink-input mute + MPRIS D-Bus (Spotify) + AT-SPI / PipeWire audio routing (YouTube).
- **macOS (future):** Core Audio Process Taps (macOS 14.2+) + AppleScript/`AXUIElement`.
