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
my-asio-rs/
├── Cargo.toml            # Workspace root
├── crates/
│   ├── common/           # Shared TOML config, serde types, IPC protocol, device metadata
│   ├── driver/           # cdylib: IASIO COM DLL + direct WASAPI / IAudioClient3 engine
│   └── panel/            # bin: Standalone config UI (eframe/egui GUI, optional ratatui --tui)
└── installer/            # Future: WiX or Inno Setup script + regsvr32 registration
```

---

## 4. Component Specifications

### 4.1 `crates/common` (Shared Library)
- **Config Schema (`config.toml`):** Stored per-user (e.g., `%USERPROFILE%\.config\my-asio\config.toml` or `%APPDATA%`).
  - `mode`: `Shared` (default) | `Exclusive`
  - `input_device_id`: `Option<String>` (Windows endpoint ID; `None` disables input)
  - `output_device_id`: `Option<String>` (default playback endpoint if unset)
  - `sample_rate`: `u32` (e.g., `48000`)
  - `buffer_frames`: `u32` (e.g., `128`; bounded by `IAudioClient3` periods in Shared mode)
  - `sample_type`: `Float32` | `Int24` | `Int16`
  - `drift_compensation`: `bool` (enabled when capture and render devices differ)
  - `auto_release_exclusive`: `bool` (optional: release Exclusive lock when DAW is idle)
- **IPC Protocol (Named Pipe: `\\.\pipe\my-asio-driver`):**
  - Framed JSON or compact binary (`bincode`/`postcard`) messages over length-prefixed pipe writes.
  - Requests: `GetStatus`, `ListDevices`, `ApplyConfig(Config)`, `SubscribeTelemetry(bool)`
  - Responses/Events: `Status { active_host, negotiated_mode, actual_period_frames, input_latency_ms, output_latency_ms, xruns }`, `DeviceList(Vec<EndpointInfo>)`, `Telemetry { peak_in, peak_out, ring_fill_ratio }`, `Ack` / `Error(String)`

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
- **Recommended Frontend:**
  - **GUI:** `eframe` / `egui` (pure Rust, small binary, instant launch, zero WebView2 dependency, easy peak meters and latency charts).
  - **Optional TUI mode:** `--tui` flag using `ratatui` + `crossterm` sharing the exact same `common` IPC client and config model.
  - **System Tray (optional):** `tray-icon` crate for quick Shared/Exclusive switching and opening the panel.
- **Core UI Controls:**
  - Mode toggle (`WASAPI Shared [IAudioClient3]` vs. `WASAPI Exclusive`).
  - Input/Output device dropdowns (live-refreshed via IPC).
  - Sample rate & buffer size selector showing **actual negotiated period frames** vs. requested size.
  - Live telemetry bar: measured input/output/round-trip latency (ms), xrun (dropout) counter, and peak level meters.
  - Toggle for `Auto-release Exclusive mode when idle`.

---

## 5. Licensing & Trademark Considerations

- **ASIO SDK:** As of October 2025, Steinberg dual-licenses the ASIO SDK under **GPLv3** alongside its proprietary license. Distributing this project under GPLv3 allows open-source development without signing the proprietary agreement.
- **Trademarks:** Steinberg's trademark policy is separate from GPLv3. Do not use `"ASIO"` (or derivatives) in the company or product brand name, and follow Steinberg's usage guidelines if referencing compatibility or displaying official logos.

---

## 6. Phased Implementation Roadmap

1. **Milestone 1 — Skeleton & COM Discovery:**
   - Set up the 3-crate Cargo workspace (`common`, `driver`, `panel`).
   - Implement COM DLL exports, `regsvr32` registration, and a minimal `IASIO` vtable stub (panic-guarded) that shows up in a DAW's ASIO device list.
2. **Milestone 2 — Direct WASAPI Audio Engine:**
   - Implement output-only WASAPI Shared (`IAudioClient3`) playback and `bufferSwitch` callbacks with MMCSS priority.
   - Add Exclusive Mode fallback, honest `getLatencies()` calculation, and capture (input) support.
3. **Milestone 3 — IPC & Control Panel UI:**
   - Implement the Named Pipe server in `driver` and client in `common`.
   - Build the standalone `panel` app (`egui` GUI and/or `ratatui` TUI) and wire `IASIO::controlPanel()` to launch/focus it.
4. **Milestone 4 — Hardening & Polish:**
   - Add lock-free ring buffers + adaptive drift compensation for mismatched I/O devices.
   - Add `IMMNotificationClient` hot-plug recovery, xrun telemetry, optional tray icon, and a Windows installer script.

---

## 7. Confirmed Implementation Decisions

1. **Project name & fresh GUID/CLSID:** **Ferric Audio** (`{A97689F8-E57F-4313-88F2-257C9E27D8E9}`), trademark-safe (does not contain `"ASIO"`).
2. **First UI target:** `eframe` / `egui` standalone GUI (`ferric-panel.exe`).
3. **Host architecture scope:** 64-bit (`x86_64`) only for v1.
4. **Auto-release Exclusive mode:** Included in v1 (config schema in Milestone 1; implemented alongside Exclusive Mode in Milestone 2).
5. **Primary test host:** Melodics (64-bit Windows).
