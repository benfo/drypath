//! Direct WASAPI in-panel test tone generator for verifying output routing, channel assignment,
//! and Shared/Exclusive negotiation before launching an ASIO host.

use std::f64::consts::TAU;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use ferric_common::win_com::{
    CoTaskMemBox, ComGuard, create_device_enumerator, get_device_friendly_name,
    try_enable_raw_stream_properties,
};
use ferric_common::{
    AudioMode, DriverConfig, ExclusiveFallbackReason, SampleType, TEST_TONE_RELEASED_EVENT_NAME,
    TEST_TONE_STOP_EVENT_NAME,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, S_OK, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED, AUDCLNT_E_SERVICE_NOT_RUNNING,
    AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    IAudioClient, IAudioClient3, IAudioRenderClient, IMMDevice, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    WAVEFORMATEXTENSIBLE_0, eConsole, eRender,
};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::Win32::System::Threading::{
    CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects,
};
use windows_core::{GUID, Interface, PCWSTR};

const TONE_FREQ_HZ: f64 = 440.0;
/// -18.0 dBFS linear amplitude (`10^(-18/20)`).
const TONE_AMPLITUDE: f32 = 0.125_892_54;
const FADE_DURATION_SECS: f32 = 0.010;
const CHANNEL_RAMP_SECS: f32 = 0.005;

const WAVE_FORMAT_PCM_TAG: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;

const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_values(
    0x0000_0001,
    0x0000,
    0x0010,
    [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
);

const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID = GUID::from_values(
    0x0000_0003,
    0x0000,
    0x0010,
    [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestToneChannel {
    Both,
    Left,
    Right,
}

impl TestToneChannel {
    fn to_u8(self) -> u8 {
        match self {
            TestToneChannel::Both => 0,
            TestToneChannel::Left => 1,
            TestToneChannel::Right => 2,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => TestToneChannel::Left,
            2 => TestToneChannel::Right,
            _ => TestToneChannel::Both,
        }
    }

    fn target_gains(self, channels: usize) -> (f32, f32) {
        if channels <= 1 {
            return (1.0, 0.0);
        }
        match self {
            TestToneChannel::Both => (1.0, 1.0),
            TestToneChannel::Left => (1.0, 0.0),
            TestToneChannel::Right => (0.0, 1.0),
        }
    }
}

/// Snapshot of audio output parameters used to launch the test tone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestToneSettings {
    pub output_device_id: Option<String>,
    pub mode: AudioMode,
    pub sample_rate: u32,
    pub buffer_frames: u32,
    pub sample_type: SampleType,
    pub exclusive_fallback_to_shared: bool,
}

impl TestToneSettings {
    pub fn from_config(cfg: &DriverConfig) -> Self {
        Self {
            output_device_id: cfg.output_device_id.clone(),
            mode: cfg.mode,
            sample_rate: cfg.sample_rate,
            buffer_frames: cfg.buffer_frames,
            sample_type: cfg.sample_type,
            exclusive_fallback_to_shared: cfg.exclusive_fallback_to_shared,
        }
    }
}

/// Negotiated WASAPI parameters reported once the test tone stream starts.
#[derive(Debug, Clone)]
pub struct TestToneInfo {
    pub negotiated_mode: AudioMode,
    pub sample_rate: u32,
    pub period_frames: u32,
    pub fallback_reason: Option<ExclusiveFallbackReason>,
}

impl TestToneInfo {
    pub fn summary_line(&self) -> String {
        let mode_str = match self.negotiated_mode {
            AudioMode::Shared => "Shared",
            AudioMode::Exclusive => "Exclusive",
        };
        let ms = (self.period_frames as f32) * 1000.0 / (self.sample_rate.max(1) as f32);
        let fallback_note = match self.fallback_reason {
            Some(ExclusiveFallbackReason::DeviceInUse) => " (fallback: device busy)",
            Some(ExclusiveFallbackReason::ExclusiveNotAllowed) => " (fallback: Exclusive disabled)",
            Some(ExclusiveFallbackReason::LoopbackRequiresShared) => " (fallback: Loopback Shared)",
            None => "",
        };
        format!(
            "Playing 440 Hz tone · {mode_str}{fallback_note} · {} Hz · {} frames ({ms:.1} ms)",
            self.sample_rate, self.period_frames
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToneSampleFormat {
    Float32,
    Int32,
    Int24In32,
    Int24Packed,
    Int16,
}

impl ToneSampleFormat {
    const fn bytes_per_sample(self) -> usize {
        match self {
            ToneSampleFormat::Float32 | ToneSampleFormat::Int32 | ToneSampleFormat::Int24In32 => 4,
            ToneSampleFormat::Int24Packed => 3,
            ToneSampleFormat::Int16 => 2,
        }
    }
}

struct OwnedEvent(HANDLE);
unsafe impl Send for OwnedEvent {}
unsafe impl Sync for OwnedEvent {}

impl OwnedEvent {
    fn new(manual_reset: bool) -> Result<Self, String> {
        let h = unsafe { CreateEventW(None, manual_reset, false, PCWSTR::null()) }
            .map_err(|e| format!("CreateEventW failed: {e}"))?;
        Ok(Self(h))
    }

    fn new_named(name: &str, manual_reset: bool) -> Result<Self, String> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let h = unsafe { CreateEventW(None, manual_reset, false, PCWSTR(wide.as_ptr())) }
            .map_err(|e| format!("CreateEventW('{name}') failed: {e}"))?;
        let _ = unsafe { ResetEvent(h) };
        Ok(Self(h))
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Pure click-free 440 Hz sine oscillator with fade-in/out and smooth L/R routing transitions.
struct ToneGenerator {
    phase: f64,
    phase_inc: f64,
    master_gain: f32,
    fade_step: f32,
    gain_l: f32,
    gain_r: f32,
    ch_step: f32,
    channels: usize,
}

impl ToneGenerator {
    fn new(sample_rate: u32, channels: usize, initial_channel: TestToneChannel) -> Self {
        let fs = (sample_rate.max(1)) as f64;
        let (gain_l, gain_r) = initial_channel.target_gains(channels);
        Self {
            phase: 0.0,
            phase_inc: TAU * TONE_FREQ_HZ / fs,
            master_gain: 0.0,
            fade_step: 1.0 / ((fs as f32 * FADE_DURATION_SECS).max(1.0)),
            gain_l,
            gain_r,
            ch_step: 1.0 / ((fs as f32 * CHANNEL_RAMP_SECS).max(1.0)),
            channels: channels.max(1),
        }
    }

    /// Generates `frames` interleaved samples into `dst`, returning `(block_peak, fade_out_done)`.
    fn render_interleaved(
        &mut self,
        frames: usize,
        channel: TestToneChannel,
        fading_out: bool,
        mut write_sample: impl FnMut(usize, f32),
    ) -> (f32, bool) {
        let (target_l, target_r) = channel.target_gains(self.channels);
        let mut peak = 0.0_f32;
        let mut idx = 0usize;

        for _ in 0..frames {
            if fading_out {
                self.master_gain = (self.master_gain - self.fade_step).max(0.0);
            } else if self.master_gain < 1.0 {
                self.master_gain = (self.master_gain + self.fade_step).min(1.0);
            }

            self.gain_l = move_toward(self.gain_l, target_l, self.ch_step);
            self.gain_r = move_toward(self.gain_r, target_r, self.ch_step);

            let osc = (self.phase.sin() as f32) * TONE_AMPLITUDE * self.master_gain;
            self.phase += self.phase_inc;
            if self.phase >= TAU {
                self.phase -= TAU;
            }

            for ch in 0..self.channels {
                let s = match ch {
                    0 => osc * self.gain_l,
                    1 => osc * self.gain_r,
                    _ => 0.0,
                };
                let a = s.abs();
                if a > peak {
                    peak = a;
                }
                write_sample(idx, s);
                idx += 1;
            }
        }

        let fade_done = fading_out && self.master_gain <= 1e-6;
        (peak, fade_done)
    }
}

#[inline]
fn move_toward(current: f32, target: f32, step: f32) -> f32 {
    if current < target {
        (current + step).min(target)
    } else if current > target {
        (current - step).max(target)
    } else {
        target
    }
}

struct SharedToneState {
    channel_raw: AtomicU8,
    fade_out: AtomicBool,
    running: AtomicBool,
    peak_bits: AtomicU32,
}

/// Manages a direct WASAPI test tone playback thread owned by `ferric-panel.exe`.
pub struct TestTonePlayer {
    channel: TestToneChannel,
    shared: Arc<SharedToneState>,
    stop_event: Option<Arc<OwnedEvent>>,
    thread: Option<JoinHandle<()>>,
    active_settings: Option<TestToneSettings>,
    info: Option<TestToneInfo>,
    error_rx: Option<mpsc::Receiver<String>>,
}

impl Default for TestTonePlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl TestTonePlayer {
    pub fn new() -> Self {
        Self {
            channel: TestToneChannel::Both,
            shared: Arc::new(SharedToneState {
                channel_raw: AtomicU8::new(TestToneChannel::Both.to_u8()),
                fade_out: AtomicBool::new(false),
                running: AtomicBool::new(false),
                peak_bits: AtomicU32::new(0),
            }),
            stop_event: None,
            thread: None,
            active_settings: None,
            info: None,
            error_rx: None,
        }
    }

    pub fn channel(&self) -> TestToneChannel {
        self.channel
    }

    pub fn set_channel(&mut self, channel: TestToneChannel) {
        self.channel = channel;
        self.shared
            .channel_raw
            .store(channel.to_u8(), Ordering::Relaxed);
    }

    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::Acquire)
    }

    pub fn peak_out(&self) -> f32 {
        if self.is_running() {
            f32::from_bits(self.shared.peak_bits.load(Ordering::Relaxed))
        } else {
            0.0
        }
    }

    pub fn info(&self) -> Option<&TestToneInfo> {
        self.info.as_ref().filter(|_| self.is_running())
    }

    pub fn active_settings(&self) -> Option<&TestToneSettings> {
        self.active_settings.as_ref().filter(|_| self.is_running())
    }

    /// Polls for any asynchronous runtime error (e.g., output device unplugged mid-tone).
    pub fn poll_runtime_error(&mut self) -> Option<String> {
        let err = self.error_rx.as_ref().and_then(|rx| rx.try_recv().ok());
        if err.is_some() || (!self.is_running() && self.thread.is_some()) {
            self.cleanup_finished();
        }
        err
    }

    pub fn start(&mut self, settings: TestToneSettings) -> Result<TestToneInfo, String> {
        self.stop();

        let stop_event = Arc::new(OwnedEvent::new(true)?);
        let shared = Arc::clone(&self.shared);
        shared
            .channel_raw
            .store(self.channel.to_u8(), Ordering::Relaxed);
        shared.fade_out.store(false, Ordering::Release);
        shared.peak_bits.store(0, Ordering::Relaxed);

        let (startup_tx, startup_rx) = mpsc::sync_channel::<Result<TestToneInfo, String>>(1);
        let (err_tx, err_rx) = mpsc::channel::<String>();

        let thread_stop = Arc::clone(&stop_event);
        let thread_settings = settings.clone();
        let handle = thread::Builder::new()
            .name("ferric-panel-test-tone".to_string())
            .spawn(move || {
                tone_thread_main(thread_settings, shared, thread_stop, startup_tx, err_tx);
            })
            .map_err(|e| format!("Failed to spawn test tone thread: {e}"))?;

        match startup_rx.recv() {
            Ok(Ok(info)) => {
                self.shared.running.store(true, Ordering::Release);
                self.stop_event = Some(stop_event);
                self.thread = Some(handle);
                self.active_settings = Some(settings);
                self.info = Some(info.clone());
                self.error_rx = Some(err_rx);
                Ok(info)
            }
            Ok(Err(err)) => {
                unsafe {
                    let _ = SetEvent(stop_event.raw());
                }
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                unsafe {
                    let _ = SetEvent(stop_event.raw());
                }
                let _ = handle.join();
                Err("Test tone thread exited unexpectedly during startup".to_string())
            }
        }
    }

    pub fn stop(&mut self) {
        self.shared.fade_out.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            // Give the audio loop a brief moment to complete the 10 ms fade-out before hard stop.
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(80);
            while self.shared.running.load(Ordering::Acquire)
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
            if let Some(ev) = self.stop_event.as_ref() {
                unsafe {
                    let _ = SetEvent(ev.raw());
                }
            }
            let _ = handle.join();
        }
        self.shared.running.store(false, Ordering::Release);
        self.shared.peak_bits.store(0, Ordering::Relaxed);
        self.stop_event = None;
        self.active_settings = None;
        self.info = None;
        self.error_rx = None;
    }

    fn cleanup_finished(&mut self) {
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        self.shared.running.store(false, Ordering::Release);
        self.shared.peak_bits.store(0, Ordering::Relaxed);
        self.stop_event = None;
        self.active_settings = None;
        self.info = None;
        self.error_rx = None;
    }
}

impl Drop for TestTonePlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn hns_to_frames(hns: i64, sample_rate: u32) -> u32 {
    if hns <= 0 || sample_rate == 0 {
        return 0;
    }
    (((hns as u128) * (sample_rate as u128) + 5_000_000) / 10_000_000) as u32
}

fn frames_to_hns(frames: u32, sample_rate: u32) -> i64 {
    if frames == 0 || sample_rate == 0 {
        return 0;
    }
    ((frames as u128) * 10_000_000).div_ceil(sample_rate as u128) as i64
}

fn align_period_frames(desired: u32, min: u32, max: u32, fundamental: u32) -> u32 {
    let min = min.max(1);
    let max = max.max(min);
    let clamped = desired.clamp(min, max);
    let step = fundamental.max(1);
    let rounded = ((clamped + step / 2) / step) * step;
    rounded.clamp(min, max)
}

fn parse_wave_format(wfx: *const WAVEFORMATEX) -> Result<(ToneSampleFormat, u16, u32), String> {
    if wfx.is_null() {
        return Err("Null WAVEFORMATEX pointer".to_string());
    }
    let base = unsafe { wfx.read_unaligned() };
    let tag = base.wFormatTag;
    let channels = base.nChannels;
    let sample_rate = base.nSamplesPerSec;
    let bits = base.wBitsPerSample;

    let fmt = match tag {
        WAVE_FORMAT_IEEE_FLOAT_TAG if bits == 32 => ToneSampleFormat::Float32,
        WAVE_FORMAT_PCM_TAG => match bits {
            16 => ToneSampleFormat::Int16,
            24 => ToneSampleFormat::Int24Packed,
            32 => ToneSampleFormat::Int32,
            other => return Err(format!("Unsupported PCM bit depth: {other}")),
        },
        WAVE_FORMAT_EXTENSIBLE_TAG => {
            let ext = unsafe { (wfx as *const WAVEFORMATEXTENSIBLE).read_unaligned() };
            let sub = ext.SubFormat;
            let valid_bits = unsafe { ext.Samples.wValidBitsPerSample };
            if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
                ToneSampleFormat::Float32
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
                match (bits, valid_bits) {
                    (16, _) => ToneSampleFormat::Int16,
                    (24, _) => ToneSampleFormat::Int24Packed,
                    (32, 24) => ToneSampleFormat::Int24In32,
                    (32, _) => ToneSampleFormat::Int32,
                    other => {
                        return Err(format!(
                            "Unsupported extensible PCM format: container={} valid={}",
                            other.0, other.1
                        ));
                    }
                }
            } else {
                return Err("Unsupported WAVEFORMATEXTENSIBLE SubFormat".to_string());
            }
        }
        other => return Err(format!("Unsupported WAVEFORMATEX tag: 0x{other:04X}")),
    };

    Ok((fmt, channels, sample_rate))
}

fn default_channel_mask(channels: u16) -> u32 {
    match channels {
        1 => 0x0000_0004,
        2 => 0x0000_0003,
        4 => 0x0000_0033,
        6 => 0x0000_003F,
        8 => 0x0000_063F,
        _ => (1u32.checked_shl(channels as u32).unwrap_or(0)).wrapping_sub(1),
    }
}

fn build_extensible_format(
    sample_rate: u32,
    channels: u16,
    fmt: ToneSampleFormat,
) -> WAVEFORMATEXTENSIBLE {
    let (bits, valid_bits, subformat) = match fmt {
        ToneSampleFormat::Float32 => (32u16, 32u16, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT),
        ToneSampleFormat::Int32 => (32, 32, KSDATAFORMAT_SUBTYPE_PCM),
        ToneSampleFormat::Int24In32 => (32, 24, KSDATAFORMAT_SUBTYPE_PCM),
        ToneSampleFormat::Int24Packed => (24, 24, KSDATAFORMAT_SUBTYPE_PCM),
        ToneSampleFormat::Int16 => (16, 16, KSDATAFORMAT_SUBTYPE_PCM),
    };
    let block_align = channels * (bits / 8);
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE_TAG,
            nChannels: channels,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: sample_rate * (block_align as u32),
            nBlockAlign: block_align,
            wBitsPerSample: bits,
            cbSize: 22,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: valid_bits,
        },
        dwChannelMask: default_channel_mask(channels),
        SubFormat: subformat,
    }
}

fn exclusive_candidates(preferred: SampleType) -> [ToneSampleFormat; 5] {
    match preferred {
        SampleType::Float32 => [
            ToneSampleFormat::Float32,
            ToneSampleFormat::Int24In32,
            ToneSampleFormat::Int32,
            ToneSampleFormat::Int24Packed,
            ToneSampleFormat::Int16,
        ],
        SampleType::Int24 => [
            ToneSampleFormat::Int24In32,
            ToneSampleFormat::Int24Packed,
            ToneSampleFormat::Int32,
            ToneSampleFormat::Float32,
            ToneSampleFormat::Int16,
        ],
        SampleType::Int16 => [
            ToneSampleFormat::Int16,
            ToneSampleFormat::Int24In32,
            ToneSampleFormat::Int32,
            ToneSampleFormat::Float32,
            ToneSampleFormat::Int24Packed,
        ],
    }
}

fn negotiate_exclusive(
    client: &IAudioClient,
    sample_rate: u32,
    channels: u16,
    preferred: SampleType,
) -> Option<(WAVEFORMATEXTENSIBLE, ToneSampleFormat)> {
    for cand in exclusive_candidates(preferred) {
        let wfx = build_extensible_format(sample_rate, channels, cand);
        let hr = unsafe {
            client.IsFormatSupported(
                AUDCLNT_SHAREMODE_EXCLUSIVE,
                &wfx.Format as *const WAVEFORMATEX,
                None,
            )
        };
        if hr == S_OK {
            return Some((wfx, cand));
        }
    }
    None
}

#[inline]
unsafe fn write_sample(dst: *mut u8, fmt: ToneSampleFormat, sample: f32) {
    let clamped = sample.clamp(-1.0, 1.0);
    unsafe {
        match fmt {
            ToneSampleFormat::Float32 => (dst as *mut f32).write_unaligned(clamped),
            ToneSampleFormat::Int32 => {
                let v = (clamped as f64 * 2_147_483_647.0).round() as i32;
                (dst as *mut i32).write_unaligned(v);
            }
            ToneSampleFormat::Int24In32 => {
                let v = ((clamped as f64 * 8_388_607.0).round() as i32) << 8;
                (dst as *mut i32).write_unaligned(v);
            }
            ToneSampleFormat::Int24Packed => {
                let v = (clamped as f64 * 8_388_607.0).round() as i32;
                let b = v.to_le_bytes();
                *dst = b[0];
                *dst.add(1) = b[1];
                *dst.add(2) = b[2];
            }
            ToneSampleFormat::Int16 => {
                let v = (clamped * 32_767.0).round() as i16;
                (dst as *mut i16).write_unaligned(v);
            }
        }
    }
}

fn open_shared_client(
    device: &IMMDevice,
    desired_period: u32,
) -> Result<(IAudioClient, ToneSampleFormat, u16, u32, u32), String> {
    for use_raw in [true, false] {
        let Ok(client) = (unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }) else {
            continue;
        };
        if use_raw && !try_enable_raw_stream_properties(&client) {
            continue;
        }
        let Ok(mix_raw) = (unsafe { client.GetMixFormat() }) else {
            continue;
        };
        let _mix_guard = CoTaskMemBox(mix_raw);
        let Ok((mix_fmt, channels, mix_rate)) = parse_wave_format(mix_raw) else {
            continue;
        };
        if let Ok(ac3) = client.cast::<IAudioClient3>() {
            let (mut def_f, mut fund_f, mut min_f, mut max_f) = (0, 0, 0, 0);
            if unsafe {
                ac3.GetSharedModeEnginePeriod(
                    mix_raw,
                    &mut def_f,
                    &mut fund_f,
                    &mut min_f,
                    &mut max_f,
                )
            }
            .is_ok()
                && min_f > 0
            {
                let chosen_period =
                    align_period_frames(desired_period, min_f, max_f, fund_f.max(1));
                if unsafe {
                    ac3.InitializeSharedAudioStream(
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        chosen_period,
                        mix_raw,
                        None,
                    )
                }
                .is_ok()
                {
                    return Ok((client, mix_fmt, channels, mix_rate, chosen_period));
                }
            }
        }
    }

    let mut last_err = None;
    for use_raw in [true, false] {
        let client = unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }
            .map_err(|e| format!("Activate(IAudioClient) failed: {e}"))?;
        if use_raw && !try_enable_raw_stream_properties(&client) {
            continue;
        }
        let mix_raw = unsafe { client.GetMixFormat() }
            .map_err(|e| format!("GetMixFormat failed: {e}"))?;
        let _mix_guard = CoTaskMemBox(mix_raw);
        let (mix_fmt, channels, mix_rate) = parse_wave_format(mix_raw)?;
        let mut def_hns = 0i64;
        let _ = unsafe { client.GetDevicePeriod(Some(&mut def_hns), None) };
        let chosen_period = hns_to_frames(def_hns, mix_rate).max(64);
        match unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                0,
                0,
                mix_raw,
                None,
            )
        } {
            Ok(()) => return Ok((client, mix_fmt, channels, mix_rate, chosen_period)),
            Err(e) => last_err = Some(e),
        }
    }

    Err(match last_err {
        Some(e) => format!("Shared test tone Initialize failed: {e}"),
        None => "Shared test tone Initialize failed".to_string(),
    })
}

struct OpenedToneClient {
    audio_client: IAudioClient,
    format: ToneSampleFormat,
    channels: u16,
    sample_rate: u32,
    period_frames: u32,
    negotiated_mode: AudioMode,
    fallback_reason: Option<ExclusiveFallbackReason>,
}

fn tone_thread_main(
    settings: TestToneSettings,
    shared: Arc<SharedToneState>,
    stop_event: Arc<OwnedEvent>,
    startup_tx: mpsc::SyncSender<Result<TestToneInfo, String>>,
    err_tx: mpsc::Sender<String>,
) {
    let Ok(_com) = ComGuard::new_mta() else {
        let _ = startup_tx.send(Err("Test tone COM initialization failed".to_string()));
        return;
    };

    let enumerator = match create_device_enumerator() {
        Ok(e) => e,
        Err(err) => {
            let _ = startup_tx.send(Err(err));
            return;
        }
    };

    let device = match settings.output_device_id.as_deref() {
        Some(id) if !id.is_empty() && !id.eq_ignore_ascii_case("default") => {
            let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) }
                .or_else(|_| unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) })
        }
        _ => unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) },
    };
    let device = match device {
        Ok(d) => d,
        Err(e) => {
            let _ = startup_tx.send(Err(format!("Could not open output device: {e}")));
            return;
        }
    };
    let device_name = get_device_friendly_name(&device);

    let probe_client = match unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) } {
        Ok(c) => c,
        Err(e) => {
            let _ = startup_tx.send(Err(format!("Activate(IAudioClient) failed: {e}")));
            return;
        }
    };
    let mix_raw = match unsafe { probe_client.GetMixFormat() } {
        Ok(p) => p,
        Err(e) => {
            let _ = startup_tx.send(Err(format!("GetMixFormat failed: {e}")));
            return;
        }
    };
    let _mix_guard = CoTaskMemBox(mix_raw);
    let (_, channels, mix_rate) = match parse_wave_format(mix_raw) {
        Ok(parsed) => parsed,
        Err(err) => {
            let _ = startup_tx.send(Err(err));
            return;
        }
    };

    let opened: Result<OpenedToneClient, String> = match settings.mode {
        AudioMode::Shared => {
            drop(probe_client);
            open_shared_client(&device, settings.buffer_frames).map(
                |(audio_client, format, channels, sample_rate, period_frames)| OpenedToneClient {
                    audio_client,
                    format,
                    channels,
                    sample_rate,
                    period_frames,
                    negotiated_mode: AudioMode::Shared,
                    fallback_reason: None,
                },
            )
        }
        AudioMode::Exclusive => {
            let negotiated = negotiate_exclusive(
                &probe_client,
                settings.sample_rate,
                channels,
                settings.sample_type,
            )
            .map(|(wfx, fmt)| (wfx, fmt, settings.sample_rate))
            .or_else(|| {
                negotiate_exclusive(&probe_client, mix_rate, channels, settings.sample_type)
                    .map(|(wfx, fmt)| (wfx, fmt, mix_rate))
            });

            match negotiated {
                Some((wfx, fmt, rate)) => {
                    let mut min_hns = 0i64;
                    let _ = unsafe { probe_client.GetDevicePeriod(None, Some(&mut min_hns)) };
                    let req_hns = frames_to_hns(settings.buffer_frames, rate).max(min_hns);

                    let init_res = unsafe {
                        probe_client.Initialize(
                            AUDCLNT_SHAREMODE_EXCLUSIVE,
                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                            req_hns,
                            req_hns,
                            &wfx.Format as *const WAVEFORMATEX,
                            None,
                        )
                    };

                    let excl_res: Result<(IAudioClient, u32), windows_core::Error> = match init_res
                    {
                        Ok(()) => unsafe { probe_client.GetBufferSize() }.map(|b| (probe_client, b)),
                        Err(e) if e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => {
                            (|| -> windows_core::Result<(IAudioClient, u32)> {
                                let aligned = unsafe { probe_client.GetBufferSize() }?;
                                let aligned_hns = frames_to_hns(aligned, rate);
                                drop(probe_client);
                                let fresh =
                                    unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }?;
                                unsafe {
                                    fresh.Initialize(
                                        AUDCLNT_SHAREMODE_EXCLUSIVE,
                                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                                        aligned_hns,
                                        aligned_hns,
                                        &wfx.Format as *const WAVEFORMATEX,
                                        None,
                                    )?;
                                }
                                Ok((fresh, aligned))
                            })()
                        }
                        Err(e) => Err(e),
                    };

                    match excl_res {
                        Ok((audio_client, period_frames)) => Ok(OpenedToneClient {
                            audio_client,
                            format: fmt,
                            channels,
                            sample_rate: rate,
                            period_frames,
                            negotiated_mode: AudioMode::Exclusive,
                            fallback_reason: None,
                        }),
                        Err(e) => {
                            let fb = if e.code() == AUDCLNT_E_DEVICE_IN_USE {
                                Some(ExclusiveFallbackReason::DeviceInUse)
                            } else if e.code() == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED {
                                Some(ExclusiveFallbackReason::ExclusiveNotAllowed)
                            } else {
                                None
                            };
                            if settings.exclusive_fallback_to_shared && let Some(reason) = fb {
                                open_shared_client(&device, settings.buffer_frames).map(
                                    |(audio_client, format, ch, sample_rate, period_frames)| {
                                        OpenedToneClient {
                                            audio_client,
                                            format,
                                            channels: ch,
                                            sample_rate,
                                            period_frames,
                                            negotiated_mode: AudioMode::Shared,
                                            fallback_reason: Some(reason),
                                        }
                                    },
                                )
                            } else if e.code() == AUDCLNT_E_DEVICE_IN_USE {
                                Err("Test tone blocked: another app is using this device in Exclusive Mode.".to_string())
                            } else if e.code() == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED {
                                Err("Test tone blocked: Exclusive Mode is disabled for this device in Classic Sound Control Panel.".to_string())
                            } else {
                                Err(format!("Exclusive test tone failed: {e}"))
                            }
                        }
                    }
                }
                None => Err(format!(
                    "Device '{device_name}' does not support Exclusive format for {} Hz",
                    settings.sample_rate
                )),
            }
        }
    };

    let OpenedToneClient {
        audio_client,
        format,
        channels,
        sample_rate,
        period_frames,
        negotiated_mode,
        fallback_reason,
    } = match opened {
        Ok(v) => v,
        Err(err) => {
            let _ = startup_tx.send(Err(err));
            return;
        }
    };

    let audio_event = match OwnedEvent::new(false) {
        Ok(ev) => ev,
        Err(err) => {
            let _ = startup_tx.send(Err(err));
            return;
        }
    };
    if let Err(e) = unsafe { audio_client.SetEventHandle(audio_event.raw()) } {
        let _ = startup_tx.send(Err(format!("SetEventHandle failed: {e}")));
        return;
    }

    let buffer_frames = match unsafe { audio_client.GetBufferSize() } {
        Ok(b) => b,
        Err(e) => {
            let _ = startup_tx.send(Err(format!("GetBufferSize failed: {e}")));
            return;
        }
    };
    let render_client: IAudioRenderClient = match unsafe { audio_client.GetService() } {
        Ok(rc) => rc,
        Err(e) => {
            let _ = startup_tx.send(Err(format!("GetService(IAudioRenderClient) failed: {e}")));
            return;
        }
    };

    let ch_usize = (channels as usize).max(1);
    let bps = format.bytes_per_sample();
    let init_ch = TestToneChannel::from_u8(shared.channel_raw.load(Ordering::Relaxed));
    let mut generator = ToneGenerator::new(sample_rate, ch_usize, init_ch);

    // Pre-fill initial buffer silently before Start().
    let prefill_frames = match negotiated_mode {
        AudioMode::Shared => period_frames.min(buffer_frames),
        AudioMode::Exclusive => buffer_frames,
    };
    if let Ok(dst) = unsafe { render_client.GetBuffer(prefill_frames) } {
        unsafe {
            std::ptr::write_bytes(dst, 0, (prefill_frames as usize) * ch_usize * bps);
        }
        let _ = unsafe { render_client.ReleaseBuffer(prefill_frames, 0) };
    }

    if let Err(e) = unsafe { audio_client.Start() } {
        let _ = startup_tx.send(Err(format!("Test tone Start failed: {e}")));
        return;
    }

    // Named kernel events allow `ferric_audio.dll` to instantaneously preempt the Test Tone
    // before opening Exclusive mode when an ASIO host (e.g. Melodics) launches.
    let external_stop = OwnedEvent::new_named(TEST_TONE_STOP_EVENT_NAME, true).ok();
    let released_event = OwnedEvent::new_named(TEST_TONE_RELEASED_EVENT_NAME, true).ok();

    let info = TestToneInfo {
        negotiated_mode,
        sample_rate,
        period_frames,
        fallback_reason,
    };
    let _ = startup_tx.send(Ok(info));

    let mut done_after_fade = false;

    loop {
        let wait = if let Some(ref ext) = external_stop {
            let handles = [stop_event.raw(), ext.raw(), audio_event.raw()];
            unsafe { WaitForMultipleObjects(&handles, false, 200) }
        } else {
            let handles = [stop_event.raw(), audio_event.raw()];
            unsafe { WaitForMultipleObjects(&handles, false, 200) }
        };

        if wait == WAIT_OBJECT_0 {
            break;
        }
        if external_stop.is_some() && wait.0 == WAIT_OBJECT_0.0 + 1 {
            // An ASIO host requested immediate release — skip fade-out and drop WASAPI right now.
            break;
        }
        if wait == WAIT_TIMEOUT {
            if shared.fade_out.load(Ordering::Acquire) {
                break;
            }
            continue;
        }
        let audio_ready_wait = if external_stop.is_some() {
            WAIT_OBJECT_0.0 + 2
        } else {
            WAIT_OBJECT_0.0 + 1
        };
        if wait.0 != audio_ready_wait {
            break;
        }

        let frames_to_write = match negotiated_mode {
            AudioMode::Shared => {
                let padding = match unsafe { audio_client.GetCurrentPadding() } {
                    Ok(p) => p,
                    Err(e) => {
                        if e.code() == AUDCLNT_E_DEVICE_INVALIDATED
                            || e.code() == AUDCLNT_E_SERVICE_NOT_RUNNING
                        {
                            let _ = err_tx.send("Test tone stopped: output device was disconnected.".to_string());
                        }
                        break;
                    }
                };
                buffer_frames.saturating_sub(padding)
            }
            AudioMode::Exclusive => buffer_frames,
        };

        if frames_to_write == 0 {
            continue;
        }

        let dst = match unsafe { render_client.GetBuffer(frames_to_write) } {
            Ok(ptr) => ptr,
            Err(e) => {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED
                    || e.code() == AUDCLNT_E_SERVICE_NOT_RUNNING
                {
                    let _ = err_tx.send("Test tone stopped: output device was disconnected.".to_string());
                }
                break;
            }
        };

        let cur_channel = TestToneChannel::from_u8(shared.channel_raw.load(Ordering::Relaxed));
        let fading_out = shared.fade_out.load(Ordering::Acquire);
        let (peak, fade_done) =
            generator.render_interleaved(frames_to_write as usize, cur_channel, fading_out, |i, s| unsafe {
                write_sample(dst.add(i * bps), format, s);
            });
        shared.peak_bits.store(peak.to_bits(), Ordering::Relaxed);

        if let Err(e) = unsafe { render_client.ReleaseBuffer(frames_to_write, 0) } {
            if e.code() == AUDCLNT_E_DEVICE_INVALIDATED
                || e.code() == AUDCLNT_E_SERVICE_NOT_RUNNING
            {
                let _ = err_tx.send("Test tone stopped: output device was disconnected.".to_string());
            }
            break;
        }

        if fade_done {
            if done_after_fade {
                break;
            }
            done_after_fade = true;
        }
    }

    let _ = unsafe { audio_client.Stop() };
    // Explicitly release WASAPI COM clients BEFORE signaling `released_event` so the launching
    // ASIO host can immediately acquire Exclusive mode without `AUDCLNT_E_DEVICE_IN_USE`.
    drop(render_client);
    drop(audio_client);
    shared.peak_bits.store(0, Ordering::Relaxed);
    shared.running.store(false, Ordering::Release);
    if let Some(ref rel) = released_event {
        let _ = unsafe { SetEvent(rel.raw()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tone_generator_hits_minus_18_dbfs_respects_channels_and_fades_cleanly() {
        let mut tone = ToneGenerator::new(48_000, 2, TestToneChannel::Left);
        let mut buf = vec![0.0_f32; 2048 * 2];

        let (peak, done) = tone.render_interleaved(2048, TestToneChannel::Left, false, |i, s| {
            buf[i] = s;
        });
        assert!(!done);
        // Starts at 0.0 (click-free fade-in) and reaches ~-18 dBFS (0.1259)
        assert_eq!(buf[0], 0.0);
        assert!((peak - TONE_AMPLITUDE).abs() < 0.005, "peak was {peak}");
        // Right channel stays silent when Left is selected
        let max_right = buf.iter().skip(1).step_by(2).map(|x| x.abs()).fold(0.0_f32, f32::max);
        assert!(max_right < 1e-6, "right channel leaked: {max_right}");

        // Switch to Right channel smoothly
        let mut buf_r = vec![0.0_f32; 2048 * 2];
        tone.render_interleaved(2048, TestToneChannel::Right, false, |i, s| {
            buf_r[i] = s;
        });
        let tail_left = buf_r[1024 * 2..].iter().step_by(2).map(|x| x.abs()).fold(0.0_f32, f32::max);
        let tail_right = buf_r[1024 * 2..].iter().skip(1).step_by(2).map(|x| x.abs()).fold(0.0_f32, f32::max);
        assert!(tail_left < 1e-6, "left channel should be muted after ramp: {tail_left}");
        assert!((tail_right - TONE_AMPLITUDE).abs() < 0.005);

        // Fade out cleanly to exact zero
        let mut buf_fade = vec![0.0_f32; 1024 * 2];
        let (_, fade_done) =
            tone.render_interleaved(1024, TestToneChannel::Right, true, |i, s| {
                buf_fade[i] = s;
            });
        assert!(fade_done);
        assert_eq!(*buf_fade.last().unwrap(), 0.0);
    }

    #[test]
    fn external_stop_event_preempts_live_test_tone_and_signals_release() {
        use windows::Win32::System::Threading::{
            EVENT_MODIFY_STATE, OpenEventW, SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject,
        };

        let mut player = TestTonePlayer::new();
        let settings = TestToneSettings {
            output_device_id: None,
            mode: AudioMode::Shared,
            sample_rate: 48_000,
            buffer_frames: 128,
            sample_type: SampleType::Float32,
            exclusive_fallback_to_shared: true,
        };
        if player.start(settings).is_err() {
            // Headless or busy audio environment — skip gracefully.
            return;
        }
        assert!(player.is_running());

        let stop_w: Vec<u16> = TEST_TONE_STOP_EVENT_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let rel_w: Vec<u16> = TEST_TONE_RELEASED_EVENT_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let stop_ev =
            unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(stop_w.as_ptr())) }
                .expect("named stop event should exist while test tone is running");
        let rel_ev =
            unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(rel_w.as_ptr())) }
                .expect("named released event should exist while test tone is running");

        unsafe {
            let _ = SetEvent(stop_ev);
            let wait = WaitForSingleObject(rel_ev, 500);
            let _ = CloseHandle(stop_ev);
            let _ = CloseHandle(rel_ev);
            assert_eq!(wait, WAIT_OBJECT_0, "test tone did not release in time");
        }

        assert!(!player.is_running());
    }
}
