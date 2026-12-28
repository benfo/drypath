# Ferric Audio — Tasks & Handoff

Tracks current progress and next steps for `rasio` (`ferric_audio.dll` + `ferric-panel.exe`).
See [rust_asio_driver_spec.md](rust_asio_driver_spec.md) for the full architecture and specification.

## Quick Commands

```powershell
# Run all unit/integration tests across common, driver, and panel
cargo test --workspace

# Launch the standalone control panel
cargo run -p ferric-panel

# Build release DLL + panel and register COM/ASIO driver (auto-elevates UAC)
cargo build --release --workspace
.\scripts\register.ps1
```

---

## Completed

- [x] **Milestone 1 — Workspace & COM/ASIO Skeleton**
  - `crates/common`: TOML config (`%APPDATA%\ferric-audio\config.toml`), constants, IPC framing, shared WASAPI endpoint enumeration.
  - `crates/driver`: COM class factory, x64 `IASIO` ABI/vtable with panic guards, `scripts/register.ps1` & `scripts/unregister.ps1` (auto-elevating).
- [x] **Milestone 2 — Direct WASAPI Audio Engine**
  - `IAudioClient3` low-latency Shared Mode & Exclusive Mode playback/capture.
  - MMCSS `"Pro Audio"` thread priority, format conversion (`Float32` / `Int24` / `Int16`), honest latency calculation, lock-free `rtrb` split-I/O ring buffer, xrun counters, and Exclusive idle auto-release.
- [x] **Milestone 3 — Named Pipe IPC & Control Panel UI**
  - Overlapped Named Pipe IPC server (`\\.\pipe\ferric-audio-driver`) + `controlPanel()` launcher/window focus.
  - Standalone `eframe`/`egui 0.38` panel (`ferric-panel.exe`) with background IPC worker, live telemetry & ballistic dBFS peak meters, and configuration controls.
  - Panel styling refresh (`crates/panel/src/theme.rs`): flat, neutral Light & Dark desktop palettes following Windows system theme automatically, scrollable body, segmented mode toggle, and pinned footer keeping Save/Reset always visible.
- [x] **End-to-end Melodics Validation (64-bit Windows)**
  - Verified COM discovery, WASAPI Shared/Exclusive playback, control panel IPC, and telemetry in Melodics.
- [x] **Adaptive Drift Compensation (`crates/driver/src/drift.rs`)**
  - Critically damped PI fill-level controller + 4-point Cubic Hermite (Catmull-Rom) zero-alloc resampler wired to `config.drift_compensation`, with honest latency reporting and unit-tested ±1000 ppm drift convergence.
- [x] **Device Hot-Plugging (`crates/driver/src/hotplug.rs`)**
  - `IMMNotificationClient` COM watcher + debounced background `kAsioResetRequest` dispatcher + `AUDCLNT_E_DEVICE_INVALIDATED` / `AUDCLNT_E_SERVICE_NOT_RUNNING` recovery in render and capture threads.
- [x] **Codebase Maintainability & Quality Pass**
  - Consolidated Windows COM/MMDevice RAII helpers into `crates/common/src/win_com.rs`, replaced anonymous tuples with `InitializedClient`, decomposed `RenderContext` in `engine.rs` and panel UI sections in `panel/src/main.rs`, and achieved zero warnings under `cargo clippy --workspace --all-targets -- -D warnings`.

---

## Next Up

### Milestone 4 — Packaging & Distribution
- [ ] **Windows Installer:** Add Inno Setup or WiX script bundling `ferric_audio.dll`, `ferric-panel.exe`, and `regsvr32` COM/ASIO registration (plus clean uninstall).

### Milestone 5 — Standout Features (Beyond ASIO4ALL / FlexASIO)
- [ ] **WASAPI Loopback Input (`AUDCLNT_STREAMFLAGS_LOOPBACK`):** Expose playback endpoints as selectable loopback ASIO inputs so DAWs can record desktop/browser audio natively with zero virtual audio cables.
- [ ] **Per-Host Auto Profiles:** Support optional per-executable config overrides in `config.toml` (keyed by `active_host`, e.g., `Melodics.exe` vs DAWs) so Ferric switches modes/buffers automatically per app.
- [ ] **Smart Exclusive Fallback & Latency Advisor:** Add opt-in Exclusive → Shared graceful fallback on `AUDCLNT_E_DEVICE_IN_USE` / `AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED`, plus plain-English panel diagnostics and a quick link to Windows Sound Settings when Shared periods are capped.
- [ ] **Pro Telemetry & Built-In Test Tools:** Surface live clock drift (ppm), capture ring fill gauge, latency breakdown bar (engine + buffer + drift ring), resettable xrun counter, and an in-panel test tone to verify routing before launching a DAW.
- [ ] **System Tray Companion & Optional TUI:**
  - Lightweight system tray icon (`tray-icon`) showing Shared/Exclusive/Standby state with 1-click mode toggle and force-release.
  - Optional `--tui` mode (`ratatui`) sharing `crates/common`.
  - Re-evaluate `egui_styled` if/when it adds `egui 0.38` support (currently pinned to `egui 0.37`).
