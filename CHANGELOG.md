# Changelog

All notable changes to **DryPath** are documented in this file.

## [Unreleased]

- Add a Copy diagnostics button for sharing saved audio settings and driver status in bug reports.
- Add a lightweight system tray companion while a host has initialized the driver, with click-to-open control panel access, one icon across hosts, and automatic cleanup after the last host releases the driver or crashes.

## [0.1.0] - 2026-12-29

Initial public release of **DryPath** (`DryPath.dll` + `DryPathPanel.exe`).

### Highlights

- **Direct-to-WASAPI ASIO driver (`DryPath.dll`):**
  - 64-bit (`x86_64`) self-registering COM DLL with panic-guarded `IASIO` vtable and zero-allocation real-time audio callback path.
  - Low-latency Shared Mode via `IAudioClient3` with Raw Mode (`AUDCLNT_STREAMOPTIONS_RAW`), 1-period pacing, and Exclusive Mode with aligned buffer probing, idle auto-release, and opt-in Exclusive-to-Shared fallback.
  - MMCSS `"Pro Audio"` real-time threads with `AVRT_PRIORITY_CRITICAL`, supporting `Float32`, `Int24`, and `Int16` formats and hardware-derived latency reporting.
  - Split input/output device bridging over lock-free `rtrb` ring buffers with adaptive PI + Cubic Hermite clock-drift compensation.
  - Desktop audio capture via WASAPI Loopback (`loopback:default` / `loopback:<id>`) with silent render keepalive and automatic Shared Mode fallback on same-device Exclusive conflicts.
  - Device hot-plug watcher (`IMMNotificationClient`) with debounced `kAsioResetRequest` stream recovery.
  - Local-only overlapped Named Pipe IPC (`\\.\pipe\drypath`) and per-host profile overrides in `%APPDATA%\drypath\config.toml`.
- **Standalone Control Panel (`DryPathPanel.exe`):**
  - Out-of-process native `eframe`/`egui` GUI with OS-following Light/Dark theme, single-instance focus, and inline `(?)` help tooltips.
  - **Audio** tab with live dBFS peak meters, per-host profiles, Audio Mode selector, device & ms-annotated buffer controls, inline Latency Advisor, and collapsible Advanced Settings.
  - **Diagnostics** tab with stacked latency breakdown bar, clock-drift ppm & input buffer health gauges, resettable dropouts counter, direct-WASAPI 440 Hz test tone (with clean DAW preemption handoff), and quick links to Windows Sound settings.
- **Packaging & Release:**
  - Windows installer (`DryPath-0.1.0-Setup.exe`) and portable ZIP with static MSVC runtime linkage (no VC++ Redistributable required).
  - Embedded Win32 `VS_VERSION_INFO` resources on both `DryPath.dll` and `DryPathPanel.exe`.
