# DryPath: Technical specification

Product: DryPath (`DryPath.dll` + `DryPathPanel.exe`)<br>
COM CLSID: `{B739A8BE-E19B-41D2-8935-8644125B2209}`  
Target: Windows 10/11 64-bit (`x86_64`)  
Language: Rust (edition 2024, workspace resolver 3, static MSVC CRT)  
License: GPL-3.0-or-later (trademark-safe name; does not contain `"ASIO"`)

## 1. Architecture and design decisions

DryPath is a universal Windows ASIO driver backed directly by WASAPI (via the `windows` crate, without PortAudio) and paired with a standalone out-of-process configuration UI.

- Why Rust: ASIO callbacks run in-process inside the host DAW and require deterministic, allocation-free, pause-free execution plus clean `extern "system"` COM vtables.
- Why out-of-process UI: Rendering a GUI event loop inside `IASIO::controlPanel()` risks conflicts with the host's graphics context, COM apartment, and DPI scaling. Instead, `controlPanel()` focuses an existing `DryPathPanel.exe` window or launches it next to `DryPath.dll`, communicating over a local-only Windows Named Pipe.
- Scope (v0.1): 64-bit (`x86_64`) user-mode driver only. No kernel-mode `.sys` driver, no cross-platform support, and no in-driver DSP mixing.

```text
drypath/
├── Cargo.toml
├── .cargo/config.toml        # Static MSVC CRT (+crt-static) for zero runtime prerequisites
├── .github/workflows/        # CI (test/clippy/build), Pages, and Release (installer + portable ZIP)
├── crates/
│   ├── common/               # Config schema, constants, IPC framing/client, tray IPC, COM helpers, WASAPI enumeration
│   ├── driver/               # cdylib (DryPath.dll): COM/IASIO ABI, WASAPI engine, drift, hot-plug, IPC server
│   └── panel/                # bin (DryPathPanel.exe): eframe/egui GUI, tray mode, meters, advisor, test tone, theme
├── docs/                     # Architecture diagrams
├── installer/                # Inno Setup 6 installer script (DryPath.iss)
├── scripts/                  # Auto-elevating regsvr32 helpers (register.ps1, unregister.ps1)
└── site/                     # Static landing page (GitHub Pages)
```

## 2. `crates/common`: Config and IPC contract

### Configuration (`config.toml`)
Stored per-user at `%APPDATA%\drypath\config.toml` (fallback: `%USERPROFILE%\.config\drypath\config.toml`).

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

### IPC Protocol (`\\.\pipe\drypath`)
Length-prefixed (`u32` little-endian, max 1 MiB) JSON frames over local-only (`PIPE_REJECT_REMOTE_CLIENTS`) overlapped Named Pipe I/O:

- Requests (`IpcRequest`): `GetStatus`, `GetConfig`, `ListDevices`, `ApplyConfig(DriverConfig)`, `SubscribeTelemetry(bool)`, `ResetXruns`
- Responses (`IpcResponse`):
  - `Status(DriverStatus)`: `active_host`, `streaming`, `negotiated_mode`, `sample_rate`, `actual_period_frames`, `input_latency_ms`, `output_latency_ms`, `xruns`, `exclusive_released_for_idle`, `fallback_reason` (`DeviceInUse` | `ExclusiveNotAllowed` | `LoopbackRequiresShared`), `active_profile`, `output_engine_latency_ms`, `output_buffer_latency_ms`, `input_engine_latency_ms`, `input_buffer_latency_ms`, `drift_ring_latency_ms`, `drift_compensation_active`
  - `Config(DriverConfig)`, `DeviceList(Vec<EndpointInfo>)`, `Telemetry(TelemetrySample)` (`peak_in`, `peak_out`, `ring_fill_ratio`, `drift_ppm`, `ring_target_ratio`), `Ack`, `Error(String)`
- Test-tone handoff events: Named Win32 events `Local\drypath-stop-test-tone` and `Local\drypath-test-tone-released` let `DryPath.dll` ask `DryPathPanel.exe` to stop its direct-WASAPI test tone and release Exclusive mode before the host opens the device.

## 3. `crates/driver`: COM DLL and real-time audio engine

```mermaid
flowchart LR
    cap["WASAPI Capture / Loopback"] --> ring["Lock-Free rtrb Ring Buffer"]
    ring --> drift["PI Controller + Cubic Hermite Resampler"]
    drift --> cb["ASIO bufferSwitch Callback"]
    cb --> conv["Format Convert (Float32 / Int24 / Int16)"]
    conv --> ren["WASAPI Render (IAudioClient3 / Exclusive)"]
```

- COM exports and registry: Exports `DllMain`, `DllGetClassObject`, `DllCanUnloadNow`, `DllRegisterServer`, and `DllUnregisterServer`, and embeds Win32 `VS_VERSION_INFO` metadata via `build.rs`. Registers `HKLM\SOFTWARE\Classes\CLSID\{B739A8BE-E19B-41D2-8935-8644125B2209}\InprocServer32` (`ThreadingModel = "Both"`) and `HKLM\SOFTWARE\ASIO\DryPath` (`CLSID`, `Description`).
- Panic safety: Every exported COM and `IASIO` vtable method is wrapped in `std::panic::catch_unwind` (`ffi_guard`) so Rust panics never unwind into the host process.
- Real-time rules: All channel buffers and lock-free `rtrb` SPSC ring buffers are pre-allocated in `createBuffers()`. The audio callback path forbids heap allocations, blocking mutexes, logging, and file I/O, and runs on MMCSS `"Pro Audio"` threads (`AvSetMmThreadCharacteristicsW` + `AvSetMmThreadPriority(..., AVRT_PRIORITY_CRITICAL)`).
- WASAPI modes:
  - Shared Mode: Requests Raw Mode (`AUDCLNT_STREAMOPTIONS_RAW` via `IAudioClient2::SetClientProperties`), queries `IAudioClient3::GetSharedModeEnginePeriod`, initializes via `InitializeSharedAudioStream`, and paces output to 1 period per wakeup to minimize buffering overhead.
  - Exclusive Mode: Probes hardware-aligned periods (handling `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED`), initializes via `IAudioClient::Initialize` with `AUDCLNT_SHAREMODE_EXCLUSIVE | AUDCLNT_STREAMFLAGS_EVENTCALLBACK`, and supports optional idle auto-release and opt-in graceful fallback to Shared Mode.
  - Loopback Input: Uses `AUDCLNT_STREAMFLAGS_LOOPBACK` with a silent render keepalive and `AUTOCONVERTPCM` rate matching; auto-downgrades to Shared Mode (`LoopbackRequiresShared`) if targeting the same playback endpoint as an Exclusive output.
- Latency and drift: Reports true latencies from `IAudioClient::GetStreamLatency`, negotiated period, and drift-ring buffering. Split capture/render devices use a critically damped PI controller and 4-point Cubic Hermite (Catmull-Rom) zero-allocation resampler (`drift.rs`).
- Hot-plugging: `IMMNotificationClient` (`hotplug.rs`) watches endpoint disconnects and default-device changes, dispatching debounced `kAsioResetRequest` callbacks to the host and recovering cleanly from `AUDCLNT_E_DEVICE_INVALIDATED` / `AUDCLNT_E_SERVICE_NOT_RUNNING`.
- IPC thread: Local-only Named Pipe server (`ipc_server.rs`) runs on a non-audio background thread.

## 4. `crates/panel`: Standalone control panel

- UI stack and tray: `eframe` / `egui 0.38` with embedded `.ico` & `VS_VERSION_INFO` Win32 resources (`build.rs`), single-instance window focus on startup, neutral Light/Dark OS-following theme (`theme.rs`), inline `(?)` hover help badges for non-obvious controls and metrics, scrollable content, and a pinned footer keeping Save/Reset always reachable. A lightweight `--tray` mode (`tray.rs`) runs a hidden window with no `egui` renderer, tracks initialized host PIDs, and exits automatically once the last host releases the driver.
- Audio tab: Host status and live meters (hiding input/round-trip metrics when input is disabled), per-host profile selector, Audio Mode toggle (`Shared` / `Exclusive`), Output/Input (including grouped Microphones & Line Inputs and Desktop Audio (Loopback)) and ms-annotated Buffer Size selectors, inline Latency Advisor (`advisor.rs`), and a collapsible Advanced Settings section (sample rate, plain-English sample format, exclusive fallback/auto-release in seconds, clock sync).
- Diagnostics tab: Stacked latency breakdown bar (`Windows Engine` + `Buffer` + `Sync Buffer`), live clock-drift (`ppm` with health status), Input Buffer fill/target gauge, resettable Dropouts counter, a direct-WASAPI 440 Hz (-18 dBFS) `Both / L / R` test tone (`test_tone.rs`, auto-disabled while a host streams), quick links to Windows Sound Settings and Classic Sound Control Panel, the settings file path, and app version info.

## 5. Licensing and trademarks

- License: GPL-3.0-or-later (`LICENSE`), compatible with Steinberg's GPLv3 ASIO SDK dual-license option (introduced October 2025).
- Trademarks: Steinberg's trademark policy is separate from GPLv3; do not use `"ASIO"` in the product or company brand name.
