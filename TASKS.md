# DryPath — Tasks & Roadmap

Current implementation status and remaining work for `DryPath.dll` and `DryPathPanel.exe`.  
See [README.md](README.md) for usage and [rust_asio_driver_spec.md](rust_asio_driver_spec.md) for architecture details.

## Quick Commands

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --workspace
.\scripts\register.ps1
```

---

## Completed (`v0.1.0`)

- [x] **COM & ASIO Driver Core (`crates/driver`):** Self-registering 64-bit COM DLL (`DryPath.dll`), panic-guarded x64 `IASIO` vtable, auto-elevating `scripts/register.ps1` & `scripts/unregister.ps1`, validated end-to-end in 64-bit Windows ASIO hosts.
- [x] **Direct WASAPI Engine:** `IAudioClient3` low-latency Shared Mode with Raw Mode (`AUDCLNT_STREAMOPTIONS_RAW`) and 1-period pacing; Exclusive Mode with aligned buffer probing, idle auto-release, and opt-in Exclusive-to-Shared fallback; MMCSS `"Pro Audio"` threads with `AVRT_PRIORITY_CRITICAL`; `Float32`/`Int24`/`Int16` conversion; honest latency reporting; and lock-free `rtrb` split-I/O ring buffers.
- [x] **Adaptive Drift Compensation & Hot-Plug Recovery:** PI fill-level controller + 4-point Cubic Hermite resampler (`drift.rs`) and `IMMNotificationClient` watcher with debounced `kAsioResetRequest` recovery (`hotplug.rs`).
- [x] **WASAPI Loopback Input:** `loopback:default` / `loopback:<id>` capture with silent render keepalive, `AUTOCONVERTPCM` rate matching, automatic Shared downgrade on same-device Exclusive conflict, and hot-plug default-render tracking.
- [x] **Per-Host Profiles & IPC:** Local-only overlapped Named Pipe IPC (`\\.\pipe\drypath` with `PIPE_REJECT_REMOTE_CLIENTS`), case-insensitive `[host_profiles."<App>.exe"]` overrides in `config.toml`, and Win32 event handoff for clean test-tone release.
- [x] **Standalone Control Panel (`crates/panel`):** `eframe`/`egui 0.38` UI (`DryPathPanel.exe`) with single-instance window focus, OS-following Light/Dark theme, inline `(?)` hover help, **Audio** tab (status/meters, profile switching, Audio Mode, device & ms-annotated buffer controls, inline Latency Advisor, collapsible **Advanced Settings**) and **Diagnostics** tab (latency breakdown bar, clock drift ppm & input buffer health gauges, resettable dropouts counter, 440 Hz direct-WASAPI Test Tone, Windows Sound links, version display).
- [x] **Windows Packaging & Release Automation:** Inno Setup 6 installer (`installer/DryPath.iss`), static MSVC CRT linkage (`.cargo/config.toml`), embedded Win32 `VS_VERSION_INFO` resources on `DryPath.dll` and `DryPathPanel.exe`, full GPL-3.0 `LICENSE`, `CHANGELOG.md`, and GitHub Actions CI + tag-triggered Release workflows.

---

## First Release Checks

- [ ] **DAW lifecycle:** While audio is playing, open the control panel and apply unchanged settings. Verify playback continues. Change the sample rate, recreate buffers, and repeat start/stop cycles. Check that audio starts promptly and the DAW stays responsive.
- [ ] **Device recovery:** With a USB interface selected and the panel open, unplug and reconnect it during playback. Test sleep/wake with the DAW open. Verify the host stays responsive and playback either returns or can be restarted cleanly.

## Future Roadmap (`v0.2+`)

- [x] **System Tray Access:** One lightweight native tray companion while drivers are initialized, click-to-open panel access, and cleanup after the last host releases the driver or crashes.
- [ ] **Recovery feedback:** Show why a device reset was requested, whether the panel is waiting for the DAW to restart audio, and when streaming resumes.
- [ ] **Host selection:** Give initialized hosts distinct IPC endpoints and let users select a DAW by name. Show its device and audio mode, and route settings and diagnostics to that host.
- [ ] **Additional Tray Controls:** Shared/Exclusive/Standby status, mode toggle, and force-release.
- [ ] **Optional TUI Mode:** Optional `--tui` flag (`ratatui`) sharing `crates/common`.
- [ ] **Authenticode Code Signing:** Signed installer and driver binaries to eliminate Windows SmartScreen warnings.
