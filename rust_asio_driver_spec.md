# Ferric Audio — Technical Specification

**Product:** Ferric Audio (`ferric_audio.dll` + `ferric-panel.exe`)  
**COM CLSID:** `{A97689F8-E57F-4313-88F2-257C9E27D8E9}`  
**Target:** Windows 10/11 64-bit (`x86_64`)  
**Language:** Rust (edition 2024, workspace resolver 3)  
**License:** GPL-3.0-or-later (trademark-safe name; does not contain `"ASIO"`)

---

## 1. Architecture & Design Decisions

Ferric Audio is a universal Windows ASIO driver backed directly by WASAPI (via the `windows` crate, without PortAudio) and paired with a standalone out-of-process configuration UI.

- **Why Rust:** ASIO callbacks run in-process inside the host DAW and require deterministic, allocation-free, pause-free execution plus clean `extern "system"` COM vtables.
- **Why out-of-process UI:** Rendering a GUI event loop inside `IASIO::controlPanel()` risks conflicts with the host's graphics context, COM apartment, and DPI scaling. Instead, `controlPanel()` focuses an existing `ferric-panel.exe` window or launches it next to `ferric_audio.dll`, communicating over a Windows Named Pipe.
- **Scope (v1):** 64-bit (`x86_64`) user-mode driver only. No kernel-mode `.sys` driver, no cross-platform support, and no in-driver DSP mixing.

```text
rasio/
├── Cargo.toml
├── crates/
│   ├── common/   # Config schema, constants, IPC framing/client, COM helpers, WASAPI enumeration
│   ├── driver/   # cdylib (ferric_audio.dll): COM/IASIO ABI, WASAPI engine, drift, hot-plug, IPC server
│   └── panel/    # bin (ferric-panel.exe): eframe/egui GUI, meters, advisor, test tone, theme
└── scripts/      # Auto-elevating regsvr32 helpers (register.ps1, unregister.ps1)
```

---

## 2. `crates/common` — Config & IPC Contract

### Configuration (`config.toml`)
Stored per-user at `%APPDATA%\ferric-audio\config.toml` (fallback: `%USERPROFILE%\.config\ferric-audio\config.toml`).

- `mode`: `Shared` (default, `IAudioClient3`) | `Exclusive`
- `output_device_id`: `Option<String>` (`None` uses the Windows default playback endpoint)
- `input_device_id`: `Option<String>` (`None` disables input; `"loopback:default"` or `"loopback:<endpoint_id>"` selects WASAPI loopback capture)
- `sample_rate`: `u32` (default `48000`; supported: `44100`, `48000`, `88200`, `96000`, `176400`, `192000`)
- `buffer_frames`: `u32` (default `128`; bounded by `IAudioClient3` periods in Shared mode)
- `sample_type`: `Float32` (default) | `Int24` | `Int16`
- `drift_compensation`: `bool` (default `true`; active when capture and render clocks differ)
- `auto_release_exclusive`: `bool` (default `true`) and `auto_release_idle_ms`: `u32` (default `15000`; `0` = release on stop only)
- `exclusive_fallback_to_shared`: `bool` (default `false`; falls back on `AUDCLNT_E_DEVICE_IN_USE` / `AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED`)
- `host_profiles`: `BTreeMap<String, HostProfileOverride>` under `[host_profiles."App.exe"]`, matched case-insensitively by host executable name (sentinels: `"none"` disables input, `"default"` uses system default output)

### IPC Protocol (`\\.\pipe\ferric-audio-driver`)
Length-prefixed (`u32` little-endian, max 1 MiB) JSON frames over overlapped Named Pipe I/O:

- **Requests (`IpcRequest`):** `GetStatus`, `GetConfig`, `ListDevices`, `ApplyConfig(DriverConfig)`, `SubscribeTelemetry(bool)`, `ResetXruns`
- **Responses (`IpcResponse`):**
  - `Status(DriverStatus)`: `active_host`, `streaming`, `negotiated_mode`, `sample_rate`, `actual_period_frames`, `input_latency_ms`, `output_latency_ms`, `xruns`, `exclusive_released_for_idle`, `fallback_reason` (`DeviceInUse` | `ExclusiveNotAllowed` | `LoopbackRequiresShared`), `active_profile`, `output_engine_latency_ms`, `output_buffer_latency_ms`, `input_engine_latency_ms`, `input_buffer_latency_ms`, `drift_ring_latency_ms`, `drift_compensation_active`
  - `Config(DriverConfig)`, `DeviceList(Vec<EndpointInfo>)`, `Telemetry(TelemetrySample)` (`peak_in`, `peak_out`, `ring_fill_ratio`, `drift_ppm`, `ring_target_ratio`), `Ack`, `Error(String)`
- **Test-tone handoff events:** Named Win32 events `Local\ferric-audio-stop-test-tone` and `Local\ferric-audio-test-tone-released` let `ferric_audio.dll` ask `ferric-panel.exe` to stop its direct-WASAPI test tone and release Exclusive mode before the host opens the device.

---

## 3. `crates/driver` — COM DLL & Real-Time Audio Engine

```mermaid
flowchart LR
    cap["WASAPI Capture / Loopback"] --> ring["Lock-Free rtrb Ring Buffer"]
    ring --> drift["PI Controller + Cubic Hermite Resampler"]
    drift --> cb["ASIO bufferSwitch Callback"]
    cb --> conv["Format Convert (Float32 / Int24 / Int16)"]
    conv --> ren["WASAPI Render (IAudioClient3 / Exclusive)"]
```

- **COM Exports & Registry:** Exports `DllMain`, `DllGetClassObject`, `DllCanUnloadNow`, `DllRegisterServer`, and `DllUnregisterServer`. Registers `HKLM\SOFTWARE\Classes\CLSID\{A97689F8-E57F-4313-88F2-257C9E27D8E9}\InprocServer32` (`ThreadingModel = "Both"`) and `HKLM\SOFTWARE\ASIO\Ferric Audio` (`CLSID`, `Description`).
- **Panic Safety:** Every exported COM and `IASIO` vtable method is wrapped in `std::panic::catch_unwind` (`ffi_guard`) so Rust panics never unwind into the host process.
- **Real-Time Rules:** All channel buffers and lock-free `rtrb` SPSC ring buffers are pre-allocated in `createBuffers()`. The audio callback path forbids heap allocations, blocking mutexes, logging, and file I/O, and runs on MMCSS `"Pro Audio"` threads (`AvSetMmThreadCharacteristicsW`).
- **WASAPI Modes:**
  - *Shared Mode:* Uses `IAudioClient3::GetSharedModeEnginePeriod` and `InitializeSharedAudioStream` for minimum supported shared-mode period.
  - *Exclusive Mode:* Uses `IAudioClient::Initialize` with `AUDCLNT_SHAREMODE_EXCLUSIVE | AUDCLNT_STREAMFLAGS_EVENTCALLBACK`, optional idle auto-release, and opt-in graceful fallback to Shared Mode.
  - *Loopback Input:* Uses `AUDCLNT_STREAMFLAGS_LOOPBACK` with a silent render keepalive and `AUTOCONVERTPCM` rate matching; auto-downgrades to Shared Mode (`LoopbackRequiresShared`) if targeting the same playback endpoint as an Exclusive output.
- **Latency & Drift:** Reports true latencies from `IAudioClient::GetStreamLatency`, negotiated period, and drift-ring buffering. Split capture/render devices use a critically damped PI controller and 4-point Cubic Hermite (Catmull-Rom) zero-allocation resampler (`drift.rs`).
- **Hot-Plugging:** `IMMNotificationClient` (`hotplug.rs`) watches endpoint disconnects and default-device changes, dispatching debounced `kAsioResetRequest` callbacks to the host and recovering cleanly from `AUDCLNT_E_DEVICE_INVALIDATED` / `AUDCLNT_E_SERVICE_NOT_RUNNING`.
- **IPC Thread:** Named Pipe server (`ipc_server.rs`) runs on a non-audio background thread.

---

## 4. `crates/panel` — Standalone Control Panel

- **UI Stack:** `eframe` / `egui 0.38` with a neutral Light/Dark OS-following theme (`theme.rs`), inline `(?)` hover help badges for non-obvious controls and metrics, scrollable content, and a pinned footer keeping Save/Reset always reachable.
- **Audio Tab:** Host status & live meters (hiding input/round-trip metrics when input is disabled), per-host profile selector, **Audio Mode** toggle (`Shared (Multi-App)` / `Exclusive (Lowest Latency)`), Output/Input (including grouped *Microphones & Line Inputs* and *Desktop Audio (Loopback)*) and ms-annotated Buffer Size selectors, inline Latency Advisor (`advisor.rs`), and a collapsible **Advanced Settings** section (sample rate, plain-English sample format, exclusive fallback/auto-release in seconds, clock sync).
- **Diagnostics Tab:** Stacked latency breakdown bar (`Windows Engine` + `Buffer` + `Sync Buffer`), live clock-drift (`ppm` with health status), **Input Buffer** fill/target gauge, resettable **Dropouts** counter, a direct-WASAPI 440 Hz (-18 dBFS) `Both / L / R` test tone (`test_tone.rs`, auto-disabled while a host streams), and quick links to **Windows Sound Settings** / **Classic Sound Control Panel** plus the settings file path.

---

## 5. Licensing & Trademarks

- **License:** GPL-3.0-or-later, compatible with Steinberg's GPLv3 ASIO SDK dual-license option (introduced October 2025).
- **Trademarks:** Steinberg's trademark policy is separate from GPLv3; do not use `"ASIO"` in the product or company brand name.
