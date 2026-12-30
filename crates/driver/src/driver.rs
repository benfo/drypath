//! `IASIO` COM object implementation for DryPath backed by the direct WASAPI audio engine.

use std::ffi::{c_char, c_void};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use drypath_common::config::{config_path, load_config, save_config_to};
use drypath_common::{
    AudioMode, DRIVER_NAME, DRIVER_VERSION, DriverConfig, DriverStatus, EndpointInfo,
    PANEL_EXE_NAME, PANEL_WINDOW_TITLE, TEST_TONE_RELEASED_EVENT_NAME, TEST_TONE_STOP_EVENT_NAME,
    TelemetrySample, format_loopback_input_id, parse_input_source,
};
use windows::Win32::Foundation::{CloseHandle, E_FAIL, E_NOINTERFACE, E_POINTER, S_OK};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Threading::{
    EVENT_MODIFY_STATE, OpenEventW, SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
};
use windows_core::{GUID, HRESULT, PCWSTR};

use crate::asio_abi::{
    ASE_HW_MALFUNCTION, ASE_INVALID_MODE, ASE_INVALID_PARAMETER, ASE_NOT_PRESENT, ASE_OK,
    ASIO_FALSE, ASIO_TRUE, AsioBool, AsioBufferInfo, AsioCallbacks, AsioChannelInfo,
    AsioClockSource, AsioError, AsioSampleRate, AsioSamples, AsioTimeStamp, IAsioVtbl,
    to_asio_sample_type, write_c_string,
};
use crate::com::{
    CLSID_DRYPATH_AUDIO, IID_IUNKNOWN, decrement_object_count, increment_object_count, module_handle,
};
use crate::drift::{recommended_ring_frames, recommended_target_frames};
use crate::engine::{AudioEngine, ChannelBinding, EngineStartParams, SharedTelemetry};
use crate::ffi_guard;
use crate::hotplug::{HotplugWatcher, ResetTrigger, WatchedEndpoints, send_host_reset_request};
use crate::ipc_server::{IpcHandler, IpcServer};
use crate::wasapi::{
    DeviceProfile, can_support_sample_rate, enumerate_endpoints, probe_capture_device,
    probe_render_device,
};

struct AllocatedChannel {
    is_input: bool,
    channel_num: i32,
    /// Owns the backing memory handed to the ASIO host in `AsioBufferInfo::buffers`.
    double_buffers: [Vec<u8>; 2],
}

struct DriverState {
    initialized: bool,
    tray_host: Option<drypath_common::tray::TrayHost>,
    sys_handle: usize,
    host_name: Option<String>,
    /// Complete persisted configuration including all per-host profiles (`config.toml`).
    stored_config: DriverConfig,
    /// Effective configuration resolved for `host_name` (global defaults + matching profile).
    config: DriverConfig,
    /// Name of the active per-host profile key in `stored_config.host_profiles`, if matched.
    active_profile: Option<String>,
    /// Set when `ApplyConfig` changed the effective config while streaming, so `stop()` /
    /// `disposeBuffers()` refreshes WASAPI device profiles before the host recreates buffers.
    profile_needs_refresh: bool,
    render_profile: Option<DeviceProfile>,
    capture_profile: Option<DeviceProfile>,
    sample_rate: f64,
    buffer_size: i32,
    channels: Vec<AllocatedChannel>,
    callbacks: Option<AsioCallbacks>,
    engine: Option<AudioEngine>,
    last_error: String,
}

impl DriverState {
    fn new() -> Self {
        let host_name = current_host_process_name();
        let stored_config = load_config();
        let (config, active_profile) = stored_config.resolve_for_host(host_name.as_deref());
        let sample_rate = config.sample_rate as f64;
        let buffer_size = config.buffer_frames as i32;
        Self {
            initialized: false,
            tray_host: None,
            sys_handle: 0,
            host_name,
            stored_config,
            config,
            active_profile,
            profile_needs_refresh: false,
            render_profile: None,
            capture_profile: None,
            sample_rate,
            buffer_size,
            channels: Vec::new(),
            callbacks: None,
            engine: None,
            last_error: String::new(),
        }
    }

    fn num_inputs(&self) -> i32 {
        self.capture_profile
            .as_ref()
            .map(|p| p.channels as i32)
            .unwrap_or(0)
    }

    fn num_outputs(&self) -> i32 {
        self.render_profile
            .as_ref()
            .map(|p| p.channels as i32)
            .unwrap_or(0)
    }

    fn buffer_bounds(&self) -> (i32, i32, i32, i32) {
        if let Some(profile) = &self.render_profile {
            // Lock min == max == preferred (granularity = 0), matching hardware ASIO drivers
            // (Focusrite/ASIO4ALL/FlexASIO) so JUCE-based hosts like Melodics honor our
            // configured low-latency period instead of overriding it to 512/1024 frames.
            let pref = profile.preferred_period_frames as i32;
            (pref, pref, pref, 0)
        } else {
            let pref = self.buffer_size.clamp(64, 2048);
            (pref, pref, pref, 0)
        }
    }

    fn set_error(&mut self, msg: impl Into<String>) {
        self.last_error = msg.into();
    }

    fn watched_endpoints(&self) -> WatchedEndpoints {
        WatchedEndpoints {
            config_output_id: self.config.output_device_id.clone(),
            config_input_id: self.config.input_device_id.clone(),
            active_output_id: self.render_profile.as_ref().map(|p| p.device_id.clone()),
            active_input_id: self.capture_profile.as_ref().map(|p| p.device_id.clone()),
        }
    }
}

struct InputLatencyBreakdown {
    engine_frames: u32,
    buffer_frames: u32,
    drift_ring_frames: u32,
    total_frames: u32,
}

fn expected_input_latency_breakdown(
    config: &DriverConfig,
    asio_frames: u32,
    cap_profile: &DeviceProfile,
) -> InputLatencyBreakdown {
    let engine_frames = cap_profile.stream_latency_frames;
    let buffer_frames = cap_profile.preferred_period_frames;
    let drift_ring_frames = if config.drift_compensation {
        let ring_frames = recommended_ring_frames(
            cap_profile.sample_rate,
            asio_frames as usize,
            cap_profile.preferred_period_frames as usize,
        );
        recommended_target_frames(
            asio_frames as usize,
            cap_profile.preferred_period_frames as usize,
            ring_frames,
        ) as u32
    } else {
        0
    };
    let total_frames = engine_frames
        .saturating_add(buffer_frames)
        .saturating_add(drift_ring_frames);
    InputLatencyBreakdown {
        engine_frames,
        buffer_frames,
        drift_ring_frames,
        total_frames,
    }
}

fn current_host_process_name() -> Option<String> {
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetModuleFileNameW(None, &mut buf) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..len]);
    Path::new(&full)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_string)
}

fn current_dll_dir() -> Option<PathBuf> {
    let hmod = module_handle();
    if hmod.is_invalid() || hmod.0.is_null() {
        return None;
    }
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetModuleFileNameW(Some(hmod), &mut buf) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..len]);
    Path::new(&full).parent().map(Path::to_path_buf)
}

fn focus_existing_control_panel() -> bool {
    let title_w: Vec<u16> = PANEL_WINDOW_TITLE
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let Ok(hwnd) = (unsafe { FindWindowW(PCWSTR::null(), PCWSTR(title_w.as_ptr())) }) else {
        return false;
    };
    if hwnd.0.is_null() {
        return false;
    }
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
    }
    true
}

fn panel_exe_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dll_dir) = current_dll_dir() {
        candidates.push(dll_dir.join(PANEL_EXE_NAME));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let p = exe_dir.join(PANEL_EXE_NAME);
        if !candidates.contains(&p) {
            candidates.push(p);
        }
    }
    candidates.push(PathBuf::from(PANEL_EXE_NAME));
    candidates
}

/// Focuses an existing `DryPathPanel.exe` window if already open, or spawns it out-of-process.
fn launch_or_focus_control_panel() -> Result<(), String> {
    if focus_existing_control_panel() {
        return Ok(());
    }

    let mut last_err = None;
    for candidate in panel_exe_candidates() {
        // For explicit filesystem paths, skip non-existent candidates before trying PATH fallback.
        if candidate.parent().is_some_and(|p| !p.as_os_str().is_empty()) && !candidate.exists() {
            continue;
        }
        match Command::new(&candidate).spawn() {
            Ok(_) => return Ok(()),
            Err(err) => last_err = Some(format!("{}: {err}", candidate.display())),
        }
    }

    Err(format!(
        "Could not launch {PANEL_EXE_NAME} ({})",
        last_err.unwrap_or_else(|| "executable not found next to DryPath.dll or in PATH".to_string())
    ))
}

/// Best effort: a missing panel must never prevent the ASIO driver from working.
fn launch_tray() -> bool {
    use std::os::windows::process::CommandExt;
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;

    for candidate in panel_exe_candidates() {
        if candidate.parent().is_some_and(|p| !p.as_os_str().is_empty()) && !candidate.exists() {
            continue;
        }
        if Command::new(candidate)
            .args(["--tray-host", &std::process::id().to_string()])
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn()
            .is_ok()
        {
            return true;
        }
    }
    false
}

struct DriverIpcHandler {
    state: Arc<Mutex<DriverState>>,
    telemetry: Arc<SharedTelemetry>,
    hotplug: Arc<Mutex<Option<HotplugWatcher>>>,
    host_name: Option<String>,
    config_save_path: PathBuf,
}

impl IpcHandler for DriverIpcHandler {
    fn get_status(&self) -> DriverStatus {
        let streaming = self.telemetry.running.load(Ordering::Acquire);
        let actual_period = self.telemetry.actual_period_frames.load(Ordering::Acquire);
        let in_lat_frames = self.telemetry.input_latency_frames.load(Ordering::Acquire);
        let out_lat_frames = self.telemetry.output_latency_frames.load(Ordering::Acquire);
        let out_eng_frames = self
            .telemetry
            .output_engine_latency_frames
            .load(Ordering::Acquire);
        let out_buf_frames = self
            .telemetry
            .output_buffer_latency_frames
            .load(Ordering::Acquire);
        let in_eng_frames = self
            .telemetry
            .input_engine_latency_frames
            .load(Ordering::Acquire);
        let in_buf_frames = self
            .telemetry
            .input_buffer_latency_frames
            .load(Ordering::Acquire);
        let drift_ring_frames = self
            .telemetry
            .drift_ring_latency_frames
            .load(Ordering::Acquire);
        let drift_comp_active = self
            .telemetry
            .drift_compensation_active
            .load(Ordering::Acquire);
        let xruns = self.telemetry.xruns.load(Ordering::Relaxed);
        let exclusive_released_for_idle = self
            .telemetry
            .exclusive_released_for_idle
            .load(Ordering::Acquire);
        let runtime_mode = self.telemetry.runtime_mode();
        let runtime_fallback = self.telemetry.fallback_reason();
        let runtime_rate = self.telemetry.active_sample_rate.load(Ordering::Acquire);

        let (profile_mode, profile_fallback, state_rate, fallback_period, active_profile) = self
            .state
            .lock()
            .map(|s| {
                let mode = s
                    .render_profile
                    .as_ref()
                    .map(|p| p.negotiated_mode)
                    .unwrap_or(s.config.mode);
                let fb = s
                    .render_profile
                    .as_ref()
                    .and_then(|p| p.fallback_reason);
                let rate = s.sample_rate.round().max(1.0) as u32;
                let period = s.buffer_size.max(0) as u32;
                (mode, fb, rate, period, s.active_profile.clone())
            })
            .unwrap_or((AudioMode::Shared, None, 48_000, 128, None));

        let negotiated_mode = runtime_mode.unwrap_or(profile_mode);
        let fallback_reason = runtime_fallback.or(profile_fallback);
        let sample_rate = if runtime_rate > 0 {
            runtime_rate
        } else {
            state_rate
        };
        let actual_period_frames = if actual_period > 0 {
            actual_period
        } else {
            fallback_period
        };
        let rate_f = (sample_rate.max(1)) as f32;
        let frames_ms = |f: u32| (f as f32) * 1000.0 / rate_f;

        DriverStatus {
            active_host: self.host_name.clone(),
            streaming,
            negotiated_mode,
            sample_rate,
            actual_period_frames,
            input_latency_ms: frames_ms(in_lat_frames),
            output_latency_ms: frames_ms(out_lat_frames),
            xruns,
            exclusive_released_for_idle,
            fallback_reason,
            active_profile,
            output_engine_latency_ms: frames_ms(out_eng_frames),
            output_buffer_latency_ms: frames_ms(out_buf_frames),
            input_engine_latency_ms: frames_ms(in_eng_frames),
            input_buffer_latency_ms: frames_ms(in_buf_frames),
            drift_ring_latency_ms: frames_ms(drift_ring_frames),
            drift_compensation_active: drift_comp_active,
        }
    }

    fn get_config(&self) -> DriverConfig {
        self.state
            .lock()
            .map(|s| s.stored_config.clone())
            .unwrap_or_else(|_| load_config())
    }

    fn list_devices(&self) -> Result<Vec<EndpointInfo>, String> {
        enumerate_endpoints()
    }

    fn apply_config(&self, stored_config: DriverConfig) -> Result<(), String> {
        save_config_to(&self.config_save_path, &stored_config)
            .map_err(|err| format!("Failed to save config: {err}"))?;

        let (effective_config, active_profile) =
            stored_config.resolve_for_host(self.host_name.as_deref());

        let (asio_message_cb, is_streaming, effective_changed) = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| "Driver state lock poisoned".to_string())?;
            let changed = state.config != effective_config;
            state.stored_config = stored_config;
            state.config = effective_config.clone();
            state.active_profile = active_profile;
            let cb = state.callbacks.and_then(|c| c.asio_message);
            let streaming = state.engine.is_some();
            if changed && streaming {
                state.profile_needs_refresh = true;
            }
            (cb, streaming, changed)
        };

        if !effective_changed {
            return Ok(());
        }

        // If not currently streaming, refresh device profiles immediately so status reflects changes.
        if !is_streaming {
            refresh_profiles_unlocked(&self.state, &self.telemetry, &self.hotplug);
        }

        // Request an ASIO reset from the host DAW OUTSIDE the mutex so it can safely re-init us.
        if let Some(msg_cb) = asio_message_cb {
            send_host_reset_request(msg_cb);
        }

        Ok(())
    }

    fn telemetry_sample(&self) -> TelemetrySample {
        TelemetrySample {
            peak_in: self.telemetry.peak_in(),
            peak_out: self.telemetry.peak_out(),
            ring_fill_ratio: self.telemetry.ring_fill_ratio(),
            drift_ppm: self.telemetry.drift_ppm(),
            ring_target_ratio: self.telemetry.ring_target_ratio(),
        }
    }

    fn reset_xruns(&self) {
        self.telemetry.reset_xruns();
    }
}

fn refresh_profiles_unlocked(
    state_lock: &Arc<Mutex<DriverState>>,
    telemetry: &Arc<SharedTelemetry>,
    hotplug: &Arc<Mutex<Option<HotplugWatcher>>>,
) {
    let effective_config = match state_lock.lock() {
        Ok(s) => s.config.clone(),
        Err(_) => return,
    };

    telemetry.set_runtime_mode(None);
    telemetry.set_fallback_reason(None);
    telemetry.active_sample_rate.store(0, Ordering::Release);

    let render_res = probe_render_device(&effective_config);
    let capture_res = probe_capture_device(&effective_config);

    let watched = {
        let Ok(mut state) = state_lock.lock() else {
            return;
        };
        state.profile_needs_refresh = false;
        if let Ok(profile) = render_res {
            state.sample_rate = profile.sample_rate as f64;
            state.buffer_size = profile.preferred_period_frames as i32;
            telemetry
                .actual_period_frames
                .store(profile.preferred_period_frames, Ordering::Release);
            telemetry
                .output_engine_latency_frames
                .store(profile.stream_latency_frames, Ordering::Release);
            telemetry
                .output_buffer_latency_frames
                .store(profile.preferred_period_frames, Ordering::Release);
            telemetry.output_latency_frames.store(
                profile.stream_latency_frames + profile.preferred_period_frames,
                Ordering::Release,
            );
            state.render_profile = Some(profile);
        }
        match capture_res {
            Ok(Some(cap)) => {
                let asio_frames = state.buffer_size.max(1) as u32;
                let brk = expected_input_latency_breakdown(&effective_config, asio_frames, &cap);
                telemetry
                    .input_engine_latency_frames
                    .store(brk.engine_frames, Ordering::Release);
                telemetry
                    .input_buffer_latency_frames
                    .store(brk.buffer_frames, Ordering::Release);
                telemetry
                    .drift_ring_latency_frames
                    .store(brk.drift_ring_frames, Ordering::Release);
                telemetry
                    .input_latency_frames
                    .store(brk.total_frames, Ordering::Release);
                telemetry
                    .drift_compensation_active
                    .store(effective_config.drift_compensation, Ordering::Release);
                state.capture_profile = Some(cap);
            }
            Ok(None) | Err(_) => {
                telemetry.input_latency_frames.store(0, Ordering::Release);
                telemetry
                    .input_engine_latency_frames
                    .store(0, Ordering::Release);
                telemetry
                    .input_buffer_latency_frames
                    .store(0, Ordering::Release);
                telemetry
                    .drift_ring_latency_frames
                    .store(0, Ordering::Release);
                telemetry
                    .drift_compensation_active
                    .store(false, Ordering::Release);
                state.capture_profile = None;
            }
        }
        state.watched_endpoints()
    };

    if let Ok(hp) = hotplug.lock()
        && let Some(watcher) = hp.as_ref()
    {
        watcher.update_endpoints(watched);
    }
}

#[repr(C)]
pub struct DryPathAsioDriver {
    pub lp_vtbl: *const IAsioVtbl,
    ref_count: AtomicU32,
    telemetry: Arc<SharedTelemetry>,
    state: Arc<Mutex<DriverState>>,
    ipc_server: Mutex<Option<IpcServer>>,
    hotplug: Arc<Mutex<Option<HotplugWatcher>>>,
}

impl Drop for DryPathAsioDriver {
    fn drop(&mut self) {
        // Stop IPC server first so no background client thread can touch driver state after drop.
        if let Ok(mut guard) = self.ipc_server.lock()
            && let Some(mut srv) = guard.take()
        {
            srv.stop();
        }
        // Stop hot-plug watcher next so no debounced `kAsioResetRequest` can fire during teardown.
        if let Ok(mut guard) = self.hotplug.lock()
            && let Some(mut watcher) = guard.take()
        {
            watcher.stop();
        }
        // Always stop and join audio threads before channel buffers are dropped.
        let engine = self
            .state
            .lock()
            .ok()
            .and_then(|mut s| s.engine.take());
        if let Some(mut eng) = engine {
            eng.stop();
        }
    }
}

static IASIO_VTBL: IAsioVtbl = IAsioVtbl {
    query_interface: asio_query_interface,
    add_ref: asio_add_ref,
    release: asio_release,
    init: asio_init,
    get_driver_name: asio_get_driver_name,
    get_driver_version: asio_get_driver_version,
    get_error_message: asio_get_error_message,
    start: asio_start,
    stop: asio_stop,
    get_channels: asio_get_channels,
    get_latencies: asio_get_latencies,
    get_buffer_size: asio_get_buffer_size,
    can_sample_rate: asio_can_sample_rate,
    get_sample_rate: asio_get_sample_rate,
    set_sample_rate: asio_set_sample_rate,
    get_clock_sources: asio_get_clock_sources,
    set_clock_source: asio_set_clock_source,
    get_sample_position: asio_get_sample_position,
    get_channel_info: asio_get_channel_info,
    create_buffers: asio_create_buffers,
    dispose_buffers: asio_dispose_buffers,
    control_panel: asio_control_panel,
    future: asio_future,
    output_ready: asio_output_ready,
};

impl DryPathAsioDriver {
    pub fn new_raw() -> *mut Self {
        increment_object_count();
        Box::into_raw(Box::new(Self {
            lp_vtbl: &IASIO_VTBL,
            ref_count: AtomicU32::new(1),
            telemetry: Arc::new(SharedTelemetry::default()),
            state: Arc::new(Mutex::new(DriverState::new())),
            ipc_server: Mutex::new(None),
            hotplug: Arc::new(Mutex::new(None)),
        }))
    }

    fn ensure_ipc_server_started(&self) {
        let Ok(mut guard) = self.ipc_server.lock() else {
            return;
        };
        if guard.is_some() {
            return;
        }
        let handler = Arc::new(DriverIpcHandler {
            state: Arc::clone(&self.state),
            telemetry: Arc::clone(&self.telemetry),
            hotplug: Arc::clone(&self.hotplug),
            host_name: current_host_process_name(),
            config_save_path: config_path(),
        });
        if let Ok(server) = IpcServer::start(handler) {
            *guard = Some(server);
        }
    }

    fn ensure_hotplug_started(&self, watched: WatchedEndpoints, msg_cb: Option<crate::hotplug::AsioMessageFn>) {
        let Ok(mut guard) = self.hotplug.lock() else {
            return;
        };
        if let Some(watcher) = guard.as_ref() {
            watcher.update_endpoints(watched);
            watcher.set_asio_message_cb(msg_cb);
            return;
        }
        if let Ok(watcher) = HotplugWatcher::start(watched, msg_cb) {
            *guard = Some(watcher);
        }
    }

    fn set_hotplug_callback(&self, msg_cb: Option<crate::hotplug::AsioMessageFn>) {
        if let Ok(guard) = self.hotplug.lock()
            && let Some(watcher) = guard.as_ref()
        {
            watcher.set_asio_message_cb(msg_cb);
        }
    }

    fn hotplug_reset_trigger(&self) -> Option<ResetTrigger> {
        self.hotplug
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(HotplugWatcher::reset_trigger))
    }

    #[inline]
    unsafe fn from_ptr<'a>(this: *mut c_void) -> Option<&'a Self> {
        if this.is_null() {
            None
        } else {
            Some(unsafe { &*(this as *const Self) })
        }
    }

    /// Stops any running audio engine without holding `self.state` during thread join
    /// (prevents deadlock if the host's `bufferSwitch` calls back into `IASIO`), then
    /// refreshes WASAPI device profiles if a live `ApplyConfig` updated the active config.
    fn stop_engine_unlocked(&self) {
        let engine = self
            .state
            .lock()
            .ok()
            .and_then(|mut state| state.engine.take());
        if let Some(mut eng) = engine {
            eng.stop();
        }
        let needs_refresh = self
            .state
            .lock()
            .map(|s| s.profile_needs_refresh)
            .unwrap_or(false);
        if needs_refresh {
            refresh_profiles_unlocked(&self.state, &self.telemetry, &self.hotplug);
        }
    }
}

unsafe extern "system" fn asio_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    ppv_object: *mut *mut c_void,
) -> HRESULT {
    ffi_guard(E_FAIL, || {
        if ppv_object.is_null() {
            return E_POINTER;
        }
        unsafe {
            *ppv_object = std::ptr::null_mut();
        }
        if this.is_null() || riid.is_null() {
            return E_POINTER;
        }
        let iid = unsafe { *riid };
        // Steinberg ASIO hosts pass the driver's own CLSID as `riid` in `CoCreateInstance`.
        if iid == IID_IUNKNOWN || iid == CLSID_DRYPATH_AUDIO {
            unsafe {
                asio_add_ref(this);
                *ppv_object = this;
            }
            S_OK
        } else {
            E_NOINTERFACE
        }
    })
}

unsafe extern "system" fn asio_add_ref(this: *mut c_void) -> u32 {
    ffi_guard(0, || {
        let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) }) else {
            return 0;
        };
        driver.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    })
}

unsafe extern "system" fn asio_release(this: *mut c_void) -> u32 {
    ffi_guard(0, || {
        let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) }) else {
            return 0;
        };
        let prev = driver.ref_count.fetch_sub(1, Ordering::Release);
        let remaining = prev.saturating_sub(1);
        if remaining == 0 {
            std::sync::atomic::fence(Ordering::Acquire);
            unsafe {
                drop(Box::from_raw(this as *mut DryPathAsioDriver));
            }
            decrement_object_count();
        }
        remaining
    })
}

/// If `DryPathPanel.exe` is currently playing a direct-WASAPI Test Tone, signals it to stop
/// immediately and waits briefly for its WASAPI handles to drop so the ASIO host can acquire
/// Exclusive mode cleanly without hitting `AUDCLNT_E_DEVICE_IN_USE`.
///
/// Returns `true` if an active panel Test Tone was signaled.
fn preempt_panel_test_tone() -> bool {
    let stop_w: Vec<u16> = TEST_TONE_STOP_EVENT_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let Ok(stop_ev) = (unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(stop_w.as_ptr())) })
    else {
        return false;
    };
    let _ = unsafe { SetEvent(stop_ev) };
    let _ = unsafe { CloseHandle(stop_ev) };

    let rel_w: Vec<u16> = TEST_TONE_RELEASED_EVENT_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    if let Ok(rel_ev) =
        unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(rel_w.as_ptr())) }
    {
        let _ = unsafe { WaitForSingleObject(rel_ev, 250) };
        let _ = unsafe { CloseHandle(rel_ev) };
    }
    // Brief grace window for Windows' AudioSrv to finalize cross-process Exclusive teardown.
    std::thread::sleep(std::time::Duration::from_millis(25));
    true
}

unsafe extern "system" fn asio_init(this: *mut c_void, sys_handle: *mut c_void) -> AsioBool {
    ffi_guard(ASIO_FALSE, || {
        let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) }) else {
            return ASIO_FALSE;
        };
        driver.stop_engine_unlocked();
        preempt_panel_test_tone();

        let host_name = driver
            .state
            .lock()
            .ok()
            .and_then(|s| s.host_name.clone())
            .or_else(current_host_process_name);
        let stored_config = load_config();
        let (config, active_profile) = stored_config.resolve_for_host(host_name.as_deref());
        let render_res = probe_render_device(&config);
        let capture_res = probe_capture_device(&config);

        driver.telemetry.set_runtime_mode(None);
        driver.telemetry.set_fallback_reason(None);
        driver.telemetry.active_sample_rate.store(0, Ordering::Release);

        let Ok(mut state) = driver.state.lock() else {
            return ASIO_FALSE;
        };
        state.host_name = host_name;
        state.stored_config = stored_config;
        state.config = config;
        state.active_profile = active_profile;
        state.profile_needs_refresh = false;
        state.sys_handle = sys_handle as usize;

        match render_res {
            Ok(render_profile) => {
                state.sample_rate = render_profile.sample_rate as f64;
                state.buffer_size = render_profile.preferred_period_frames as i32;
                driver
                    .telemetry
                    .actual_period_frames
                    .store(render_profile.preferred_period_frames, Ordering::Release);
                driver
                    .telemetry
                    .output_engine_latency_frames
                    .store(render_profile.stream_latency_frames, Ordering::Release);
                driver
                    .telemetry
                    .output_buffer_latency_frames
                    .store(render_profile.preferred_period_frames, Ordering::Release);
                driver.telemetry.output_latency_frames.store(
                    render_profile.stream_latency_frames + render_profile.preferred_period_frames,
                    Ordering::Release,
                );
                state.render_profile = Some(render_profile);
            }
            Err(err) => {
                state.initialized = false;
                state.tray_host = None;
                state.set_error(err);
                return ASIO_FALSE;
            }
        }

        match capture_res {
            Ok(Some(cap_profile)) => {
                let asio_frames = state.buffer_size.max(1) as u32;
                let brk =
                    expected_input_latency_breakdown(&state.config, asio_frames, &cap_profile);
                driver
                    .telemetry
                    .input_engine_latency_frames
                    .store(brk.engine_frames, Ordering::Release);
                driver
                    .telemetry
                    .input_buffer_latency_frames
                    .store(brk.buffer_frames, Ordering::Release);
                driver
                    .telemetry
                    .drift_ring_latency_frames
                    .store(brk.drift_ring_frames, Ordering::Release);
                driver
                    .telemetry
                    .input_latency_frames
                    .store(brk.total_frames, Ordering::Release);
                driver
                    .telemetry
                    .drift_compensation_active
                    .store(state.config.drift_compensation, Ordering::Release);
                state.capture_profile = Some(cap_profile);
            }
            Ok(None) => {
                driver.telemetry.input_latency_frames.store(0, Ordering::Release);
                driver
                    .telemetry
                    .input_engine_latency_frames
                    .store(0, Ordering::Release);
                driver
                    .telemetry
                    .input_buffer_latency_frames
                    .store(0, Ordering::Release);
                driver
                    .telemetry
                    .drift_ring_latency_frames
                    .store(0, Ordering::Release);
                driver
                    .telemetry
                    .drift_compensation_active
                    .store(false, Ordering::Release);
                state.capture_profile = None;
            }
            Err(err) => {
                // Non-fatal: disable capture if configured input device is unavailable, still allow playback.
                driver.telemetry.input_latency_frames.store(0, Ordering::Release);
                driver
                    .telemetry
                    .input_engine_latency_frames
                    .store(0, Ordering::Release);
                driver
                    .telemetry
                    .input_buffer_latency_frames
                    .store(0, Ordering::Release);
                driver
                    .telemetry
                    .drift_ring_latency_frames
                    .store(0, Ordering::Release);
                driver
                    .telemetry
                    .drift_compensation_active
                    .store(false, Ordering::Release);
                state.capture_profile = None;
                state.set_error(format!("Capture disabled: {err}"));
            }
        }

        state.initialized = true;
        if state.tray_host.is_none()
            && let Ok(host) = drypath_common::tray::TrayHost::new()
        {
            state.tray_host = Some(host);
            if !launch_tray() {
                state.tray_host = None;
            }
        }
        let watched = state.watched_endpoints();
        let msg_cb = state.callbacks.and_then(|c| c.asio_message);
        drop(state);
        driver.ensure_hotplug_started(watched, msg_cb);
        driver.ensure_ipc_server_started();
        ASIO_TRUE
    })
}

unsafe extern "system" fn asio_get_driver_name(_this: *mut c_void, name: *mut c_char) {
    ffi_guard((), || {
        if name.is_null() {
            return;
        }
        let dst = unsafe { std::slice::from_raw_parts_mut(name, 32) };
        write_c_string(dst, DRIVER_NAME);
    })
}

unsafe extern "system" fn asio_get_driver_version(_this: *mut c_void) -> i32 {
    ffi_guard(0, || DRIVER_VERSION)
}

unsafe extern "system" fn asio_get_error_message(this: *mut c_void, string: *mut c_char) {
    ffi_guard((), || {
        if string.is_null() {
            return;
        }
        let dst = unsafe { std::slice::from_raw_parts_mut(string, 124) };
        let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) }) else {
            write_c_string(dst, "Null driver pointer");
            return;
        };
        let Ok(state) = driver.state.lock() else {
            write_c_string(dst, "Internal driver lock poisoned");
            return;
        };
        write_c_string(dst, &state.last_error);
    })
}

unsafe extern "system" fn asio_start(this: *mut c_void) -> AsioError {
    ffi_guard(ASE_INVALID_MODE, || {
        let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) }) else {
            return ASE_INVALID_PARAMETER;
        };
        driver.stop_engine_unlocked();

        let start_params = {
            let Ok(mut state) = driver.state.lock() else {
                return ASE_INVALID_MODE;
            };
            if !state.initialized || state.channels.is_empty() {
                state.set_error("Buffers must be created before calling start()");
                return ASE_INVALID_MODE;
            }
            let Some(callbacks) = state.callbacks else {
                state.set_error("Missing ASIO host callbacks");
                return ASE_INVALID_MODE;
            };
            let Some(render_profile) = &state.render_profile else {
                state.set_error("No WASAPI render device available");
                return ASE_NOT_PRESENT;
            };
            let output_device_id = Some(render_profile.device_id.clone());
            let output_channels = render_profile.channels;
            let render_mode = render_profile.negotiated_mode;
            let forced_fallback_reason = render_profile.fallback_reason;
            let is_loopback_input =
                parse_input_source(state.config.input_device_id.as_deref()).is_loopback();
            let input_device_id = state.capture_profile.as_ref().map(|p| {
                if is_loopback_input {
                    format_loopback_input_id(Some(&p.device_id))
                } else {
                    p.device_id.clone()
                }
            });
            let input_channels = state
                .capture_profile
                .as_ref()
                .map(|p| p.channels)
                .unwrap_or(0);

            let bindings: Vec<ChannelBinding> = state
                .channels
                .iter_mut()
                .map(|c| ChannelBinding {
                    is_input: c.is_input,
                    channel_num: c.channel_num as usize,
                    buffers: [
                        c.double_buffers[0].as_mut_ptr(),
                        c.double_buffers[1].as_mut_ptr(),
                    ],
                })
                .collect();

            EngineStartParams {
                mode: render_mode,
                output_device_id,
                input_device_id,
                sample_rate: state.sample_rate.round() as u32,
                asio_buffer_frames: state.buffer_size as u32,
                asio_sample_type: state.config.sample_type,
                output_channels,
                input_channels,
                drift_compensation: state.config.drift_compensation,
                auto_release_exclusive: state.config.auto_release_exclusive,
                auto_release_idle_ms: state.config.auto_release_idle_ms,
                exclusive_fallback_to_shared: state.config.exclusive_fallback_to_shared,
                forced_fallback_reason,
                bindings,
                callbacks,
                telemetry: Arc::clone(&driver.telemetry),
                reset_trigger: driver.hotplug_reset_trigger(),
            }
        };

        // Ensure any in-panel Test Tone started while idle releases WASAPI before we open it.
        let preempted_tone = preempt_panel_test_tone();

        // Start audio threads outside the mutex so host callbacks never contend with `state`.
        let start_res = AudioEngine::start(start_params);
        let _ = preempted_tone;
        match start_res {
            Ok(engine) => {
                if let Ok(mut state) = driver.state.lock() {
                    state.engine = Some(engine);
                    state.last_error.clear();
                    ASE_OK
                } else {
                    ASE_INVALID_MODE
                }
            }
            Err(err) => {
                if let Ok(mut state) = driver.state.lock() {
                    state.set_error(err);
                }
                ASE_HW_MALFUNCTION
            }
        }
    })
}

unsafe extern "system" fn asio_stop(this: *mut c_void) -> AsioError {
    ffi_guard(ASE_INVALID_MODE, || {
        let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) }) else {
            return ASE_INVALID_PARAMETER;
        };
        driver.stop_engine_unlocked();
        ASE_OK
    })
}

unsafe extern "system" fn asio_get_channels(
    this: *mut c_void,
    num_input_channels: *mut i32,
    num_output_channels: *mut i32,
) -> AsioError {
    ffi_guard(ASE_INVALID_MODE, || {
        if num_input_channels.is_null() || num_output_channels.is_null() {
            return ASE_INVALID_PARAMETER;
        }
        let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) }) else {
            return ASE_INVALID_PARAMETER;
        };
        let Ok(state) = driver.state.lock() else {
            return ASE_INVALID_MODE;
        };
        if !state.initialized {
            return ASE_NOT_PRESENT;
        }
        unsafe {
            *num_input_channels = state.num_inputs();
            *num_output_channels = state.num_outputs();
        }
        ASE_OK
    })
}

unsafe extern "system" fn asio_get_latencies(
    this: *mut c_void,
    input_latency: *mut i32,
    output_latency: *mut i32,
) -> AsioError {
    ffi_guard(ASE_INVALID_MODE, || {
        if input_latency.is_null() || output_latency.is_null() {
            return ASE_INVALID_PARAMETER;
        }
        let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) }) else {
            return ASE_INVALID_PARAMETER;
        };
        let in_lat = driver
            .telemetry
            .input_latency_frames
            .load(Ordering::Acquire) as i32;
        let out_lat = driver
            .telemetry
            .output_latency_frames
            .load(Ordering::Acquire) as i32;
        unsafe {
            *input_latency = in_lat;
            *output_latency = out_lat;
        }
        ASE_OK
    })
}

unsafe extern "system" fn asio_get_buffer_size(
    this: *mut c_void,
    min_size: *mut i32,
    max_size: *mut i32,
    preferred_size: *mut i32,
    granularity: *mut i32,
) -> AsioError {
    ffi_guard(ASE_INVALID_MODE, || {
        if min_size.is_null()
            || max_size.is_null()
            || preferred_size.is_null()
            || granularity.is_null()
        {
            return ASE_INVALID_PARAMETER;
        }
        let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) }) else {
            return ASE_INVALID_PARAMETER;
        };
        let Ok(state) = driver.state.lock() else {
            return ASE_INVALID_MODE;
        };
        if !state.initialized {
            return ASE_NOT_PRESENT;
        }
        let (min, max, pref, gran) = state.buffer_bounds();
        unsafe {
            *min_size = min;
            *max_size = max;
            *preferred_size = pref;
            *granularity = gran;
        }
        ASE_OK
    })
}

unsafe extern "system" fn asio_can_sample_rate(
    this: *mut c_void,
    sample_rate: AsioSampleRate,
) -> AsioError {
    ffi_guard(ASE_INVALID_PARAMETER, || {
        if sample_rate <= 0.0 || !sample_rate.is_finite() {
            return ASE_INVALID_PARAMETER;
        }
        let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) }) else {
            return ASE_INVALID_PARAMETER;
        };
        let (config, device_id, current_rate) = {
            let Ok(state) = driver.state.lock() else {
                return ASE_INVALID_MODE;
            };
            let Some(profile) = &state.render_profile else {
                return ASE_NOT_PRESENT;
            };
            let mut eff_config = state.config.clone();
            eff_config.mode = profile.negotiated_mode;
            (eff_config, profile.device_id.clone(), profile.sample_rate)
        };

        let req_rate = sample_rate.round() as u32;
        if req_rate == current_rate {
            return ASE_OK;
        }
        if can_support_sample_rate(&config, &device_id, req_rate) {
            ASE_OK
        } else {
            ASE_NOT_PRESENT
        }
    })
}

unsafe extern "system" fn asio_get_sample_rate(
    this: *mut c_void,
    sample_rate: *mut AsioSampleRate,
) -> AsioError {
    ffi_guard(ASE_INVALID_MODE, || {
        if sample_rate.is_null() {
            return ASE_INVALID_PARAMETER;
        }
        let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) }) else {
            return ASE_INVALID_PARAMETER;
        };
        let Ok(state) = driver.state.lock() else {
            return ASE_INVALID_MODE;
        };
        if !state.initialized {
            return ASE_NOT_PRESENT;
        }
        unsafe {
            *sample_rate = state.sample_rate;
        }
        ASE_OK
    })
}

unsafe extern "system" fn asio_set_sample_rate(
    this: *mut c_void,
    sample_rate: AsioSampleRate,
) -> AsioError {
    ffi_guard(ASE_INVALID_MODE, || {
        if unsafe { asio_can_sample_rate(this, sample_rate) } != ASE_OK {
            return ASE_NOT_PRESENT;
        }
        let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) }) else {
            return ASE_INVALID_PARAMETER;
        };
        let Ok(mut state) = driver.state.lock() else {
            return ASE_INVALID_MODE;
        };
        state.sample_rate = sample_rate;
        ASE_OK
    })
}

unsafe extern "system" fn asio_get_clock_sources(
    this: *mut c_void,
    clocks: *mut AsioClockSource,
    num_sources: *mut i32,
) -> AsioError {
    ffi_guard(ASE_INVALID_MODE, || {
        if clocks.is_null() || num_sources.is_null() {
            return ASE_INVALID_PARAMETER;
        }
        let capacity = unsafe { *num_sources };
        if capacity <= 0 {
            unsafe {
                *num_sources = 0;
            }
            return ASE_OK;
        }
        let label = unsafe { DryPathAsioDriver::from_ptr(this) }
            .and_then(|d| d.state.lock().ok())
            .map(|s| match s.config.mode {
                AudioMode::Shared => "WASAPI Shared Clock",
                AudioMode::Exclusive => "WASAPI Exclusive Clock",
            })
            .unwrap_or("WASAPI Internal Clock");

        let mut source = AsioClockSource {
            index: 0,
            associated_channel: -1,
            associated_group: -1,
            is_current_source: ASIO_TRUE,
            name: [0; 32],
        };
        write_c_string(&mut source.name, label);
        unsafe {
            clocks.write_unaligned(source);
            *num_sources = 1;
        }
        ASE_OK
    })
}

unsafe extern "system" fn asio_set_clock_source(_this: *mut c_void, reference: i32) -> AsioError {
    ffi_guard(ASE_INVALID_PARAMETER, || {
        if reference == 0 {
            ASE_OK
        } else {
            ASE_INVALID_PARAMETER
        }
    })
}

unsafe extern "system" fn asio_get_sample_position(
    this: *mut c_void,
    s_pos: *mut AsioSamples,
    t_stamp: *mut AsioTimeStamp,
) -> AsioError {
    ffi_guard(ASE_INVALID_MODE, || {
        if s_pos.is_null() || t_stamp.is_null() {
            return ASE_INVALID_PARAMETER;
        }
        let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) }) else {
            return ASE_INVALID_PARAMETER;
        };
        // Lock-free atomic read — safe to invoke directly from the host's real-time audio callback.
        let pos = driver.telemetry.sample_position.load(Ordering::Acquire);
        let ts = driver.telemetry.timestamp_ns.load(Ordering::Acquire);
        unsafe {
            s_pos.write_unaligned(AsioSamples::from_u64(pos));
            t_stamp.write_unaligned(AsioTimeStamp::from_u64(ts));
        }
        ASE_OK
    })
}

unsafe extern "system" fn asio_get_channel_info(
    this: *mut c_void,
    info: *mut AsioChannelInfo,
) -> AsioError {
    ffi_guard(ASE_INVALID_MODE, || {
        if info.is_null() {
            return ASE_INVALID_PARAMETER;
        }
        let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) }) else {
            return ASE_INVALID_PARAMETER;
        };
        let Ok(state) = driver.state.lock() else {
            return ASE_INVALID_MODE;
        };
        if !state.initialized {
            return ASE_NOT_PRESENT;
        }

        let mut ch = unsafe { info.read_unaligned() };
        let is_input = ch.is_input != ASIO_FALSE;
        let max_ch = if is_input {
            state.num_inputs()
        } else {
            state.num_outputs()
        };
        if ch.channel < 0 || ch.channel >= max_ch {
            return ASE_INVALID_PARAMETER;
        }

        let is_active = state
            .channels
            .iter()
            .any(|c| c.is_input == is_input && c.channel_num == ch.channel);
        ch.is_active = if is_active { ASIO_TRUE } else { ASIO_FALSE };
        ch.channel_group = 0;
        ch.sample_type = to_asio_sample_type(state.config.sample_type);

        let suffix = match (max_ch, ch.channel) {
            (2, 0) => " (L)",
            (2, 1) => " (R)",
            _ => "",
        };
        let is_loopback_input =
            parse_input_source(state.config.input_device_id.as_deref()).is_loopback();
        let label = if is_input {
            if is_loopback_input {
                format!("Loopback {}{}", ch.channel + 1, suffix)
            } else {
                format!("DryPath In {}{}", ch.channel + 1, suffix)
            }
        } else {
            format!("DryPath Out {}{}", ch.channel + 1, suffix)
        };
        write_c_string(&mut ch.name, &label);
        unsafe {
            info.write_unaligned(ch);
        }
        ASE_OK
    })
}

unsafe extern "system" fn asio_create_buffers(
    this: *mut c_void,
    buffer_infos: *mut AsioBufferInfo,
    num_channels: i32,
    buffer_size: i32,
    callbacks: *mut AsioCallbacks,
) -> AsioError {
    ffi_guard(ASE_INVALID_MODE, || {
        if buffer_infos.is_null() || callbacks.is_null() || num_channels < 0 || buffer_size <= 0 {
            return ASE_INVALID_PARAMETER;
        }
        let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) }) else {
            return ASE_INVALID_PARAMETER;
        };
        // Stop any running audio threads before modifying buffer allocations.
        driver.stop_engine_unlocked();

        let Ok(mut state) = driver.state.lock() else {
            return ASE_INVALID_MODE;
        };
        if !state.initialized {
            return ASE_NOT_PRESENT;
        }
        let (min_sz, max_sz, _, _) = state.buffer_bounds();
        if buffer_size < min_sz || buffer_size > max_sz {
            state.set_error(format!(
                "Requested buffer size {buffer_size} out of range [{min_sz}, {max_sz}]"
            ));
            return ASE_INVALID_PARAMETER;
        }

        state.channels.clear();
        state.buffer_size = buffer_size;
        let parsed_callbacks = unsafe { callbacks.read_unaligned() };
        let msg_cb = parsed_callbacks.asio_message;
        state.callbacks = Some(parsed_callbacks);

        if let Some(profile) = &state.render_profile {
            driver.telemetry.output_latency_frames.store(
                profile.stream_latency_frames + buffer_size as u32,
                Ordering::Release,
            );
        }

        let bytes_per_buffer = (buffer_size as usize) * state.config.sample_type.bytes_per_sample();
        let count = num_channels as usize;
        state.channels.reserve(count);

        for idx in 0..count {
            let info_ptr = unsafe { buffer_infos.add(idx) };
            let mut info = unsafe { info_ptr.read_unaligned() };
            let is_input = info.is_input != ASIO_FALSE;
            let max_ch = if is_input {
                state.num_inputs()
            } else {
                state.num_outputs()
            };
            if info.channel_num < 0 || info.channel_num >= max_ch {
                state.channels.clear();
                return ASE_INVALID_PARAMETER;
            }

            let mut buf0 = vec![0u8; bytes_per_buffer];
            let mut buf1 = vec![0u8; bytes_per_buffer];
            info.buffers = [buf0.as_mut_ptr().cast(), buf1.as_mut_ptr().cast()];
            unsafe {
                info_ptr.write_unaligned(info);
            }

            state.channels.push(AllocatedChannel {
                is_input,
                channel_num: info.channel_num,
                double_buffers: [buf0, buf1],
            });
        }

        drop(state);
        driver.set_hotplug_callback(msg_cb);
        ASE_OK
    })
}

unsafe extern "system" fn asio_dispose_buffers(this: *mut c_void) -> AsioError {
    ffi_guard(ASE_INVALID_MODE, || {
        let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) }) else {
            return ASE_INVALID_PARAMETER;
        };
        // Join audio threads before freeing buffers!
        driver.stop_engine_unlocked();

        let Ok(mut state) = driver.state.lock() else {
            return ASE_INVALID_MODE;
        };
        state.channels.clear();
        state.callbacks = None;
        drop(state);
        driver.set_hotplug_callback(None);
        ASE_OK
    })
}

unsafe extern "system" fn asio_control_panel(this: *mut c_void) -> AsioError {
    ffi_guard(ASE_NOT_PRESENT, || {
        match launch_or_focus_control_panel() {
            Ok(()) => ASE_OK,
            Err(err) => {
                if let Some(driver) = (unsafe { DryPathAsioDriver::from_ptr(this) })
                    && let Ok(mut state) = driver.state.lock()
                {
                    state.set_error(err);
                }
                ASE_NOT_PRESENT
            }
        }
    })
}

unsafe extern "system" fn asio_future(
    _this: *mut c_void,
    _selector: i32,
    _opt: *mut c_void,
) -> AsioError {
    ffi_guard(ASE_INVALID_PARAMETER, || ASE_INVALID_PARAMETER)
}

unsafe extern "system" fn asio_output_ready(_this: *mut c_void) -> AsioError {
    ffi_guard(ASE_NOT_PRESENT, || ASE_NOT_PRESENT)
}

#[cfg(test)]
mod tests {
    use std::ffi::CStr;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use super::*;
    use crate::asio_abi::{ASIOST_FLOAT32_LSB, K_ASIO_RESET_REQUEST, K_ASIO_SELECTOR_SUPPORTED};
    use crate::com::{IID_ICLASS_FACTORY, IClassFactoryVtbl, dll_can_unload_now, dll_get_class_object};

    static CALLBACK_COUNT: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn test_buffer_switch(_idx: i32, _direct: AsioBool) {
        CALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
    }

    #[test]
    fn com_lifecycle_and_live_wasapi_stream_smoke_test() {
        let _audio_guard = crate::wasapi::LIVE_AUDIO_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        CALLBACK_COUNT.store(0, Ordering::Relaxed);

        // 1. Obtain IClassFactory via DllGetClassObject
        let mut factory_raw: *mut c_void = std::ptr::null_mut();
        let hr = unsafe {
            dll_get_class_object(&CLSID_DRYPATH_AUDIO, &IID_ICLASS_FACTORY, &mut factory_raw)
        };
        assert_eq!(hr, S_OK);
        assert!(!factory_raw.is_null());

        // 2. Create IASIO instance using driver CLSID as IID (Steinberg convention)
        let factory_vtbl = unsafe { &**(factory_raw as *const *const IClassFactoryVtbl) };
        let mut driver_raw: *mut c_void = std::ptr::null_mut();
        let hr = unsafe {
            (factory_vtbl.create_instance)(
                factory_raw,
                std::ptr::null_mut(),
                &CLSID_DRYPATH_AUDIO,
                &mut driver_raw,
            )
        };
        assert_eq!(hr, S_OK);
        assert_eq!(unsafe { (factory_vtbl.release)(factory_raw) }, 0);

        // 3. Init & probe real Windows WASAPI endpoint
        let vtbl = unsafe { &**(driver_raw as *const *const IAsioVtbl) };
        let init_ok = unsafe { (vtbl.init)(driver_raw, std::ptr::null_mut()) };

        let mut name_buf = [0 as c_char; 32];
        unsafe { (vtbl.get_driver_name)(driver_raw, name_buf.as_mut_ptr()) };
        let driver_name = unsafe { CStr::from_ptr(name_buf.as_ptr()) }
            .to_str()
            .unwrap();
        assert_eq!(driver_name, DRIVER_NAME);
        assert_eq!(unsafe { (vtbl.get_driver_version)(driver_raw) }, DRIVER_VERSION);

        if init_ok == ASIO_TRUE {
            let (mut ins, mut outs) = (0, 0);
            assert_eq!(
                unsafe { (vtbl.get_channels)(driver_raw, &mut ins, &mut outs) },
                ASE_OK
            );
            assert!(outs >= 1, "expected at least 1 WASAPI output channel");

            let (mut min_s, mut max_s, mut pref_s, mut gran) = (0, 0, 0, 0);
            assert_eq!(
                unsafe {
                    (vtbl.get_buffer_size)(
                        driver_raw,
                        &mut min_s,
                        &mut max_s,
                        &mut pref_s,
                        &mut gran,
                    )
                },
                ASE_OK
            );
            assert!(min_s > 0 && min_s <= pref_s && pref_s <= max_s);

            let mut rate = 0.0;
            assert_eq!(unsafe { (vtbl.get_sample_rate)(driver_raw, &mut rate) }, ASE_OK);
            assert!(rate >= 44_100.0);
            assert_eq!(unsafe { (vtbl.can_sample_rate)(driver_raw, rate) }, ASE_OK);

            let mut ch_info = AsioChannelInfo {
                channel: 0,
                is_input: ASIO_FALSE,
                is_active: ASIO_FALSE,
                channel_group: 0,
                sample_type: 0,
                name: [0; 32],
            };
            assert_eq!(unsafe { (vtbl.get_channel_info)(driver_raw, &mut ch_info) }, ASE_OK);
            let st = ch_info.sample_type;
            assert_eq!(st, ASIOST_FLOAT32_LSB);

            let out_ch = outs.min(2) as usize;
            let mut buffers: Vec<AsioBufferInfo> = (0..out_ch)
                .map(|c| AsioBufferInfo {
                    is_input: ASIO_FALSE,
                    channel_num: c as i32,
                    buffers: [std::ptr::null_mut(); 2],
                })
                .collect();
            let mut callbacks = AsioCallbacks {
                buffer_switch: Some(test_buffer_switch),
                sample_rate_did_change: None,
                asio_message: None,
                buffer_switch_time_info: None,
            };
            assert_eq!(
                unsafe {
                    (vtbl.create_buffers)(
                        driver_raw,
                        buffers.as_mut_ptr(),
                        buffers.len() as i32,
                        pref_s,
                        &mut callbacks,
                    )
                },
                ASE_OK
            );

            let start_err = unsafe { (vtbl.start)(driver_raw) };
            if start_err == ASE_OK {
                let t0 = std::time::Instant::now();
                // Stream silently for ~100ms to confirm live WASAPI event callbacks fire!
                std::thread::sleep(Duration::from_millis(100));

                let (mut in_lat, mut out_lat) = (0, 0);
                assert_eq!(
                    unsafe { (vtbl.get_latencies)(driver_raw, &mut in_lat, &mut out_lat) },
                    ASE_OK
                );
                assert!(out_lat > 0, "expected honest non-zero output latency");

                let (mut s_pos, mut t_stamp) = (AsioSamples::default(), AsioTimeStamp::default());
                assert_eq!(
                    unsafe { (vtbl.get_sample_position)(driver_raw, &mut s_pos, &mut t_stamp) },
                    ASE_OK
                );

                assert_eq!(unsafe { (vtbl.stop)(driver_raw) }, ASE_OK);
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                let cb_count = CALLBACK_COUNT.load(Ordering::Relaxed);
                let drv = unsafe { &*(driver_raw as *const DryPathAsioDriver) };
                let xruns = drv.telemetry.xruns.load(Ordering::Relaxed);
                eprintln!(
                    "Live stream stats: elapsed={elapsed_ms:.1}ms rate={rate} min={min_s} max={max_s} pref={pref_s} gran={gran} in_lat={in_lat} out_lat={out_lat} ({:.2} ms) callbacks={cb_count} samples={} xruns={xruns}",
                    (out_lat as f64) * 1000.0 / rate,
                    s_pos.to_u64()
                );
                assert!(
                    cb_count > 0,
                    "expected at least one real WASAPI bufferSwitch callback during 100ms stream"
                );
                assert!(s_pos.to_u64() > 0, "expected advancing sample position");
            } else {
                let mut err_buf = [0 as c_char; 124];
                unsafe { (vtbl.get_error_message)(driver_raw, err_buf.as_mut_ptr()) };
                let err_str = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
                    .to_string_lossy()
                    .into_owned();
                if err_str.contains("AUDCLNT_E_DEVICE_IN_USE") {
                    eprintln!(
                        "Skipping live WASAPI playback assertion: default device currently locked exclusively by another app ({err_str})"
                    );
                } else {
                    panic!(
                        "IASIO::start() failed with code {start_err}: {err_str} (rate={rate}, min={min_s}, max={max_s}, pref={pref_s}, gran={gran})"
                    );
                }
            }
            assert_eq!(unsafe { (vtbl.dispose_buffers)(driver_raw) }, ASE_OK);

            // Verify live Named Pipe IPC server responds to status & config queries.
            if let Ok(mut ipc) = drypath_common::IpcClient::connect(500) {
                let status = ipc.get_status().expect("IPC get_status");
                assert!(status.active_host.is_some());
                assert!(status.sample_rate >= 44_100);
                let _cfg = ipc.get_config().expect("IPC get_config");
            }
        }

        // 4. Release IASIO and verify DllCanUnloadNow returns S_OK (confirms IPC & audio threads joined)
        assert_eq!(unsafe { (vtbl.release)(driver_raw) }, 0);
        assert_eq!(dll_can_unload_now(), S_OK);
    }

    static RESET_REQUEST_COUNT: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn test_asio_message(
        selector: i32,
        value: i32,
        _message: *mut c_void,
        _opt: *mut f64,
    ) -> i32 {
        if selector == K_ASIO_SELECTOR_SUPPORTED && value == K_ASIO_RESET_REQUEST {
            return 1;
        }
        if selector == K_ASIO_RESET_REQUEST {
            RESET_REQUEST_COUNT.fetch_add(1, Ordering::Relaxed);
            return 1;
        }
        0
    }

    #[test]
    fn ipc_apply_config_persists_and_requests_host_reset() {
        RESET_REQUEST_COUNT.store(0, Ordering::Relaxed);
        let temp_cfg = std::env::temp_dir().join(format!(
            "drypath-driver-test-{}.toml",
            std::process::id()
        ));

        let mut state = DriverState::new();
        state.callbacks = Some(AsioCallbacks {
            buffer_switch: Some(test_buffer_switch),
            sample_rate_did_change: None,
            asio_message: Some(test_asio_message),
            buffer_switch_time_info: None,
        });

        let handler = DriverIpcHandler {
            state: Arc::new(Mutex::new(state)),
            telemetry: Arc::new(SharedTelemetry::default()),
            hotplug: Arc::new(Mutex::new(None)),
            host_name: Some("UnitTestHost.exe".to_string()),
            config_save_path: temp_cfg.clone(),
        };

        let desired = DriverConfig {
            buffer_frames: 256,
            auto_release_idle_ms: 5_000,
            ..Default::default()
        };

        handler
            .apply_config(desired.clone())
            .expect("apply_config should succeed");

        assert_eq!(RESET_REQUEST_COUNT.load(Ordering::Relaxed), 1);
        assert_eq!(handler.get_config(), desired);

        let loaded = drypath_common::config::load_config_from(&temp_cfg).expect("reload saved TOML");
        assert_eq!(loaded, desired);

        let _ = std::fs::remove_file(&temp_cfg);
    }

    #[test]
    fn ipc_apply_config_resolves_per_host_profile() {
        let temp_cfg = std::env::temp_dir().join(format!(
            "drypath-driver-profile-test-{}.toml",
            std::process::id()
        ));

        let state = Arc::new(Mutex::new(DriverState::new()));
        let handler = DriverIpcHandler {
            state: Arc::clone(&state),
            telemetry: Arc::new(SharedTelemetry::default()),
            hotplug: Arc::new(Mutex::new(None)),
            host_name: Some("Melodics.exe".to_string()),
            config_save_path: temp_cfg.clone(),
        };

        let mut stored = DriverConfig {
            mode: AudioMode::Shared,
            buffer_frames: 256,
            input_device_id: Some("mic-global".to_string()),
            ..Default::default()
        };
        stored.host_profiles.insert(
            "melodics.exe".to_string(),
            drypath_common::HostProfileOverride {
                mode: Some(AudioMode::Exclusive),
                buffer_frames: Some(64),
                input_device_id: Some("none".to_string()),
                exclusive_fallback_to_shared: Some(true),
                ..Default::default()
            },
        );

        handler
            .apply_config(stored.clone())
            .expect("apply_config with host profile should succeed");

        // `get_config` returns full persisted config including host_profiles.
        assert_eq!(handler.get_config(), stored);
        // Active driver state resolved the Melodics profile overrides.
        {
            let s = state.lock().unwrap();
            assert_eq!(s.active_profile.as_deref(), Some("melodics.exe"));
            assert_eq!(s.config.mode, AudioMode::Exclusive);
            assert_eq!(s.config.buffer_frames, 64);
            assert_eq!(s.config.input_device_id, None);
            assert!(s.config.exclusive_fallback_to_shared);
        }
        // Status reports the active profile name.
        let status = handler.get_status();
        assert_eq!(status.active_profile.as_deref(), Some("melodics.exe"));

        // Editing an unrelated host's profile persists config.toml without resetting Melodics.
        RESET_REQUEST_COUNT.store(0, Ordering::Relaxed);
        state.lock().unwrap().callbacks = Some(AsioCallbacks {
            buffer_switch: Some(test_buffer_switch),
            sample_rate_did_change: None,
            asio_message: Some(test_asio_message),
            buffer_switch_time_info: None,
        });
        let mut with_other_host = stored.clone();
        with_other_host.host_profiles.insert(
            "REAPER.exe".to_string(),
            drypath_common::HostProfileOverride {
                buffer_frames: Some(512),
                ..Default::default()
            },
        );
        handler
            .apply_config(with_other_host.clone())
            .expect("apply_config for unrelated host should succeed");
        assert_eq!(
            RESET_REQUEST_COUNT.load(Ordering::Relaxed),
            0,
            "editing an unrelated host profile should not disrupt the active host"
        );
        assert_eq!(
            drypath_common::config::load_config_from(&temp_cfg).expect("reload"),
            with_other_host
        );

        let _ = std::fs::remove_file(&temp_cfg);
    }
}
