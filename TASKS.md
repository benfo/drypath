# Ferric Audio — Tasks & Roadmap

Current implementation status and remaining work for `ferric_audio.dll` and `ferric-panel.exe`.  
See [README.md](README.md) for usage and [rust_asio_driver_spec.md](rust_asio_driver_spec.md) for architecture details.

## Quick Commands

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --workspace
.\scripts\register.ps1
```

---

## Completed

- [x] **COM & ASIO Driver Core (`crates/driver`):** Self-registering COM DLL, panic-guarded x64 `IASIO` vtable, auto-elevating `scripts/register.ps1` & `scripts/unregister.ps1`, validated end-to-end in a 64-bit Windows ASIO host.
- [x] **Direct WASAPI Engine:** `IAudioClient3` low-latency Shared Mode, Exclusive Mode with idle auto-release and opt-in Exclusive-to-Shared fallback, MMCSS `"Pro Audio"` threads, `Float32`/`Int24`/`Int16` conversion, honest latency reporting, and lock-free `rtrb` split-I/O ring buffers.
- [x] **Adaptive Drift Compensation & Hot-Plug Recovery:** PI fill-level controller + 4-point Cubic Hermite resampler (`drift.rs`) and `IMMNotificationClient` watcher with debounced `kAsioResetRequest` recovery (`hotplug.rs`).
- [x] **WASAPI Loopback Input:** `loopback:default` / `loopback:<id>` capture with silent render keepalive, `AUTOCONVERTPCM` rate matching, automatic Shared downgrade on same-device Exclusive conflict, and hot-plug default-render tracking.
- [x] **Per-Host Profiles & IPC:** Overlapped Named Pipe IPC (`\\.\pipe\ferric-audio-driver`), case-insensitive `[host_profiles."<App>.exe"]` overrides in `config.toml`, and Win32 event handoff for clean test-tone release.
- [x] **Standalone Control Panel (`crates/panel`):** `eframe`/`egui 0.38` UI with OS-following Light/Dark theme, inline `(?)` hover help, **Audio** tab (status/meters, profile switching, Audio Mode, device & ms-annotated buffer controls, inline Latency Advisor, collapsible **Advanced Settings**) and **Diagnostics** tab (latency breakdown bar, clock drift ppm & input buffer health gauges, resettable dropouts counter, 440 Hz direct-WASAPI Test Tone, Windows Sound links).

---

## Remaining Roadmap (P3)

- [ ] **Windows Installer:** Inno Setup or WiX package bundling `ferric_audio.dll`, `ferric-panel.exe`, and `regsvr32` COM/ASIO registration with clean uninstall.
- [ ] **System Tray Companion:** Lightweight tray icon (`tray-icon`) showing Shared/Exclusive/Standby state with 1-click mode toggle and force-release.
- [ ] **Optional TUI Mode:** Optional `--tui` flag (`ratatui`) sharing `crates/common`.
