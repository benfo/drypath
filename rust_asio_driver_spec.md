# Technical Specification: Modern Windows ASIO Driver in Rust

**Status:** Active Implementation (Decisions Locked)  
**Product Name:** Ferric Audio (`ferric_audio.dll` / `ferric-panel.exe`)  
**COM CLSID:** `{A97689F8-E57F-4313-88F2-257C9E27D8E9}`  
**Target Platform:** Windows 10/11 64-bit (`x86_64` only for v1)  
**Language:** Rust  
**License:** GPLv3 (aligns with Steinberg's October 2025 ASIO SDK open-source license option; note Steinberg trademark rules separately)

---

## 1. Overview & Goals

Build a modern, low-latency, hardware-agnostic **universal Windows ASIO driver** written in Rust that replaces older PortAudio-based layers (such as FlexASIO and KoordASIO) with a direct-to-WASAPI engine and an out-of-process configuration interface.

### Primary Goals
- **Direct WASAPI integration** via the `windows` crate—no PortAudio intermediary.
- **Low-latency Shared Mode** using Windows 10/11's `IAudioClient3` interface (`GetSharedModeEnginePeriod` / `InitializeSharedAudioStream`) where supported by the OEM driver.
- **Bit-perfect Exclusive Mode** fallback (`AUDCLNT_SHAREMODE_EXCLUSIVE`) with honest hardware-aligned latency reporting to the DAW.
- **Zero-dependency, memory-safe host DLL** with strict real-time safety on the audio callback path and panic isolation at every COM/FFI boundary.
- **Out-of-process configuration UI** (GUI via `eframe`/`egui` and/or TUI via `ratatui`) communicating over a Windows Named Pipe, avoiding in-process UI conflicts inside the DAW.

### Non-Goals (v1)
- Kernel-mode `.sys` driver development (only needed later if targeting custom USB/PCIe hardware or virtual WDM loopback endpoints).
- macOS or Linux support (Windows ASIO is Windows-specific).
- Rewriting DSP/mixing pipelines inside the driver.

---

## 2. Why Rust (and Why Out-of-Process UI)

- **Rust vs. Go:** ASIO runs in-process inside the DAW and demands deterministic, pause-free audio callbacks plus clean COM vtable/ABI exports. Go's garbage collector, runtime embedding, and cgo overhead make it poorly suited. Rust provides zero-GC determinism, `extern "system"` ABI compatibility, `windows` / `windows-core` crates, and lock-free ring buffers.
- **Out-of-process UI:** When a DAW invokes `IASIO::controlPanel()`, rendering a GUI event loop directly inside the host process risks clashing with the host's graphics context, COM apartment, or DPI scaling. Instead, `controlPanel()` launches/focuses a standalone binary and communicates via Named Pipe IPC.

---

## 3. Cargo Workspace Architecture

```text
rasio/
├── Cargo.toml            # Workspace root (edition 2024, resolver 3)
├── crates/
│   ├── common/           # Shared TOML config, serde types, IPC client/framing, WASAPI enumeration
│   ├── driver/           # cdylib: IASIO COM DLL + direct WASAPI / IAudioClient3 engine + IPC server
│   └── panel/            # bin: Standalone config UI (eframe/egui 0.38, theme.rs, meters.rs, backend.rs)
├── scripts/              # register.ps1 / unregister.ps1 (auto-elevating regsvr32 helpers)
└── installer/            # Future: WiX or Inno Setup script + regsvr32 registration
```

---

## 4. Component Specifications

### 4.1 `crates/common` (Shared Library)
- **Config Schema (`config.toml`):** Stored per-user at `%APPDATA%\ferric-audio\config.toml` (fallback `%USERPROFILE%\.config\ferric-audio\config.toml`).
  - `mode`: `Shared` (default) | `Exclusive`
  - `input_device_id`: `Option<String>` (Windows endpoint ID; `None` disables input)
  - `output_device_id`: `Option<String>` (default playback endpoint if unset)
  - `sample_rate`: `u32` (e.g., `48000`)
  - `buffer_frames`: `u32` (e.g., `128`; bounded by `IAudioClient3` periods in Shared mode)
  - `sample_type`: `Float32` | `Int24` | `Int16`
  - `drift_compensation`: `bool` (enabled when capture and render devices differ)
  - `auto_release_exclusive`: `bool` (release Exclusive lock when DAW is idle)
  - `auto_release_idle_ms`: `u32` (idle grace period before releasing Exclusive mode; `0` = release on stop only)
  - `exclusive_fallback_to_shared`: `bool` (opt-in graceful fallback to Shared Mode on `AUDCLNT_E_DEVICE_IN_USE` / `AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED`)
  - `host_profiles`: `BTreeMap<String, HostProfileOverride>` (optional per-executable overrides under `[host_profiles."App.exe"]`, matched case-insensitively by `active_host`)
- **IPC Protocol (Named Pipe: `\\.\pipe\ferric-audio-driver`):**
  - Framed length-prefixed JSON messages over overlapped Named Pipe I/O.
  - Requests: `GetStatus`, `GetConfig`, `ListDevices`, `ApplyConfig(DriverConfig)`, `SubscribeTelemetry(bool)`, `ResetXruns`
  - Responses/Events: `Status { active_host, streaming, exclusive_released_for_idle, negotiated_mode, sample_rate, actual_period_frames, input_latency_ms, output_latency_ms, output_engine_latency_ms, output_buffer_latency_ms, input_engine_latency_ms, input_buffer_latency_ms, drift_ring_latency_ms, drift_compensation_active, xruns, fallback_reason, active_profile }`, `Config(DriverConfig)`, `DeviceList(Vec<EndpointInfo>)`, `Telemetry { peak_in, peak_out, ring_fill_ratio, drift_ppm, ring_target_ratio }`, `Ack` / `Error(String)`

### 4.2 `crates/driver` (`cdylib` — Windows ASIO COM DLL)
- **COM Exports & Registry:**
  - Export `DllGetClassObject`, `DllCanUnloadNow`, `DllRegisterServer`, `DllUnregisterServer`.
  - Register COM CLSID under `HKLM\SOFTWARE\Classes\CLSID\{<YOUR-CLSID>}\InprocServer32` (ThreadingModel: `Apartment` or `Both`).
  - Register ASIO driver entry under `HKLM\SOFTWARE\ASIO\<Driver Display Name>` with `CLSID` and `Description`.
- **`IASIO` Interface:**
  - Implement Steinberg's `IASIO` vtable using `extern "system"` (clean on 64-bit `x86_64`/`ARM64`).
  - Core methods: `init`, `getDriverName`, `getDriverVersion`, `getErrorMessage`, `start`, `stop`, `getChannels`, `getLatencies`, `getBufferSize`, `canSampleRate`, `getSampleRate`, `setSampleRate`, `getClockSources`, `setClockSource`, `getSamplePosition`, `getChannelInfo`, `createBuffers`, `disposeBuffers`, `controlPanel`, `future`, `outputReady`.
  - Wrap **every** exported method in `std::panic::catch_unwind`; never let a Rust panic unwind into the host DAW. Return an `ASIOError` code and log the message safely.
- **Audio Engine & Real-Time Rules:**
  - **No-alloc hot path:** Pre-allocate all channel buffers and ring buffers in `createBuffers()`. Inside the audio callback (`bufferSwitch`), forbid heap allocations, `std::sync::Mutex`, logging, and file I/O.
  - **Thread priority:** Register the WASAPI event-driven audio thread with MMCSS (`AvSetMmThreadCharacteristicsW("Pro Audio")`).
  - **Shared Mode path:** Query `IAudioClient3::GetSharedModeEnginePeriod` to discover `fundamental`, `min`, `max`, and `default` periods, and initialize with `InitializeSharedAudioStream` for minimum supported shared-mode latency.
  - **Exclusive Mode path:** Initialize via `IAudioClient::Initialize` with `AUDCLNT_SHAREMODE_EXCLUSIVE | AUDCLNT_STREAMFLAGS_EVENTCALLBACK`, negotiating explicit sample formats cleanly.
  - **Latency reporting:** Compute true input/output latencies from `IAudioClient::GetStreamLatency` + negotiated device period + internal buffer frames—no PortAudio heuristics.
  - **Split-device clocking:** Use lock-free SPSC ring buffers (`rtrb` or `ringbuf`) between separate input and output devices, with adaptive drift compensation/resampling.
  - **Device hot-plugging:** Register `IMMNotificationClient` to detect disconnects or default-device changes and notify the DAW cleanly (`kAsioResetRequest`) instead of hanging.
- **IPC Listener:** Run the Named Pipe server on a dedicated background thread (non-audio priority) so UI requests never contend with the audio callback.

### 4.3 `crates/panel` (`bin` — Standalone Control Panel)
- **Frontend & Styling (`eframe` / `egui` `0.38`):**
  - Pure Rust standalone GUI (`ferric-panel.exe`), small binary, instant launch, zero WebView2 dependency.
  - Lightweight local theme layer (`crates/panel/src/theme.rs`) with neutral Light and Dark desktop palettes automatically following the Windows system theme, tight desktop radii/density, scrollable content area, and a pinned bottom footer so Save/Reset actions remain visible.
  - Optional future additions: `--tui` flag (`ratatui` + `crossterm`) and system tray (`tray-icon`).
- **Core UI Controls:**
  - Segmented mode toggle (`Shared (IAudioClient3)` vs. `Exclusive (Bit-Perfect)`).
  - Input/Output device dropdowns (live-refreshed via IPC or local WASAPI enumeration when offline).
  - Sample rate, buffer size, and sample format selectors showing **actual negotiated period frames** vs. requested size (or shared-mode frame bounds when offline).
  - Live telemetry section: mode, measured input/output/round-trip latency (ms), xrun counter, and ballistic dBFS peak level meters (`meters.rs`).
  - Toggles for `Drift Compensation` and `Exclusive Auto-Release` (with configurable idle release timeout in ms).

---

## 5. Licensing & Trademark Considerations

- **ASIO SDK:** As of October 2025, Steinberg dual-licenses the ASIO SDK under **GPLv3** alongside its proprietary license. Distributing this project under GPLv3 allows open-source development without signing the proprietary agreement.
- **Trademarks:** Steinberg's trademark policy is separate from GPLv3. Do not use `"ASIO"` (or derivatives) in the company or product brand name, and follow Steinberg's usage guidelines if referencing compatibility or displaying official logos.

---

## 6. Phased Implementation Roadmap

1. **Milestone 1 — Skeleton & COM Discovery (Complete):**
   - [x] Set up the 3-crate Cargo workspace (`common`, `driver`, `panel`).
   - [x] Implement COM DLL exports, auto-elevating `regsvr32` scripts (`scripts/register.ps1`, `scripts/unregister.ps1`), and a panic-guarded `IASIO` vtable.
2. **Milestone 2 — Direct WASAPI Audio Engine (Complete):**
   - [x] Implement output-only WASAPI Shared (`IAudioClient3`) playback and `bufferSwitch` callbacks with MMCSS priority.
   - [x] Add Exclusive Mode fallback, idle auto-release, honest `getLatencies()` calculation, format conversion, and capture (input) support via lock-free `rtrb` ring buffers.
3. **Milestone 3 — IPC & Control Panel UI (Complete):**
   - [x] Implement the overlapped Named Pipe server in `driver` and client + endpoint enumeration in `common`.
   - [x] Build the standalone `ferric-panel.exe` GUI (`eframe`/`egui 0.38`) with background IPC worker, live telemetry & dBFS peak meters, neutral Light/Dark OS-following theme, and `IASIO::controlPanel()` launcher/focus integration.
4. **Milestone 4 — Hardening & Packaging (In Progress):**
   - [x] Lock-free `rtrb` ring buffers for split I/O and xrun telemetry reporting.
   - [x] Adaptive drift compensation / resampling for mismatched I/O device clocks (`drift_compensation`).
   - [x] `IMMNotificationClient` hot-plug & default-device-change recovery (`kAsioResetRequest`).
   - [x] End-to-end host validation in Melodics (64-bit Windows).
   - [ ] Windows installer script (Inno Setup / WiX) bundling `ferric_audio.dll`, `ferric-panel.exe`, and `regsvr32` registration.
5. **Milestone 5 — Differentiators & Progressive UX (In Progress):**
   - [x] **P1:** Progressive-disclosure panel UX (output-only default stays minimal; `Advanced` drawer for tuning/diagnostics).
   - [x] **P1:** Opt-in Exclusive → Shared graceful fallback + inline Latency Advisor diagnostics.
   - [x] **P1:** Per-host automatic configuration profiles (keyed by host executable name).
   - [x] **P2:** WASAPI Loopback input (`AUDCLNT_STREAMFLAGS_LOOPBACK`) grouped inside the existing Input dropdown, with contextual hints only when selected.
   - [x] **P2:** Pro telemetry & test tools in `Advanced` (live clock-drift ppm, ring fill gauge, latency breakdown, resettable xruns, built-in test tone).
   - [ ] **P3:** System tray companion (`tray-icon`) and optional `--tui` mode (`ratatui`).

---

## 7. Confirmed Implementation Decisions

1. **Project name & fresh GUID/CLSID:** **Ferric Audio** (`{A97689F8-E57F-4313-88F2-257C9E27D8E9}`), trademark-safe (does not contain `"ASIO"`).
2. **First UI target:** `eframe` / `egui` standalone GUI (`ferric-panel.exe`).
3. **Host architecture scope:** 64-bit (`x86_64`) only for v1.
4. **Auto-release Exclusive mode:** Included in v1 (config schema in Milestone 1; implemented alongside Exclusive Mode in Milestone 2).
5. **Primary test host:** Melodics (64-bit Windows).
