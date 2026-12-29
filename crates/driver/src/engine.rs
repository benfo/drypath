//! Real-time MMCSS-prioritized WASAPI audio engine for DryPath Audio.
//!
//! Hot-path invariants:
//! - No heap allocations inside the render or capture callbacks.
//! - No `std::sync::Mutex` locks inside the render or capture callbacks.
//! - No file I/O or logging inside the render or capture callbacks.
//! - All channel buffers and ring buffers are pre-allocated prior to starting threads.

use std::ffi::c_void;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use drypath_common::{AudioMode, ExclusiveFallbackReason, SampleType};
use rtrb::{Consumer, Producer, RingBuffer};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AVRT_PRIORITY_CRITICAL, AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
    AvSetMmThreadPriority, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW,
    SetEvent, SetWaitableTimer, TIMER_ALL_ACCESS, WaitForMultipleObjects, WaitForSingleObject,
};
use windows_core::{PCWSTR, w};

use crate::asio_abi::{
    ASIO_TRUE, AsioCallbacks, AsioSamples, AsioTime, AsioTimeCode, AsioTimeInfo, AsioTimeStamp,
    K_ASIO_SELECTOR_SUPPORTED, K_ASIO_SUPPORTS_TIME_INFO,
};
use crate::convert::{
    OutputBlockStats, planar_asio_to_interleaved_wasapi, read_asio_sample, read_wasapi_sample,
    scan_asio_output_peak, write_asio_sample, write_wasapi_sample,
};
use crate::drift::{
    CaptureDriftCompensator, recommended_ring_frames, recommended_target_frames,
};
use crate::hotplug::ResetTrigger;
use crate::wasapi::{
    ActiveRenderStream, ComGuard, OwnedHandle, frames_to_hns, open_capture_stream,
    open_render_stream,
};

const K_SYSTEM_TIME_VALID: u32 = 1;
const K_SAMPLE_POSITION_VALID: u32 = 1 << 1;
const K_SAMPLE_RATE_VALID: u32 = 1 << 2;

#[inline]
fn is_device_invalidated(err: &windows_core::Error) -> bool {
    let code = err.code();
    code == AUDCLNT_E_DEVICE_INVALIDATED || code == AUDCLNT_E_SERVICE_NOT_RUNNING
}

/// Lock-free atomic telemetry shared between the audio threads, `IASIO` queries, and Milestone 3 IPC.
#[derive(Default)]
pub struct SharedTelemetry {
    pub sample_position: AtomicU64,
    pub timestamp_ns: AtomicU64,
    pub xruns: AtomicU64,
    pub peak_in_bits: AtomicU32,
    pub peak_out_bits: AtomicU32,
    pub ring_fill_ratio_bits: AtomicU32,
    pub ring_target_ratio_bits: AtomicU32,
    pub drift_ppm_bits: AtomicU32,
    pub actual_period_frames: AtomicU32,
    pub active_sample_rate: AtomicU32,
    pub input_latency_frames: AtomicU32,
    pub output_latency_frames: AtomicU32,
    pub output_engine_latency_frames: AtomicU32,
    pub output_buffer_latency_frames: AtomicU32,
    pub input_engine_latency_frames: AtomicU32,
    pub input_buffer_latency_frames: AtomicU32,
    pub drift_ring_latency_frames: AtomicU32,
    pub drift_compensation_active: AtomicBool,
    pub exclusive_released_for_idle: AtomicBool,
    pub running: AtomicBool,
    runtime_mode_raw: AtomicU8,
    fallback_reason_raw: AtomicU8,
}

impl SharedTelemetry {
    pub fn reset_xruns(&self) {
        self.xruns.store(0, Ordering::Relaxed);
    }

    pub fn set_peak_out(&self, peak: f32) {
        self.peak_out_bits.store(peak.to_bits(), Ordering::Relaxed);
    }

    pub fn set_peak_in(&self, peak: f32) {
        self.peak_in_bits.store(peak.to_bits(), Ordering::Relaxed);
    }

    pub fn set_ring_fill_ratio(&self, ratio: f32) {
        self.ring_fill_ratio_bits
            .store(ratio.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_ring_target_ratio(&self, ratio: f32) {
        self.ring_target_ratio_bits
            .store(ratio.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_drift_ppm(&self, ppm: f32) {
        let finite = if ppm.is_finite() { ppm } else { 0.0 };
        self.drift_ppm_bits
            .store(finite.to_bits(), Ordering::Relaxed);
    }

    pub fn peak_out(&self) -> f32 {
        f32::from_bits(self.peak_out_bits.load(Ordering::Relaxed))
    }

    pub fn peak_in(&self) -> f32 {
        f32::from_bits(self.peak_in_bits.load(Ordering::Relaxed))
    }

    pub fn ring_fill_ratio(&self) -> f32 {
        f32::from_bits(self.ring_fill_ratio_bits.load(Ordering::Relaxed))
    }

    pub fn ring_target_ratio(&self) -> f32 {
        f32::from_bits(self.ring_target_ratio_bits.load(Ordering::Relaxed))
    }

    pub fn drift_ppm(&self) -> f32 {
        f32::from_bits(self.drift_ppm_bits.load(Ordering::Relaxed))
    }

    pub fn set_runtime_mode(&self, mode: Option<AudioMode>) {
        let code = match mode {
            None => 0,
            Some(AudioMode::Shared) => 1,
            Some(AudioMode::Exclusive) => 2,
        };
        self.runtime_mode_raw.store(code, Ordering::Release);
    }

    pub fn runtime_mode(&self) -> Option<AudioMode> {
        match self.runtime_mode_raw.load(Ordering::Acquire) {
            1 => Some(AudioMode::Shared),
            2 => Some(AudioMode::Exclusive),
            _ => None,
        }
    }

    pub fn set_fallback_reason(&self, reason: Option<ExclusiveFallbackReason>) {
        let code = match reason {
            None => 0,
            Some(ExclusiveFallbackReason::DeviceInUse) => 1,
            Some(ExclusiveFallbackReason::ExclusiveNotAllowed) => 2,
            Some(ExclusiveFallbackReason::LoopbackRequiresShared) => 3,
        };
        self.fallback_reason_raw.store(code, Ordering::Release);
    }

    pub fn fallback_reason(&self) -> Option<ExclusiveFallbackReason> {
        match self.fallback_reason_raw.load(Ordering::Acquire) {
            1 => Some(ExclusiveFallbackReason::DeviceInUse),
            2 => Some(ExclusiveFallbackReason::ExclusiveNotAllowed),
            3 => Some(ExclusiveFallbackReason::LoopbackRequiresShared),
            _ => None,
        }
    }
}

/// Raw double-buffer pointers for one bound ASIO channel.
///
/// Safety: The owning `DriverState` guarantees the backing `Vec<u8>` allocations stay pinned
/// and untouched until `AudioEngine::stop()` has joined all audio threads.
#[derive(Clone, Copy)]
pub struct ChannelBinding {
    pub is_input: bool,
    pub channel_num: usize,
    pub buffers: [*mut u8; 2],
}

unsafe impl Send for ChannelBinding {}

/// Immutable parameters passed to the real-time audio engine when `start()` is invoked.
pub struct EngineStartParams {
    pub mode: AudioMode,
    pub output_device_id: Option<String>,
    pub input_device_id: Option<String>,
    pub sample_rate: u32,
    pub asio_buffer_frames: u32,
    pub asio_sample_type: SampleType,
    pub output_channels: u16,
    pub input_channels: u16,
    pub drift_compensation: bool,
    pub auto_release_exclusive: bool,
    pub auto_release_idle_ms: u32,
    pub exclusive_fallback_to_shared: bool,
    pub forced_fallback_reason: Option<ExclusiveFallbackReason>,
    pub bindings: Vec<ChannelBinding>,
    pub callbacks: AsioCallbacks,
    pub telemetry: Arc<SharedTelemetry>,
    pub reset_trigger: Option<ResetTrigger>,
}

// `AsioCallbacks` holds host C function pointers which are valid to invoke from the audio thread.
unsafe impl Send for EngineStartParams {}

struct MmcssGuard {
    handle: HANDLE,
}

impl MmcssGuard {
    fn pro_audio() -> Self {
        let mut task_index = 0u32;
        let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) }
            .unwrap_or_default();
        if !handle.is_invalid() && !handle.0.is_null() {
            let _ = unsafe { AvSetMmThreadPriority(handle, AVRT_PRIORITY_CRITICAL) };
        }
        Self { handle }
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() && !self.handle.0.is_null() {
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(self.handle);
            }
        }
    }
}

/// Pre-allocated fixed-capacity ring FIFO used only when Exclusive hardware alignment forces
/// a WASAPI buffer size different from the host's ASIO buffer size.
struct InterleavedFifo {
    buf: Vec<f32>,
    read_pos: usize,
    write_pos: usize,
    len: usize,
}

impl InterleavedFifo {
    fn new(capacity_samples: usize) -> Self {
        Self {
            buf: vec![0.0; capacity_samples.max(1)],
            read_pos: 0,
            write_pos: 0,
            len: 0,
        }
    }

    #[inline]
    fn available_frames(&self, channels: usize) -> usize {
        self.len.checked_div(channels).unwrap_or(0)
    }

    #[inline]
    fn clear(&mut self) {
        self.read_pos = 0;
        self.write_pos = 0;
        self.len = 0;
    }

    #[inline]
    fn push(&mut self, sample: f32) {
        let cap = self.buf.len();
        if self.len == cap {
            // Overwrite oldest on overflow (never allocate).
            self.read_pos = (self.read_pos + 1) % cap;
            self.len -= 1;
        }
        self.buf[self.write_pos] = sample;
        self.write_pos = (self.write_pos + 1) % cap;
        self.len += 1;
    }

    #[inline]
    fn pop(&mut self) -> f32 {
        if self.len == 0 {
            return 0.0;
        }
        let sample = self.buf[self.read_pos];
        self.read_pos = (self.read_pos + 1) % self.buf.len();
        self.len -= 1;
        sample
    }
}

fn query_qpc_freq() -> u64 {
    let mut freq = 0i64;
    let _ = unsafe { QueryPerformanceFrequency(&mut freq) };
    (freq.max(1)) as u64
}

#[inline]
fn now_ns(qpc_freq: u64) -> u64 {
    let mut counter = 0i64;
    let _ = unsafe { QueryPerformanceCounter(&mut counter) };
    ((counter.max(0) as u128) * 1_000_000_000 / (qpc_freq as u128)) as u64
}

struct CaptureStartupInfo {
    engine_latency_frames: u32,
    period_frames: u32,
}

struct CaptureRingInput {
    consumer: Consumer<f32>,
    capture_period_frames: usize,
    ring_capacity_frames: usize,
}

/// Active running audio engine owning the MMCSS render (and optional capture) threads.
pub struct AudioEngine {
    stop_event: Arc<OwnedHandle>,
    render_thread: Option<JoinHandle<()>>,
    capture_thread: Option<JoinHandle<()>>,
    telemetry: Arc<SharedTelemetry>,
}

impl AudioEngine {
    /// Starts the WASAPI render (and optional capture) threads and waits for stream initialization
    /// so errors are reported synchronously to `IASIO::start()`.
    pub fn start(params: EngineStartParams) -> Result<Self, String> {
        let stop_event = Arc::new(OwnedHandle::new_event(true)?);
        let telemetry = Arc::clone(&params.telemetry);

        let has_active_inputs = params.input_device_id.is_some()
            && params.input_channels > 0
            && params.bindings.iter().any(|b| b.is_input);

        let (capture_thread, capture_input) = if has_active_inputs {
            let cap_ch = params.input_channels as usize;
            let ring_frames = recommended_ring_frames(
                params.sample_rate,
                params.asio_buffer_frames as usize,
                params.asio_buffer_frames as usize,
            );
            let (producer, consumer) = RingBuffer::<f32>::new(ring_frames * cap_ch);

            let (cap_tx, cap_rx) = mpsc::sync_channel::<Result<CaptureStartupInfo, String>>(1);
            let cap_stop = Arc::clone(&stop_event);
            let cap_telemetry = Arc::clone(&telemetry);
            let cap_device_id = params.input_device_id.clone();
            let cap_mode = params.mode;
            let cap_rate = params.sample_rate;
            let cap_period = params.asio_buffer_frames;
            let cap_sample_type = params.asio_sample_type;
            let cap_allow_fallback = params.exclusive_fallback_to_shared;
            let cap_reset_trigger = params.reset_trigger.clone();

            let handle = thread::Builder::new()
                .name("drypath-wasapi-capture".to_string())
                .spawn(move || {
                    let _ = panic::catch_unwind(AssertUnwindSafe(|| {
                        capture_thread_main(
                            cap_stop,
                            cap_device_id,
                            cap_mode,
                            cap_rate,
                            cap_period,
                            cap_sample_type,
                            cap_allow_fallback,
                            producer,
                            cap_telemetry,
                            cap_reset_trigger,
                            cap_tx,
                        );
                    }));
                })
                .map_err(|e| format!("Failed to spawn capture thread: {e}"))?;

            let cap_info = match cap_rx.recv() {
                Ok(Ok(info)) => info,
                Ok(Err(err)) => {
                    unsafe {
                        let _ = SetEvent(stop_event.raw());
                    }
                    let _ = handle.join();
                    return Err(err);
                }
                Err(_) => {
                    unsafe {
                        let _ = SetEvent(stop_event.raw());
                    }
                    let _ = handle.join();
                    return Err("Capture thread exited unexpectedly during startup".to_string());
                }
            };
            let drift_target_frames = if params.drift_compensation {
                recommended_target_frames(
                    params.asio_buffer_frames as usize,
                    cap_info.period_frames as usize,
                    ring_frames,
                ) as u32
            } else {
                0
            };
            let target_ratio = (drift_target_frames as f32) / (ring_frames.max(1) as f32);
            telemetry
                .input_engine_latency_frames
                .store(cap_info.engine_latency_frames, Ordering::Release);
            telemetry
                .input_buffer_latency_frames
                .store(cap_info.period_frames, Ordering::Release);
            telemetry
                .drift_ring_latency_frames
                .store(drift_target_frames, Ordering::Release);
            telemetry.input_latency_frames.store(
                cap_info
                    .engine_latency_frames
                    .saturating_add(cap_info.period_frames)
                    .saturating_add(drift_target_frames),
                Ordering::Release,
            );
            telemetry.set_ring_target_ratio(target_ratio);
            telemetry
                .drift_compensation_active
                .store(params.drift_compensation, Ordering::Release);

            (
                Some(handle),
                Some(CaptureRingInput {
                    consumer,
                    capture_period_frames: cap_info.period_frames as usize,
                    ring_capacity_frames: ring_frames,
                }),
            )
        } else {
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
            telemetry.set_ring_target_ratio(0.0);
            telemetry.set_drift_ppm(0.0);
            telemetry
                .drift_compensation_active
                .store(false, Ordering::Release);
            (None, None)
        };

        let (tx, rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let render_stop = Arc::clone(&stop_event);
        let render_handle = thread::Builder::new()
            .name("drypath-wasapi-render".to_string())
            .spawn(move || {
                let _ = panic::catch_unwind(AssertUnwindSafe(|| {
                    render_thread_main(render_stop, params, capture_input, tx);
                }));
            })
            .map_err(|e| format!("Failed to spawn render thread: {e}"))?;

        match rx.recv() {
            Ok(Ok(())) => {
                telemetry.running.store(true, Ordering::Release);
                Ok(Self {
                    stop_event,
                    render_thread: Some(render_handle),
                    capture_thread,
                    telemetry,
                })
            }
            Ok(Err(err)) => {
                unsafe {
                    let _ = SetEvent(stop_event.raw());
                }
                let _ = render_handle.join();
                if let Some(ch) = capture_thread {
                    let _ = ch.join();
                }
                Err(err)
            }
            Err(_) => {
                unsafe {
                    let _ = SetEvent(stop_event.raw());
                }
                let _ = render_handle.join();
                if let Some(ch) = capture_thread {
                    let _ = ch.join();
                }
                Err("Render thread exited unexpectedly during startup".to_string())
            }
        }
    }

    /// Signals audio threads to stop, joins them cleanly, and releases all WASAPI handles
    /// (including immediately releasing any Exclusive Mode device lock).
    pub fn stop(&mut self) {
        self.telemetry.running.store(false, Ordering::Release);
        unsafe {
            let _ = SetEvent(self.stop_event.raw());
        }
        if let Some(handle) = self.render_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.capture_thread.take() {
            let _ = handle.join();
        }
        self.telemetry.set_peak_out(0.0);
        self.telemetry.set_peak_in(0.0);
        self.telemetry.set_ring_fill_ratio(0.0);
        self.telemetry.set_ring_target_ratio(0.0);
        self.telemetry.set_drift_ppm(0.0);
        self.telemetry
            .drift_compensation_active
            .store(false, Ordering::Release);
        self.telemetry
            .exclusive_released_for_idle
            .store(false, Ordering::Release);
        self.telemetry.set_runtime_mode(None);
        self.telemetry.set_fallback_reason(None);
        self.telemetry.active_sample_rate.store(0, Ordering::Release);
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_thread_main(
    stop_event: Arc<OwnedHandle>,
    device_id: Option<String>,
    mode: AudioMode,
    sample_rate: u32,
    desired_period_frames: u32,
    sample_type: SampleType,
    allow_exclusive_fallback: bool,
    mut producer: Producer<f32>,
    telemetry: Arc<SharedTelemetry>,
    reset_trigger: Option<ResetTrigger>,
    startup_tx: mpsc::SyncSender<Result<CaptureStartupInfo, String>>,
) {
    let Ok(_com) = ComGuard::new_mta() else {
        let _ = startup_tx.send(Err("Capture thread CoInitializeEx failed".to_string()));
        return;
    };
    let _mmcss = MmcssGuard::pro_audio();

    let stream = match open_capture_stream(
        device_id.as_deref(),
        mode,
        sample_rate,
        desired_period_frames,
        sample_type,
        allow_exclusive_fallback,
    ) {
        Ok(s) => s,
        Err(err) => {
            let _ = startup_tx.send(Err(err));
            return;
        }
    };

    if let Err(e) = unsafe { stream.audio_client.Start() } {
        let _ = startup_tx.send(Err(format!("Capture IAudioClient::Start failed: {e}")));
        return;
    }

    let _ = startup_tx.send(Ok(CaptureStartupInfo {
        engine_latency_frames: stream.stream_latency_frames,
        period_frames: stream.period_frames,
    }));

    let channels = stream.channels as usize;
    let bps = stream.format.bytes_per_sample();
    let timer = stream.event.is_none().then(HighResTimer::new);
    let poll_hns = frames_to_hns((stream.period_frames / 2).max(32), stream.sample_rate);

    'capture_loop: loop {
        if let Some(ref ka) = stream.keepalive {
            ka.pump_silence();
        }

        if let Some(ref ev) = stream.event {
            let handles = [stop_event.raw(), ev.raw()];
            let wait = unsafe { WaitForMultipleObjects(&handles, false, 200) };
            if wait == WAIT_OBJECT_0 {
                break;
            }
            if wait
                != WAIT_OBJECT_0
                    .0
                    .checked_add(1)
                    .map(windows::Win32::Foundation::WAIT_EVENT)
                    .unwrap_or(WAIT_TIMEOUT)
                && wait != WAIT_TIMEOUT
            {
                break;
            }
        } else if let Some(ref t) = timer {
            if t.wait_or_stop(&stop_event, poll_hns) {
                break;
            }
        } else {
            break;
        }

        loop {
            let packet_len = match unsafe { stream.capture_client.GetNextPacketSize() } {
                Ok(n) if n > 0 => n,
                Ok(_) => break,
                Err(e) => {
                    if is_device_invalidated(&e) {
                        if let Some(trigger) = &reset_trigger {
                            trigger.notify();
                        }
                        break 'capture_loop;
                    }
                    break;
                }
            };

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut frames_read = 0u32;
            let mut flags = 0u32;
            if let Err(e) = unsafe {
                stream.capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut frames_read,
                    &mut flags,
                    None,
                    None,
                )
            } {
                if is_device_invalidated(&e) {
                    if let Some(trigger) = &reset_trigger {
                        trigger.notify();
                    }
                    break 'capture_loop;
                }
                break;
            }

            let is_silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null();
            let total_samples = (frames_read as usize) * channels;
            let mut peak = 0.0_f32;

            if let Ok(mut chunk) = producer.write_chunk_uninit(total_samples) {
                let (first, second) = chunk.as_mut_slices();
                let mut idx = 0usize;
                for slice in [first, second] {
                    for slot in slice.iter_mut() {
                        let s = if is_silent {
                            0.0
                        } else {
                            let val = unsafe { read_wasapi_sample(data_ptr.add(idx * bps), stream.format) };
                            let a = val.abs();
                            if a > peak {
                                peak = a;
                            }
                            val
                        };
                        slot.write(s);
                        idx += 1;
                    }
                }
                unsafe { chunk.commit_all() };
            } else {
                telemetry.xruns.fetch_add(1, Ordering::Relaxed);
            }
            telemetry.set_peak_in(peak);

            if let Err(e) = unsafe { stream.capture_client.ReleaseBuffer(frames_read) }
                && is_device_invalidated(&e)
            {
                if let Some(trigger) = &reset_trigger {
                    trigger.notify();
                }
                break 'capture_loop;
            }
            let _ = packet_len;
        }
    }

    let _ = unsafe { stream.audio_client.Stop() };
}

struct HighResTimer {
    handle: HANDLE,
}

impl HighResTimer {
    fn new() -> Self {
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .unwrap_or_default();
        Self { handle }
    }

    /// Waits for `duration_hns` (100ns units) or until `stop_event` is signaled.
    /// Returns `true` if `stop_event` was signaled.
    fn wait_or_stop(&self, stop_event: &OwnedHandle, duration_hns: i64) -> bool {
        let clamped_hns = duration_hns.max(1_000); // >= 0.1 ms
        if !self.handle.is_invalid() && !self.handle.0.is_null() {
            let due_time = -clamped_hns;
            if unsafe { SetWaitableTimer(self.handle, &due_time, 0, None, None, false) }.is_ok() {
                let handles = [stop_event.raw(), self.handle];
                let wait = unsafe { WaitForMultipleObjects(&handles, false, 100) };
                return wait == WAIT_OBJECT_0;
            }
        }
        let ms = ((clamped_hns + 9_999) / 10_000).clamp(1, 50) as u32;
        unsafe { WaitForSingleObject(stop_event.raw(), ms) == WAIT_OBJECT_0 }
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        if !self.handle.is_invalid() && !self.handle.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

fn prefill_and_start_render(stream: &ActiveRenderStream) -> Result<u64, String> {
    // Pre-fill ONLY 1 period (not the entire Shared ring buffer) to minimize startup latency.
    let frames = match stream.mode {
        AudioMode::Shared => stream.period_frames.min(stream.buffer_frames),
        AudioMode::Exclusive => stream.buffer_frames,
    };
    let total_bytes =
        (frames as usize) * (stream.channels as usize) * stream.format.bytes_per_sample();
    let mut written = 0u64;
    if let Ok(ptr) = unsafe { stream.render_client.GetBuffer(frames) } {
        unsafe { std::ptr::write_bytes(ptr, 0, total_bytes) };
        unsafe { stream.render_client.ReleaseBuffer(frames, 0) }
            .map_err(|e| format!("Initial ReleaseBuffer failed: {e}"))?;
        written = frames as u64;
    }
    unsafe { stream.audio_client.Start() }
        .map_err(|e| format!("IAudioClient::Start failed: {e}"))?;
    Ok(written)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamStep {
    Continue,
    ReleaseForIdle,
    DeviceInvalidated,
}

/// Pre-allocated state owned exclusively by the real-time render thread.
/// All buffers and lookup tables are initialized in [`RenderContext::new`] before streaming starts.
struct RenderContext {
    params: EngineStartParams,
    sample_rate: u32,
    wasapi_channels: usize,
    in_channels: usize,
    asio_frames: usize,
    out_ptrs: [Vec<*const u8>; 2],
    in_ptrs: [Vec<*mut u8>; 2],
    cb_buffer_switch: Option<unsafe extern "C" fn(i32, i32)>,
    cb_buffer_switch_time_info: Option<
        unsafe extern "C" fn(*mut AsioTime, i32, i32) -> *mut AsioTime,
    >,
    use_time_info: bool,
    capture_consumer: Option<Consumer<f32>>,
    drift_comp: Option<CaptureDriftCompensator>,
    excl_fifo: InterleavedFifo,
    qpc_freq: u64,
    idle_threshold_frames: u64,
    standby_wait_ms: u32,
    double_buf_idx: usize,
    sample_pos: u64,
    written_frames: u64,
    silent_frames: u64,
}

impl RenderContext {
    fn new(
        params: EngineStartParams,
        active_stream: &ActiveRenderStream,
        written_frames: u64,
        capture_input: Option<CaptureRingInput>,
    ) -> Self {
        let sample_rate = active_stream.sample_rate;
        let wasapi_channels = active_stream.channels as usize;
        let asio_frames = params.asio_buffer_frames as usize;
        let in_channels = params.input_channels as usize;

        // Pre-build flat lookup arrays for channel buffer pointers (zero allocations in RT loop).
        let mut out_ptrs: [Vec<*const u8>; 2] = [
            vec![std::ptr::null(); wasapi_channels],
            vec![std::ptr::null(); wasapi_channels],
        ];
        let mut in_ptrs: [Vec<*mut u8>; 2] = [
            vec![std::ptr::null_mut(); in_channels],
            vec![std::ptr::null_mut(); in_channels],
        ];
        for b in &params.bindings {
            if b.is_input {
                if b.channel_num < in_channels {
                    in_ptrs[0][b.channel_num] = b.buffers[0];
                    in_ptrs[1][b.channel_num] = b.buffers[1];
                }
            } else if b.channel_num < wasapi_channels {
                out_ptrs[0][b.channel_num] = b.buffers[0].cast_const();
                out_ptrs[1][b.channel_num] = b.buffers[1].cast_const();
            }
        }

        // Copy function pointers out of packed `AsioCallbacks` before entering the RT loop.
        let cb_buffer_switch = params.callbacks.buffer_switch;
        let cb_asio_message = params.callbacks.asio_message;
        let cb_buffer_switch_time_info = params.callbacks.buffer_switch_time_info;

        let use_time_info = cb_buffer_switch_time_info.is_some()
            && cb_asio_message.is_some_and(|msg| unsafe {
                msg(
                    K_ASIO_SELECTOR_SUPPORTED,
                    K_ASIO_SUPPORTS_TIME_INFO,
                    std::ptr::null_mut::<c_void>(),
                    std::ptr::null_mut(),
                ) == 1
            });

        let (capture_consumer, drift_comp) = match capture_input {
            Some(cap) if in_channels > 0 => {
                let comp = CaptureDriftCompensator::new(
                    in_channels,
                    sample_rate,
                    asio_frames,
                    cap.capture_period_frames,
                    cap.ring_capacity_frames,
                    params.drift_compensation,
                );
                (Some(cap.consumer), Some(comp))
            }
            _ => (None, None),
        };

        let fifo_frames = (asio_frames.max(active_stream.buffer_frames as usize) * 4).max(1024);
        let excl_fifo = InterleavedFifo::new(fifo_frames * wasapi_channels);

        let idle_threshold_frames: u64 = if active_stream.mode == AudioMode::Exclusive
            && params.auto_release_exclusive
            && params.auto_release_idle_ms > 0
        {
            ((sample_rate as u64) * (params.auto_release_idle_ms as u64)) / 1000
        } else {
            u64::MAX
        };
        let standby_wait_ms =
            ((asio_frames as u64 * 1000) / (sample_rate as u64).max(1)).clamp(1, 20) as u32;

        Self {
            params,
            sample_rate,
            wasapi_channels,
            in_channels,
            asio_frames,
            out_ptrs,
            in_ptrs,
            cb_buffer_switch,
            cb_buffer_switch_time_info,
            use_time_info,
            capture_consumer,
            drift_comp,
            excl_fifo,
            qpc_freq: query_qpc_freq(),
            idle_threshold_frames,
            standby_wait_ms,
            double_buf_idx: 0,
            sample_pos: 0,
            written_frames,
            silent_frames: 0,
        }
    }

    /// Populates ASIO input buffers (via drift compensator) and invokes the host's callback.
    fn invoke_host(&mut self, ts_ns: u64) {
        let buf_idx = self.double_buf_idx;
        if self.in_channels > 0
            && let (Some(consumer), Some(comp)) =
                (self.capture_consumer.as_mut(), self.drift_comp.as_mut())
        {
            let sample_type = self.params.asio_sample_type;
            let in_ptrs = &self.in_ptrs[buf_idx];
            let stats = comp.process(consumer, |frame, ch, sample| {
                let ptr = in_ptrs[ch];
                if !ptr.is_null() {
                    unsafe {
                        write_asio_sample(ptr, sample_type, frame, sample);
                    }
                }
            });
            self.params
                .telemetry
                .set_ring_fill_ratio(stats.ring_fill_ratio);
            self.params
                .telemetry
                .set_drift_ppm(((stats.ratio - 1.0) * 1_000_000.0) as f32);
            if stats.xrun {
                self.params.telemetry.xruns.fetch_add(1, Ordering::Relaxed);
            }
        }

        if self.use_time_info {
            if let Some(cb) = self.cb_buffer_switch_time_info {
                let mut asio_time = AsioTime {
                    reserved: [0; 4],
                    time_info: AsioTimeInfo {
                        speed: 1.0,
                        system_time: AsioTimeStamp::from_u64(ts_ns),
                        sample_position: AsioSamples::from_u64(self.sample_pos),
                        sample_rate: self.sample_rate as f64,
                        flags: K_SYSTEM_TIME_VALID | K_SAMPLE_POSITION_VALID | K_SAMPLE_RATE_VALID,
                        reserved: [0; 12],
                    },
                    time_code: AsioTimeCode {
                        speed: 0.0,
                        time_code_samples: AsioSamples::from_u64(0),
                        flags: 0,
                        future: [0; 64],
                    },
                };
                unsafe {
                    let _ = cb(&mut asio_time, buf_idx as i32, ASIO_TRUE);
                }
            }
        } else if let Some(cb) = self.cb_buffer_switch {
            unsafe { cb(buf_idx as i32, ASIO_TRUE) };
        }
    }

    #[inline]
    fn advance_clock(&mut self, ts_ns: u64) {
        self.sample_pos = self.sample_pos.wrapping_add(self.asio_frames as u64);
        self.params
            .telemetry
            .sample_position
            .store(self.sample_pos, Ordering::Release);
        self.params
            .telemetry
            .timestamp_ns
            .store(ts_ns, Ordering::Release);
        self.double_buf_idx ^= 1;
    }

    /// Runs one tick in Exclusive standby mode, re-acquiring the hardware device as soon as the
    /// host outputs non-silent audio.
    fn step_standby(&mut self) -> Option<ActiveRenderStream> {
        let ts_ns = now_ns(self.qpc_freq);
        self.invoke_host(ts_ns);

        let stats = unsafe {
            scan_asio_output_peak(
                &self.out_ptrs[self.double_buf_idx],
                self.params.asio_sample_type,
                self.asio_frames,
            )
        };
        self.params.telemetry.set_peak_out(stats.peak);

        let mut reopened_stream = None;
        if !stats.is_silent
            && let Ok(reopened) = open_render_stream(
                self.params.output_device_id.as_deref(),
                AudioMode::Exclusive,
                self.sample_rate,
                self.params.asio_buffer_frames,
                self.params.asio_sample_type,
                self.params.exclusive_fallback_to_shared,
            )
        {
            let (started, init_written) =
                if reopened.mode == AudioMode::Exclusive
                    && reopened.buffer_frames as usize == self.asio_frames
                {
                    // Write the wake-up block directly as the initial buffer so the attack isn't lost.
                    let mut w = 0u64;
                    if let Ok(dst) =
                        unsafe { reopened.render_client.GetBuffer(reopened.buffer_frames) }
                    {
                        unsafe {
                            planar_asio_to_interleaved_wasapi(
                                &self.out_ptrs[self.double_buf_idx],
                                self.params.asio_sample_type,
                                dst,
                                reopened.format,
                                self.wasapi_channels,
                                self.asio_frames,
                            );
                        }
                        if unsafe {
                            reopened
                                .render_client
                                .ReleaseBuffer(reopened.buffer_frames, 0)
                        }
                        .is_ok()
                        {
                            w = reopened.buffer_frames as u64;
                        }
                    }
                    (unsafe { reopened.audio_client.Start() }.is_ok(), w)
                } else {
                    self.excl_fifo.clear();
                    match prefill_and_start_render(&reopened) {
                        Ok(w) => (true, w),
                        Err(_) => (false, 0),
                    }
                };

            if started {
                self.written_frames = init_written;
                self.silent_frames = 0;
                self.sample_rate = reopened.sample_rate;
                self.params
                    .telemetry
                    .set_runtime_mode(Some(reopened.mode));
                self.params
                    .telemetry
                    .set_fallback_reason(reopened.fallback_reason);
                self.params
                    .telemetry
                    .active_sample_rate
                    .store(reopened.sample_rate, Ordering::Release);
                self.params
                    .telemetry
                    .actual_period_frames
                    .store(reopened.period_frames, Ordering::Release);
                self.params
                    .telemetry
                    .output_engine_latency_frames
                    .store(reopened.stream_latency_frames, Ordering::Release);
                self.params
                    .telemetry
                    .output_buffer_latency_frames
                    .store(reopened.period_frames, Ordering::Release);
                self.params.telemetry.output_latency_frames.store(
                    reopened.stream_latency_frames + reopened.period_frames,
                    Ordering::Release,
                );
                self.params
                    .telemetry
                    .exclusive_released_for_idle
                    .store(false, Ordering::Release);
                reopened_stream = Some(reopened);
            }
        }

        self.advance_clock(ts_ns);
        reopened_stream
    }

    fn render_shared(&mut self, stream: &ActiveRenderStream) -> StreamStep {
        let padding = match unsafe { stream.audio_client.GetCurrentPadding() } {
            Ok(p) => p as usize,
            Err(e) => {
                if is_device_invalidated(&e) {
                    return StreamStep::DeviceInvalidated;
                }
                self.params.telemetry.xruns.fetch_add(1, Ordering::Relaxed);
                return StreamStep::Continue;
            }
        };

        let target_max_padding = shared_target_max_padding(
            stream.period_frames as usize,
            self.asio_frames,
            stream.buffer_frames as usize,
        );
        let mut avail = target_max_padding.saturating_sub(padding);
        let mut block_peak = 0.0_f32;

        while avail >= self.asio_frames {
            let ts_ns = now_ns(self.qpc_freq);
            self.invoke_host(ts_ns);

            match unsafe { stream.render_client.GetBuffer(self.asio_frames as u32) } {
                Ok(dst) => {
                    let stats = unsafe {
                        planar_asio_to_interleaved_wasapi(
                            &self.out_ptrs[self.double_buf_idx],
                            self.params.asio_sample_type,
                            dst,
                            stream.format,
                            self.wasapi_channels,
                            self.asio_frames,
                        )
                    };
                    block_peak = block_peak.max(stats.peak);
                    match unsafe {
                        stream.render_client.ReleaseBuffer(self.asio_frames as u32, 0)
                    } {
                        Ok(()) => {
                            self.written_frames =
                                self.written_frames.saturating_add(self.asio_frames as u64);
                        }
                        Err(e) if is_device_invalidated(&e) => {
                            return StreamStep::DeviceInvalidated;
                        }
                        Err(_) => {
                            self.params.telemetry.xruns.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                Err(e) => {
                    if is_device_invalidated(&e) {
                        return StreamStep::DeviceInvalidated;
                    }
                    self.params.telemetry.xruns.fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }

            self.advance_clock(ts_ns);
            avail -= self.asio_frames;
        }

        self.params.telemetry.set_peak_out(block_peak);
        StreamStep::Continue
    }

    fn render_exclusive(&mut self, stream: &ActiveRenderStream) -> StreamStep {
        let wasapi_frames = stream.buffer_frames as usize;
        let (stats, invalidated) = if wasapi_frames == self.asio_frames {
            self.render_exclusive_direct(stream)
        } else {
            self.render_exclusive_fifo(stream, wasapi_frames)
        };

        if invalidated {
            return StreamStep::DeviceInvalidated;
        }

        if stats.is_silent {
            self.silent_frames = self.silent_frames.saturating_add(wasapi_frames as u64);
            if self.silent_frames >= self.idle_threshold_frames {
                return StreamStep::ReleaseForIdle;
            }
        } else {
            self.silent_frames = 0;
        }
        StreamStep::Continue
    }

    fn render_exclusive_direct(&mut self, stream: &ActiveRenderStream) -> (OutputBlockStats, bool) {
        let ts_ns = now_ns(self.qpc_freq);
        self.invoke_host(ts_ns);

        let mut block_stats = OutputBlockStats {
            peak: 0.0,
            is_silent: true,
        };
        let mut invalidated = false;

        match unsafe { stream.render_client.GetBuffer(stream.buffer_frames) } {
            Ok(dst) => {
                block_stats = unsafe {
                    planar_asio_to_interleaved_wasapi(
                        &self.out_ptrs[self.double_buf_idx],
                        self.params.asio_sample_type,
                        dst,
                        stream.format,
                        self.wasapi_channels,
                        self.asio_frames,
                    )
                };
                match unsafe { stream.render_client.ReleaseBuffer(stream.buffer_frames, 0) } {
                    Ok(()) => {
                        self.written_frames = self
                            .written_frames
                            .saturating_add(stream.buffer_frames as u64);
                    }
                    Err(e) if is_device_invalidated(&e) => invalidated = true,
                    Err(_) => {
                        self.params.telemetry.xruns.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            Err(e) => {
                if is_device_invalidated(&e) {
                    invalidated = true;
                } else {
                    self.params.telemetry.xruns.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        self.params.telemetry.set_peak_out(block_stats.peak);
        self.advance_clock(ts_ns);
        (block_stats, invalidated)
    }

    /// Bridges `wasapi_frames != asio_frames` (forced by Exclusive hardware alignment) through a
    /// pre-allocated interleaved FIFO without allocating in the real-time loop.
    fn render_exclusive_fifo(
        &mut self,
        stream: &ActiveRenderStream,
        wasapi_frames: usize,
    ) -> (OutputBlockStats, bool) {
        let mut block_stats = OutputBlockStats {
            peak: 0.0,
            is_silent: true,
        };
        let mut invalidated = false;

        while self.excl_fifo.available_frames(self.wasapi_channels) < wasapi_frames {
            let ts_ns = now_ns(self.qpc_freq);
            self.invoke_host(ts_ns);
            for frame in 0..self.asio_frames {
                for &ptr in self.out_ptrs[self.double_buf_idx]
                    .iter()
                    .take(self.wasapi_channels)
                {
                    let s = if !ptr.is_null() {
                        unsafe { read_asio_sample(ptr, self.params.asio_sample_type, frame) }
                    } else {
                        0.0
                    };
                    let a = s.abs();
                    if a > block_stats.peak {
                        block_stats.peak = a;
                    }
                    if a >= 1e-6 {
                        block_stats.is_silent = false;
                    }
                    self.excl_fifo.push(s);
                }
            }
            self.advance_clock(ts_ns);
        }

        match unsafe { stream.render_client.GetBuffer(stream.buffer_frames) } {
            Ok(dst) => {
                let bps = stream.format.bytes_per_sample();
                for idx in 0..(wasapi_frames * self.wasapi_channels) {
                    let s = self.excl_fifo.pop();
                    unsafe {
                        write_wasapi_sample(dst.add(idx * bps), stream.format, s);
                    }
                }
                match unsafe { stream.render_client.ReleaseBuffer(stream.buffer_frames, 0) } {
                    Ok(()) => {
                        self.written_frames = self
                            .written_frames
                            .saturating_add(stream.buffer_frames as u64);
                    }
                    Err(e) if is_device_invalidated(&e) => invalidated = true,
                    Err(_) => {
                        self.params.telemetry.xruns.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            Err(e) => {
                if is_device_invalidated(&e) {
                    invalidated = true;
                } else {
                    self.params.telemetry.xruns.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        self.params.telemetry.set_peak_out(block_stats.peak);
        (block_stats, invalidated)
    }
}

fn render_thread_main(
    stop_event: Arc<OwnedHandle>,
    params: EngineStartParams,
    capture_input: Option<CaptureRingInput>,
    startup_tx: mpsc::SyncSender<Result<(), String>>,
) {
    let Ok(_com) = ComGuard::new_mta() else {
        let _ = startup_tx.send(Err("Render thread CoInitializeEx failed".to_string()));
        return;
    };
    let _mmcss = MmcssGuard::pro_audio();

    let active_stream = match open_render_stream(
        params.output_device_id.as_deref(),
        params.mode,
        params.sample_rate,
        params.asio_buffer_frames,
        params.asio_sample_type,
        params.exclusive_fallback_to_shared,
    ) {
        Ok(s) => s,
        Err(err) => {
            let _ = startup_tx.send(Err(err));
            return;
        }
    };

    let written_frames = match prefill_and_start_render(&active_stream) {
        Ok(w) => w,
        Err(err) => {
            let _ = startup_tx.send(Err(err));
            return;
        }
    };
    let high_res_timer = HighResTimer::new();

    let out_latency = active_stream.stream_latency_frames + active_stream.period_frames;
    let fallback_reason = active_stream
        .fallback_reason
        .or(params.forced_fallback_reason);
    params
        .telemetry
        .set_runtime_mode(Some(active_stream.mode));
    params.telemetry.set_fallback_reason(fallback_reason);
    params
        .telemetry
        .active_sample_rate
        .store(active_stream.sample_rate, Ordering::Release);
    params
        .telemetry
        .actual_period_frames
        .store(active_stream.period_frames, Ordering::Release);
    params
        .telemetry
        .output_engine_latency_frames
        .store(active_stream.stream_latency_frames, Ordering::Release);
    params
        .telemetry
        .output_buffer_latency_frames
        .store(active_stream.period_frames, Ordering::Release);
    params
        .telemetry
        .output_latency_frames
        .store(out_latency, Ordering::Release);
    params
        .telemetry
        .exclusive_released_for_idle
        .store(false, Ordering::Release);

    let mut ctx = RenderContext::new(params, &active_stream, written_frames, capture_input);
    let mut stream_opt: Option<ActiveRenderStream> = Some(active_stream);

    // Signal successful stream startup to `IASIO::start()`.
    let _ = startup_tx.send(Ok(()));

    loop {
        // --- STANDBY MODE (Exclusive lock released due to idle silence) ---
        if stream_opt.is_none() {
            let wait = unsafe { WaitForSingleObject(stop_event.raw(), ctx.standby_wait_ms) };
            if wait == WAIT_OBJECT_0 {
                break;
            }
            if let Some(reopened) = ctx.step_standby() {
                stream_opt = Some(reopened);
            }
            continue;
        }

        // --- ACTIVE WASAPI STREAMING ---
        let step = if let Some(stream) = stream_opt.as_ref() {
            // Exclusive Burst Guard: some Realtek/Intel SST drivers fire dozens of spurious
            // `render_event` bursts at startup to stuff a hidden ~100ms kernel FIFO. Pacing
            // against `IAudioClock::GetPosition()` prevents burst stuffing while staying
            // purely event-driven on well-behaved DACs.
            if stream.mode == AudioMode::Exclusive
                && let Some(played) = stream.played_frames()
            {
                if ctx.written_frames < played {
                    ctx.written_frames = played;
                }
                let queued = ctx.written_frames - played;
                let max_queued = stream.buffer_frames as u64;
                if queued > max_queued {
                    let excess_frames = (queued - max_queued) as u32;
                    let wait_hns =
                        frames_to_hns(excess_frames, ctx.sample_rate).clamp(2_500, 100_000);
                    if high_res_timer.wait_or_stop(&stop_event, wait_hns) {
                        break;
                    }
                    continue;
                }
            }

            let handles = [stop_event.raw(), stream.event.raw()];
            let wait = unsafe { WaitForMultipleObjects(&handles, false, 200) };
            if wait == WAIT_OBJECT_0 {
                break;
            }
            if wait == WAIT_TIMEOUT {
                continue;
            }
            if wait.0 != WAIT_OBJECT_0.0 + 1 {
                break;
            }

            match stream.mode {
                AudioMode::Shared => ctx.render_shared(stream),
                AudioMode::Exclusive => ctx.render_exclusive(stream),
            }
        } else {
            StreamStep::Continue
        };

        match step {
            StreamStep::Continue => {}
            StreamStep::DeviceInvalidated => {
                ctx.params.telemetry.running.store(false, Ordering::Release);
                if let Some(trigger) = &ctx.params.reset_trigger {
                    trigger.notify();
                }
                break;
            }
            StreamStep::ReleaseForIdle => {
                if let Some(stream) = stream_opt.take() {
                    let _ = unsafe { stream.audio_client.Stop() };
                    drop(stream);
                }
                ctx.params
                    .telemetry
                    .exclusive_released_for_idle
                    .store(true, Ordering::Release);
            }
        }
    }

    // Cleanly stop and drop the WASAPI stream before thread exit (releases Exclusive lock).
    if let Some(stream) = stream_opt.take() {
        let _ = unsafe { stream.audio_client.Stop() };
    }
}

/// Computes the Shared-mode refill ceiling (`target_max_padding`) in frames.
///
/// Targets **1 period** of steady-state queuing (cutting a full period of delay compared to
/// refilling up to `2 * period_frames`, which double-stuffs on the first wakeup) while keeping
/// half a period of jitter headroom so slightly-early wakeups still write one block without
/// skipping callbacks.
#[inline]
pub(crate) fn shared_target_max_padding(
    period_frames: usize,
    asio_frames: usize,
    buffer_frames: usize,
) -> usize {
    let jitter_headroom = period_frames / 2;
    let one_period_ceiling = period_frames.saturating_add(jitter_headroom);
    let min_for_asio = asio_frames.saturating_add(jitter_headroom);
    one_period_ceiling.max(min_for_asio).min(buffer_frames)
}

#[cfg(test)]
mod tests {
    use super::shared_target_max_padding;

    #[test]
    fn shared_pacing_avoids_double_stuffing_on_wakeup() {
        // 480-frame Shared period with 1056-frame ring:
        // padding == 0 -> avail = 720 -> writes exactly 1 block (480), NOT 2 blocks (960).
        let cap = shared_target_max_padding(480, 480, 1056);
        assert_eq!(cap, 720);
        assert_eq!(cap / 480, 1);

        // Slight early-wakeup jitter (padding == 120): still writes 1 block (avail == 600 >= 480).
        assert!(cap - 120 >= 480);

        // Spurious double-wakeup (padding == 480): skips write (avail == 240 < 480).
        assert!(cap - 480 < 480);
    }

    #[test]
    fn shared_pacing_handles_low_latency_128_and_fallback_mismatches() {
        // Low-latency 128-frame Shared stream (256-frame ring): stays at 1 period.
        let cap_128 = shared_target_max_padding(128, 128, 256);
        assert_eq!(cap_128, 192);
        assert_eq!(cap_128 / 128, 1);

        // Exclusive (128f) -> Shared fallback (480f): writes enough 128f blocks (>= 480f) to feed
        // each 480f Shared engine tick without starving.
        let cap_fb_small = shared_target_max_padding(480, 128, 1056);
        assert_eq!(cap_fb_small, 720);
        assert!((cap_fb_small / 128) * 128 >= 480);

        // Larger ASIO block (256f) over smaller Shared period (128f): guarantees room for 1 ASIO block.
        let cap_fb_large = shared_target_max_padding(128, 256, 512);
        assert_eq!(cap_fb_large, 320);
        assert!(cap_fb_large >= 256);

        // Tight single-period buffer clamps to buffer_frames.
        assert_eq!(shared_target_max_padding(480, 480, 480), 480);
    }
}
