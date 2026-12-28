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
- [x] **P1 — Low-Latency Play & Uncluttered UX**
  - **Progressive-Disclosure Panel UX (`crates/panel/src/main.rs`, `theme.rs`):** Main view shows only Mode, Output, Input, and Buffer Size; hides `In` latency, `Round-Trip`, `In` meter, and `Drift Compensation` when Input is disabled; gates `Exclusive Fallback` / `Exclusive Auto-Release` to Exclusive mode; and tucks sample rate/format, exclusive tuning, profile creation, and Windows Sound links into a collapsed `Advanced` section.
  - **Smart Exclusive Fallback & Latency Advisor (`crates/driver/src/wasapi.rs`, `engine.rs`, `crates/panel/src/advisor.rs`):** Added opt-in `exclusive_fallback_to_shared` graceful fallback on `AUDCLNT_E_DEVICE_IN_USE` / `AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED` with live fallback status reporting, plus plain-English inline guidance and quick links to Windows Sound Settings (`ms-settings:sound` / `mmsys.cpl`) shown only when Shared periods are capped/suboptimal or fallback triggered.
  - **Per-Host Auto Profiles (`crates/common/src/config.rs`, `crates/driver/src/driver.rs`, `crates/panel/src/main.rs`):** Added case-insensitive `[host_profiles."<App>.exe"]` overrides in `config.toml` automatically resolved by `active_host`, with progressive-disclosure profile switching and management in `ferric-panel.exe`.
- [x] **P2 — DAW & Creator Features (Progressive / Opt-In)**
  - **WASAPI Loopback Input (`crates/common/src/config.rs`, `crates/driver/src/wasapi.rs`, `engine.rs`, `hotplug.rs`, `crates/panel/src/main.rs`, `advisor.rs`):** Encoded loopback selection in `input_device_id` (`loopback:default` / `loopback:<id>`), added Shared-mode `AUDCLNT_STREAMFLAGS_LOOPBACK` capture with silent render keepalive and `AUTOCONVERTPCM` hybrid rate matching, auto-Shared downgrade on same-device Exclusive conflict (`LoopbackRequiresShared`), hot-plug default-render tracking, grouped *Desktop Audio (Loopback)* Input dropdown entries, and contextual feedback/Shared-mode hints.
  - **Pro Telemetry & Built-In Test Tone (`crates/common/src/ipc.rs`, `crates/driver/src/engine.rs`, `driver.rs`, `ipc_server.rs`, `crates/panel/src/meters.rs`, `test_tone.rs`, `main.rs`):** Exposed live clock drift (ppm), capture ring fill/target gauge, stacked latency breakdown bar (`Engine` + `Buffer` + `Drift Ring`), driver-side `IpcRequest::ResetXruns` (in `Advanced` + inline when `xruns > 0`), and a direct WASAPI click-free 440 Hz (-18 dBFS) `Both / L / R` in-panel Test Tone that auto-disables while an ASIO host is streaming.

---

## Next Up (Prioritized Roadmap)

Design principle: cater cleanly to **both** low-latency playback / MIDI-in hosts (e.g., Melodics, standalone synths) and full DAW recording / loopback workflows via **progressive disclosure**—zero extra clutter when features aren't in use.

### P3 — Convenience, Distribution & Optional Extras
- [ ] **System Tray Companion:** Lightweight system tray icon (`tray-icon`) showing Shared/Exclusive/Standby state with 1-click mode toggle and force-release.
- [ ] **Windows Installer:** Add Inno Setup or WiX script bundling `ferric_audio.dll`, `ferric-panel.exe`, and `regsvr32` COM/ASIO registration (plus clean uninstall). *(Can be pulled forward anytime you want a distributable build.)*
- [ ] **Optional TUI & Styling Follow-ups:** Optional `--tui` mode (`ratatui`) sharing `crates/common`; re-evaluate `egui_styled` if/when it adds `egui 0.38` support (currently pinned to `egui 0.37`).
