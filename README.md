# Ferric Audio

A low-latency, hardware-agnostic Windows ASIO driver written in Rust. It talks directly to WASAPI without a PortAudio layer and pairs a minimal in-process COM DLL (`ferric_audio.dll`) with a standalone out-of-process control panel (`ferric-panel.exe`).

## Features

- **Direct WASAPI engine:** Low-latency Shared Mode via `IAudioClient3` and bit-perfect Exclusive Mode, with optional Exclusive-to-Shared fallback and idle auto-release.
- **Real-time safe audio path:** Zero-allocation callback path, MMCSS `"Pro Audio"` thread priority, panic isolation across every COM/ASIO boundary, and hardware-derived latency reporting.
- **Split I/O and desktop loopback:** Separate input and output devices bridged by lock-free `rtrb` ring buffers with adaptive clock-drift compensation (Cubic Hermite resampling), plus WASAPI Loopback capture for recording desktop audio.
- **Device hot-plug recovery:** Watches Windows audio endpoint changes via `IMMNotificationClient` and requests a clean host reset (`kAsioResetRequest`) on disconnect or default-device changes.
- **Out-of-process control panel:** Native `eframe`/`egui` GUI connected over a Named Pipe (`\\.\pipe\ferric-audio-driver`) with per-host auto profiles, live dBFS meters, inline `(?)` help tooltips, clock-drift/latency breakdown diagnostics, an inline latency advisor, and a built-in 440 Hz test tone.

## Architecture

Ferric Audio separates the real-time audio path (inside the host process) from the configuration UI (out-of-process) so GUI rendering never contends with audio callbacks or host graphics contexts.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/architecture-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/architecture-light.svg">
  <img alt="Ferric Audio Architecture" src="docs/architecture-light.svg" width="100%">
</picture>

## Requirements

- Windows 10 or Windows 11 (64-bit `x86_64`)
- A 64-bit ASIO-compatible host (Ableton Live, FL Studio, Reaper, Cubase, standalone synths, etc.)
- Rust 1.85+ (edition 2024) to build from source

## Quick Start

Build both the driver DLL and the control panel, then register the driver:

```powershell
cargo build --release --workspace
.\scripts\register.ps1
```

`register.ps1` prompts for elevation (UAC) and registers `target\release\ferric_audio.dll` with `regsvr32`. Keep `ferric-panel.exe` in the same directory as `ferric_audio.dll` so your host's **Control Panel** button can launch it.

Once registered, select **Ferric Audio** in your audio application's ASIO device list. You can also open the panel directly:

```powershell
.\target\release\ferric-panel.exe
```

To unregister the driver:

```powershell
.\scripts\unregister.ps1
```

Pass `-Profile debug` to either script when testing debug builds.

## Configuration

Settings are stored per-user at `%APPDATA%\ferric-audio\config.toml` and can be edited through `ferric-panel.exe` or directly by hand. Per-application overrides live under `[host_profiles."<Executable>.exe"]` and are matched automatically when a host loads the driver:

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
| `crates/driver` | `ferric_audio.dll` (`cdylib`): COM class factory, `IASIO` vtable, WASAPI engine, drift resampler, hot-plug watcher, and Named Pipe IPC server. |
| `crates/panel` | `ferric-panel.exe` (`bin`): Standalone GUI control panel, meters, diagnostics, latency advisor, and WASAPI test tone. |
| `crates/common` | Shared TOML config schema, IPC protocol/client, COM helpers, and WASAPI endpoint enumeration. |
| `scripts/` | Auto-elevating `register.ps1` and `unregister.ps1` helpers. |

See [rust_asio_driver_spec.md](rust_asio_driver_spec.md) for the technical specification and [TASKS.md](TASKS.md) for implementation status and roadmap.

## Development

```powershell
# Run unit and integration tests
cargo test --workspace

# Lint with Clippy
cargo clippy --workspace --all-targets -- -D warnings

# Run the control panel directly
cargo run -p ferric-panel
```

## License

Licensed under [GPL-3.0-or-later](Cargo.toml).

ASIO is a trademark and software of Steinberg Media Technologies GmbH. Ferric Audio is an independent project and is not affiliated with or endorsed by Steinberg.
