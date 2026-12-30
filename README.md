# DryPath

A free, low-latency, hardware-agnostic Windows ASIO driver written in Rust. It talks directly to WASAPI without a PortAudio layer and pairs a minimal in-process COM DLL (`DryPath.dll`) with a standalone out-of-process control panel (`DryPathPanel.exe`).

## Features

- **Direct WASAPI engine:** Low-latency Shared Mode via `IAudioClient3` (with Raw Mode and 1-period pacing) and bit-perfect Exclusive Mode (with aligned buffer probing, optional Exclusive-to-Shared fallback, and idle auto-release).
- **Real-time safe audio path:** Zero-allocation callback path, MMCSS `"Pro Audio"` thread scheduling with critical priority, panic isolation across every COM/ASIO boundary, and hardware-derived latency reporting.
- **Split I/O and desktop loopback:** Separate input and output devices bridged by lock-free `rtrb` ring buffers with adaptive clock-drift compensation (Cubic Hermite resampling), plus WASAPI Loopback capture for recording desktop audio.
- **Device hot-plug recovery:** Watches Windows audio endpoint changes via `IMMNotificationClient` and requests a clean host reset (`kAsioResetRequest`) on disconnect or default-device changes.
- **Out-of-process control panel:** Native `eframe`/`egui` GUI connected over a local-only Named Pipe (`\\.\pipe\drypath`) with per-host auto profiles, live dBFS meters, inline `(?)` help tooltips, clock-drift/latency breakdown diagnostics, an inline latency advisor, and a built-in 440 Hz test tone.

## Download & Install

While an application has initialized DryPath, a system tray icon provides quick access to the control panel. Left-click the icon to open or focus the panel, or use its right-click menu. Closing the panel leaves audio running; the tray icon disappears when the last host releases the driver, including after a host crash. The tray does not run at Windows startup, and the panel can still be opened manually at any time.

1. Download **`DryPath-0.1.0-Setup.exe`** from the [Releases](https://github.com/benfo/drypath/releases) page (or [benfourie.com/drypath](https://benfourie.com/drypath)).
2. Run the installer — it installs `DryPath.dll` and `DryPathPanel.exe` to `C:\Program Files\DryPath\`, registers the 64-bit ASIO driver automatically, and adds **DryPath Control Panel** to the Start Menu.
3. Open your DAW or music app and select **DryPath** as your ASIO device.

> **Windows SmartScreen note:** Because early open-source releases are not yet Authenticode-signed, Windows Defender SmartScreen may display *"Windows protected your PC"* on first run. Click **More info → Run anyway** (you can verify the download against `SHA256SUMS.txt` on the release page, or build from source below).

A **portable ZIP** (`DryPath-0.1.0-windows-x64-portable.zip`) is also included on each release with `register.ps1` and `unregister.ps1` helpers. No separate Visual C++ Redistributable is required.

## Architecture

DryPath separates the real-time audio path (inside the host process) from the configuration UI (out-of-process) so GUI rendering never contends with audio callbacks or host graphics contexts.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/architecture-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/architecture-light.svg">
  <img alt="DryPath Architecture" src="docs/architecture-light.svg" width="100%">
</picture>

## Requirements

- Windows 10 or Windows 11 (64-bit `x86_64`)
- A 64-bit ASIO-compatible host (Ableton Live, FL Studio, Reaper, Cubase, Melodics, standalone synths, etc.)
- Rust 1.85+ (edition 2024) if building from source

## Building from Source

Build both the driver DLL and the control panel, then register the driver:

```powershell
cargo build --release --workspace
.\scripts\register.ps1
```

`register.ps1` prompts for elevation (UAC) and registers `target\release\DryPath.dll` with `regsvr32`. Keep `DryPathPanel.exe` in the same directory as `DryPath.dll` so your host's **Control Panel** button can launch it.

Once registered, select **DryPath** in your audio application's ASIO device list. You can also open the panel directly:

```powershell
.\target\release\DryPathPanel.exe
```

To unregister the driver:

```powershell
.\scripts\unregister.ps1
```

Pass `-Profile debug` to either script when testing debug builds.

## Configuration

Settings are stored per-user at `%APPDATA%\drypath\config.toml` and can be edited through `DryPathPanel.exe` or directly by hand. Per-application overrides live under `[host_profiles."<Executable>.exe"]` and are matched automatically when a host loads the driver:

```toml
mode = "Shared"                  # "Shared" (IAudioClient3) or "Exclusive"
sample_rate = 48000
buffer_frames = 128
sample_type = "Float32"          # "Float32", "Int24", or "Int16"
drift_compensation = true
auto_release_exclusive = true
auto_release_idle_ms = 15000
exclusive_fallback_to_shared = false

[host_profiles."reaper.exe"]
mode = "Exclusive"
input_device_id = "none"
buffer_frames = 64
```

Setting `input_device_id = "loopback:default"` (or selecting a **Desktop Audio (Loopback)** entry in the panel) captures playback audio from Windows instead of a microphone/line input.

## Repository Layout

| Path | Description |
| --- | --- |
| `crates/driver` | `DryPath.dll` (`cdylib`): COM class factory, `IASIO` vtable, WASAPI engine, drift resampler, hot-plug watcher, and Named Pipe IPC server. |
| `crates/panel` | `DryPathPanel.exe` (`bin`): Standalone GUI control panel, meters, diagnostics, latency advisor, and WASAPI test tone. |
| `crates/common` | Shared TOML config schema, IPC protocol/client, COM helpers, and WASAPI endpoint enumeration. |
| `installer/` | Inno Setup 6 Windows installer script (`DryPath.iss`). |
| `scripts/` | Auto-elevating `register.ps1` and `unregister.ps1` helpers. |

See [rust_asio_driver_spec.md](rust_asio_driver_spec.md) for the technical specification, [CHANGELOG.md](CHANGELOG.md) for release history, and [TASKS.md](TASKS.md) for implementation status and roadmap.

## Development

```powershell
# Run unit and integration tests
cargo test --workspace

# Lint with Clippy
cargo clippy --workspace --all-targets -- -D warnings

# Run the control panel directly
cargo run -p drypath-panel
```

## License

Licensed under [GPL-3.0-or-later](LICENSE).

ASIO is a trademark and software of Steinberg Media Technologies GmbH. DryPath is an independent project and is not affiliated with or endorsed by Steinberg.
