# DryPath

A free, low-latency, hardware-agnostic Windows ASIO driver written in Rust. It talks directly to WASAPI without a PortAudio layer, pairing an in-process COM DLL (`DryPath.dll`) with a standalone out-of-process control panel (`DryPathPanel.exe`).

## Features

- Direct WASAPI engine with Shared Mode (`IAudioClient3`, Raw Mode, 1-period pacing) and Exclusive Mode (mixer bypass, aligned buffer probing, optional Shared fallback, idle auto-release).
- Pre-allocated real-time audio path with MMCSS `"Pro Audio"` critical-priority scheduling, panic isolation across COM/ASIO boundaries, and hardware-derived latency reporting.
- Split input/output routing over lock-free `rtrb` ring buffers with adaptive clock-drift resampling, plus WASAPI Loopback capture.
- Device hot-plug recovery via `IMMNotificationClient` and debounced `kAsioResetRequest` dispatch.
- Out-of-process `eframe`/`egui` control panel over a local-only Named Pipe (`\\.\pipe\drypath`) with per-host profiles, dBFS meters, latency/drift diagnostics, and a 440 Hz test tone.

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

## Building from source

Build both the driver DLL and the control panel, then register the driver:

```powershell
cargo build --release --workspace
.\scripts\register.ps1
```

`register.ps1` prompts for elevation (UAC) and registers `target\release\DryPath.dll` with `regsvr32`. Keep `DryPathPanel.exe` in the same directory as `DryPath.dll` so your host's "Control Panel" button can launch it.

Once registered, select DryPath in your audio application's ASIO device list. You can also open the panel directly:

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

Setting `input_device_id = "loopback:default"` (or selecting a "Desktop Audio (Loopback)" entry in the panel) captures playback audio from Windows instead of a microphone/line input.

## Repository layout

| Path | Description |
| --- | --- |
| `crates/driver` | `DryPath.dll` (`cdylib`): COM class factory, `IASIO` vtable, WASAPI engine, drift resampler, hot-plug watcher, and Named Pipe IPC server. |
| `crates/panel` | `DryPathPanel.exe` (`bin`): Standalone GUI control panel, meters, diagnostics, latency advisor, and WASAPI test tone. |
| `crates/common` | Shared TOML config schema, IPC protocol/client, COM helpers, and WASAPI endpoint enumeration. |
| `installer/` | Inno Setup 6 Windows installer script (`DryPath.iss`). |
| `scripts/` | Auto-elevating `register.ps1` and `unregister.ps1` helpers. |

See [rust_asio_driver_spec.md](rust_asio_driver_spec.md) for the technical specification and [TASKS.md](TASKS.md) for implementation status and roadmap.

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

ASIO is a trademark of Steinberg Media Technologies GmbH. DryPath is not affiliated with or endorsed by Steinberg.
