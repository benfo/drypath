//! Direct Windows WASAPI integration (`IMMDeviceEnumerator`, `IAudioClient3`, `IAudioClient`,
//! `IAudioRenderClient`, `IAudioCaptureClient`) with no intermediary audio libraries.

use drypath_common::win_com::{
    CoTaskMemBox, create_device_enumerator, get_device_friendly_name, get_device_id,
    try_enable_raw_stream_properties,
};
pub use drypath_common::win_com::ComGuard;
use drypath_common::{
    AudioMode, DriverConfig, EndpointInfo, ExclusiveFallbackReason, InputSource, SampleType,
    parse_input_source,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, S_OK};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_E_DEVICE_IN_USE,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED, AUDCLNT_SHAREMODE_EXCLUSIVE,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, EDataFlow,
    IAudioCaptureClient, IAudioClient, IAudioClient3, IAudioClock, IAudioRenderClient, IMMDevice,
    IMMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, eCapture,
    eConsole, eRender,
};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::Win32::System::Threading::CreateEventW;
use windows_core::{GUID, Interface, PCWSTR};

use crate::convert::WasapiSampleFormat;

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

fn classify_exclusive_fallback(err: &windows_core::Error) -> Option<ExclusiveFallbackReason> {
    let code = err.code();
    if code == AUDCLNT_E_DEVICE_IN_USE {
        Some(ExclusiveFallbackReason::DeviceInUse)
    } else if code == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED {
        Some(ExclusiveFallbackReason::ExclusiveNotAllowed)
    } else {
        None
    }
}

fn format_wasapi_error(context: &str, err: &windows_core::Error) -> String {
    let code = err.code();
    let detail = if code == AUDCLNT_E_DEVICE_IN_USE {
        "Audio device is in use by another application (AUDCLNT_E_DEVICE_IN_USE)"
    } else if code == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED {
        "Exclusive mode is disabled for this audio device in Windows Sound Settings (AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED)"
    } else if code == AUDCLNT_E_DEVICE_INVALIDATED {
        "Audio device was disconnected or invalidated (AUDCLNT_E_DEVICE_INVALIDATED)"
    } else {
        return format!("{context}: {err}");
    };
    format!("{context}: {detail}")
}

/// RAII wrapper around a Win32 event `HANDLE`.
pub struct OwnedHandle(pub HANDLE);

// Win32 event handles are thread-safe kernel objects.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    pub fn new_event(manual_reset: bool) -> Result<Self, String> {
        let h = unsafe { CreateEventW(None, manual_reset, false, PCWSTR::null()) }
            .map_err(|e| format!("CreateEventW failed: {e}"))?;
        Ok(Self(h))
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Probed hardware & WASAPI capabilities for an audio endpoint.
#[derive(Debug, Clone)]
pub struct DeviceProfile {
    pub device_id: String,
    pub device_name: String,
    pub channels: u16,
    pub sample_rate: u32,
    pub min_period_frames: u32,
    pub max_period_frames: u32,
    pub default_period_frames: u32,
    pub fundamental_period_frames: u32,
    pub preferred_period_frames: u32,
    pub wasapi_format: WasapiSampleFormat,
    pub supports_audioclient3: bool,
    pub negotiated_mode: AudioMode,
    pub stream_latency_frames: u32,
    pub fallback_reason: Option<ExclusiveFallbackReason>,
}

/// Active initialized WASAPI render stream ready for `Start()` and event-driven rendering.
pub struct ActiveRenderStream {
    pub audio_client: IAudioClient,
    pub render_client: IAudioRenderClient,
    pub audio_clock: Option<IAudioClock>,
    pub clock_frequency: u64,
    pub event: OwnedHandle,
    pub format: WasapiSampleFormat,
    pub channels: u16,
    pub sample_rate: u32,
    pub buffer_frames: u32,
    pub period_frames: u32,
    pub stream_latency_frames: u32,
    pub mode: AudioMode,
    pub fallback_reason: Option<ExclusiveFallbackReason>,
}

impl ActiveRenderStream {
    /// Returns the hardware playhead position in frames via `IAudioClock::GetPosition()`, if available.
    #[inline]
    pub fn played_frames(&self) -> Option<u64> {
        let clock = self.audio_clock.as_ref()?;
        if self.clock_frequency == 0 {
            return None;
        }
        let mut pos = 0u64;
        unsafe { clock.GetPosition(&mut pos, None) }.ok()?;
        Some(((pos as u128) * (self.sample_rate as u128) / (self.clock_frequency as u128)) as u64)
    }
}

/// Lightweight Shared-mode silent render client that keeps the Windows audio engine
/// clocking a loopback target endpoint continuously even during complete desktop silence.
pub struct LoopbackKeepalive {
    audio_client: IAudioClient,
    render_client: IAudioRenderClient,
    buffer_frames: u32,
}

impl LoopbackKeepalive {
    fn start(device: &IMMDevice, mix_raw: *const WAVEFORMATEX) -> Option<Self> {
        let client = activate_audio_client(device).ok()?;
        // 100 ms Shared-mode buffer; we top it up with silent frames inside the capture loop.
        unsafe {
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, mix_raw, None)
                .ok()?;
        }
        let buffer_frames = unsafe { client.GetBufferSize() }.ok()?;
        if buffer_frames == 0 {
            return None;
        }
        let render_client: IAudioRenderClient = unsafe { client.GetService() }.ok()?;
        if unsafe { render_client.GetBuffer(buffer_frames) }.is_ok() {
            let _ = unsafe {
                render_client.ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
            };
        }
        unsafe { client.Start() }.ok()?;
        Some(Self {
            audio_client: client,
            render_client,
            buffer_frames,
        })
    }

    /// Tops up the silent render stream using `AUDCLNT_BUFFERFLAGS_SILENT` (zero memcpy).
    pub fn pump_silence(&self) {
        let Ok(padding) = (unsafe { self.audio_client.GetCurrentPadding() }) else {
            return;
        };
        let avail = self.buffer_frames.saturating_sub(padding);
        if avail > 0 && unsafe { self.render_client.GetBuffer(avail) }.is_ok() {
            let _ = unsafe {
                self.render_client
                    .ReleaseBuffer(avail, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
            };
        }
    }
}

impl Drop for LoopbackKeepalive {
    fn drop(&mut self) {
        let _ = unsafe { self.audio_client.Stop() };
    }
}

/// Active initialized WASAPI capture stream ready for `Start()` and event-driven or timer-paced capture.
pub struct ActiveCaptureStream {
    pub audio_client: IAudioClient,
    pub capture_client: IAudioCaptureClient,
    pub event: Option<OwnedHandle>,
    pub keepalive: Option<LoopbackKeepalive>,
    pub is_loopback: bool,
    pub format: WasapiSampleFormat,
    pub channels: u16,
    pub sample_rate: u32,
    pub buffer_frames: u32,
    pub period_frames: u32,
    pub stream_latency_frames: u32,
    pub mode: AudioMode,
    pub fallback_reason: Option<ExclusiveFallbackReason>,
}

pub fn hns_to_frames(hns: i64, sample_rate: u32) -> u32 {
    if hns <= 0 || sample_rate == 0 {
        return 0;
    }
    (((hns as u128) * (sample_rate as u128) + 5_000_000) / 10_000_000) as u32
}

pub fn frames_to_hns(frames: u32, sample_rate: u32) -> i64 {
    if frames == 0 || sample_rate == 0 {
        return 0;
    }
    ((frames as u128) * 10_000_000).div_ceil(sample_rate as u128) as i64
}

/// Aligns `desired` frames to a valid multiple of `fundamental` clamped to `[min, max]`.
pub fn align_period_frames(desired: u32, min: u32, max: u32, fundamental: u32) -> u32 {
    let min = min.max(1);
    let max = max.max(min);
    let clamped = desired.clamp(min, max);
    let step = fundamental.max(1);
    let rounded = ((clamped + step / 2) / step) * step;
    rounded.clamp(min, max)
}

fn resolve_device(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    device_id: Option<&str>,
) -> Result<IMMDevice, String> {
    match device_id {
        Some(id) if !id.is_empty() && !id.eq_ignore_ascii_case("default") => {
            let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) }
                .or_else(|_| unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) })
                .map_err(|e| format!("Failed to open WASAPI endpoint '{id}': {e}"))
        }
        _ => unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
            .map_err(|e| format!("Failed to get default WASAPI endpoint: {e}")),
    }
}

fn parse_wave_format(wfx: *const WAVEFORMATEX) -> Result<(WasapiSampleFormat, u16, u32), String> {
    if wfx.is_null() {
        return Err("Null WAVEFORMATEX pointer".to_string());
    }
    let base = unsafe { wfx.read_unaligned() };
    let tag = base.wFormatTag;
    let channels = base.nChannels;
    let sample_rate = base.nSamplesPerSec;
    let bits = base.wBitsPerSample;

    let fmt = match tag {
        WAVE_FORMAT_IEEE_FLOAT_TAG if bits == 32 => WasapiSampleFormat::Float32,
        WAVE_FORMAT_PCM_TAG => match bits {
            16 => WasapiSampleFormat::Int16,
            24 => WasapiSampleFormat::Int24Packed,
            32 => WasapiSampleFormat::Int32,
            other => return Err(format!("Unsupported PCM bit depth: {other}")),
        },
        WAVE_FORMAT_EXTENSIBLE_TAG => {
            let ext = unsafe { (wfx as *const WAVEFORMATEXTENSIBLE).read_unaligned() };
            let sub = ext.SubFormat;
            let valid_bits = unsafe { ext.Samples.wValidBitsPerSample };
            if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
                WasapiSampleFormat::Float32
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
                match (bits, valid_bits) {
                    (16, _) => WasapiSampleFormat::Int16,
                    (24, _) => WasapiSampleFormat::Int24Packed,
                    (32, 24) => WasapiSampleFormat::Int24In32,
                    (32, _) => WasapiSampleFormat::Int32,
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
        1 => 0x0000_0004, // SPEAKER_FRONT_CENTER
        2 => 0x0000_0003, // FRONT_LEFT | FRONT_RIGHT
        4 => 0x0000_0033, // Quad
        6 => 0x0000_003F, // 5.1
        8 => 0x0000_063F, // 7.1
        _ => (1u32.checked_shl(channels as u32).unwrap_or(0)).wrapping_sub(1),
    }
}

fn build_extensible_format(
    sample_rate: u32,
    channels: u16,
    fmt: WasapiSampleFormat,
) -> WAVEFORMATEXTENSIBLE {
    let (bits, valid_bits, subformat) = match fmt {
        WasapiSampleFormat::Float32 => (32u16, 32u16, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT),
        WasapiSampleFormat::Int32 => (32, 32, KSDATAFORMAT_SUBTYPE_PCM),
        WasapiSampleFormat::Int24In32 => (32, 24, KSDATAFORMAT_SUBTYPE_PCM),
        WasapiSampleFormat::Int24Packed => (24, 24, KSDATAFORMAT_SUBTYPE_PCM),
        WasapiSampleFormat::Int16 => (16, 16, KSDATAFORMAT_SUBTYPE_PCM),
    };
    let block_align = channels * (bits / 8);
    let avg_bytes_per_sec = sample_rate * (block_align as u32);

    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE_TAG,
            nChannels: channels,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: avg_bytes_per_sec,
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

fn exclusive_format_candidates(preferred: SampleType) -> [WasapiSampleFormat; 5] {
    match preferred {
        SampleType::Float32 => [
            WasapiSampleFormat::Float32,
            WasapiSampleFormat::Int24In32,
            WasapiSampleFormat::Int32,
            WasapiSampleFormat::Int24Packed,
            WasapiSampleFormat::Int16,
        ],
        SampleType::Int24 => [
            WasapiSampleFormat::Int24In32,
            WasapiSampleFormat::Int24Packed,
            WasapiSampleFormat::Int32,
            WasapiSampleFormat::Float32,
            WasapiSampleFormat::Int16,
        ],
        SampleType::Int16 => [
            WasapiSampleFormat::Int16,
            WasapiSampleFormat::Int24In32,
            WasapiSampleFormat::Int32,
            WasapiSampleFormat::Float32,
            WasapiSampleFormat::Int24Packed,
        ],
    }
}

fn negotiate_exclusive_format(
    client: &IAudioClient,
    sample_rate: u32,
    channels: u16,
    preferred: SampleType,
) -> Option<(WAVEFORMATEXTENSIBLE, WasapiSampleFormat)> {
    for candidate in exclusive_format_candidates(preferred) {
        let wfx = build_extensible_format(sample_rate, channels, candidate);
        let hr = unsafe {
            client.IsFormatSupported(
                AUDCLNT_SHAREMODE_EXCLUSIVE,
                &wfx.Format as *const WAVEFORMATEX,
                None,
            )
        };
        if hr == S_OK {
            return Some((wfx, candidate));
        }
    }
    None
}

fn activate_audio_client(device: &IMMDevice) -> Result<IAudioClient, String> {
    unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }
        .map_err(|e| format!("IMMDevice::Activate(IAudioClient) failed: {e}"))
}

fn probe_exclusive_render_alignment(
    device: &IMMDevice,
    wfx: &WAVEFORMATEXTENSIBLE,
    sample_rate: u32,
    preferred_frames: u32,
    min_hns: i64,
) -> Option<(u32, Option<u32>)> {
    let client = activate_audio_client(device).ok()?;
    let req_hns = frames_to_hns(preferred_frames, sample_rate).max(min_hns);
    let init_res = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            req_hns,
            req_hns,
            &wfx.Format as *const WAVEFORMATEX,
            None,
        )
    };
    match init_res {
        Ok(()) => {
            let actual = unsafe { client.GetBufferSize() }.ok()?;
            let lat = unsafe { client.GetStreamLatency() }
                .ok()
                .map(|hns| hns_to_frames(hns, sample_rate));
            Some((actual.max(1), lat))
        }
        Err(e) if e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => {
            let aligned = unsafe { client.GetBufferSize() }.ok()?;
            Some((aligned.max(1), None))
        }
        Err(_) => None,
    }
}

fn probe_device(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    device_id: Option<&str>,
    config: &DriverConfig,
    mode_override: Option<AudioMode>,
    fallback_reason: Option<ExclusiveFallbackReason>,
) -> Result<DeviceProfile, String> {
    let device = resolve_device(enumerator, flow, device_id)?;
    let id = get_device_id(&device)?;
    let name = get_device_friendly_name(&device);
    let client = activate_audio_client(&device)?;

    let effective_mode = mode_override.unwrap_or(config.mode);

    if effective_mode == AudioMode::Shared {
        // Request Raw Mode BEFORE GetMixFormat/GetSharedModeEnginePeriod so Windows bypasses
        // system/mode APOs (e.g. Nahimic/Realtek Effects) when supported by the driver.
        let _ = try_enable_raw_stream_properties(&client);
    }

    let mix_raw = unsafe { client.GetMixFormat() }
        .map_err(|e| format!("IAudioClient::GetMixFormat failed: {e}"))?;
    let _mix_guard = CoTaskMemBox(mix_raw);
    let (mix_fmt, channels, mix_rate) = parse_wave_format(mix_raw)?;

    let mut default_hns = 0i64;
    let mut min_hns = 0i64;
    unsafe { client.GetDevicePeriod(Some(&mut default_hns), Some(&mut min_hns)) }
        .map_err(|e| format!("IAudioClient::GetDevicePeriod failed: {e}"))?;

    if effective_mode == AudioMode::Exclusive {
        // Prefer configured sample rate if supported in Exclusive mode, otherwise fall back to mix rate.
        let (wfx, rate, wasapi_fmt) = if let Some((wfx, fmt)) =
            negotiate_exclusive_format(&client, config.sample_rate, channels, config.sample_type)
        {
            (wfx, config.sample_rate, fmt)
        } else if let Some((wfx, fmt)) =
            negotiate_exclusive_format(&client, mix_rate, channels, config.sample_type)
        {
            (wfx, mix_rate, fmt)
        } else {
            return Err(format!(
                "No supported Exclusive Mode PCM/Float format found for '{name}'"
            ));
        };

        let min_frames = hns_to_frames(min_hns, rate).max(32);
        let default_frames = hns_to_frames(default_hns, rate).max(min_frames);
        let max_frames = (default_frames * 8).max(2048);
        let requested = config.buffer_frames.clamp(min_frames, max_frames);

        // Probe the exact hardware-aligned Exclusive period on render endpoints so ASIO
        // `createBuffers()` matches WASAPI's aligned `buffer_frames` directly (avoiding the
        // extra-latency `render_exclusive_fifo` fallback when hardware aligns e.g. 128 -> 144).
        drop(client);
        let (preferred, stream_latency_frames) = if flow == eRender
            && let Some((aligned, lat_opt)) =
                probe_exclusive_render_alignment(&device, &wfx, rate, requested, min_hns)
        {
            (aligned, lat_opt.unwrap_or(min_frames))
        } else {
            (requested, min_frames)
        };
        let min_frames = min_frames.min(preferred);
        let max_frames = max_frames.max(preferred);

        return Ok(DeviceProfile {
            device_id: id,
            device_name: name,
            channels,
            sample_rate: rate,
            min_period_frames: min_frames,
            max_period_frames: max_frames,
            default_period_frames: default_frames,
            fundamental_period_frames: 16,
            preferred_period_frames: preferred,
            wasapi_format: wasapi_fmt,
            supports_audioclient3: false,
            negotiated_mode: AudioMode::Exclusive,
            stream_latency_frames,
            fallback_reason: None,
        });
    }

    // Shared Mode: try `IAudioClient3::GetSharedModeEnginePeriod` first.
    let mut supports_ac3 = false;
    let (default_p, fundamental_p, min_p, max_p) = if let Ok(ac3) = client.cast::<IAudioClient3>() {
        let mut def_f = 0u32;
        let mut fund_f = 0u32;
        let mut min_f = 0u32;
        let mut max_f = 0u32;
        if unsafe {
            ac3.GetSharedModeEnginePeriod(mix_raw, &mut def_f, &mut fund_f, &mut min_f, &mut max_f)
        }
        .is_ok()
            && min_f > 0
            && max_f >= min_f
        {
            supports_ac3 = true;
            (def_f, fund_f.max(1), min_f, max_f)
        } else {
            let def = hns_to_frames(default_hns, mix_rate).max(64);
            (def, def, def, def)
        }
    } else {
        let def = hns_to_frames(default_hns, mix_rate).max(64);
        (def, def, def, def)
    };

    let preferred = align_period_frames(config.buffer_frames, min_p, max_p, fundamental_p);

    Ok(DeviceProfile {
        device_id: id,
        device_name: name,
        channels,
        sample_rate: mix_rate,
        min_period_frames: min_p,
        max_period_frames: max_p,
        default_period_frames: default_p,
        fundamental_period_frames: fundamental_p,
        preferred_period_frames: preferred,
        wasapi_format: mix_fmt,
        supports_audioclient3: supports_ac3,
        negotiated_mode: AudioMode::Shared,
        stream_latency_frames: preferred,
        fallback_reason,
    })
}

fn probe_loopback_device(
    enumerator: &IMMDeviceEnumerator,
    target_render_id: Option<&str>,
) -> Result<DeviceProfile, String> {
    let device = resolve_device(enumerator, eRender, target_render_id)?;
    let id = get_device_id(&device)?;
    let name = get_device_friendly_name(&device);
    let client = activate_audio_client(&device)?;

    let mix_raw = unsafe { client.GetMixFormat() }
        .map_err(|e| format!("IAudioClient::GetMixFormat (loopback) failed: {e}"))?;
    let _mix_guard = CoTaskMemBox(mix_raw);
    let (mix_fmt, channels, mix_rate) = parse_wave_format(mix_raw)?;

    let mut default_hns = 0i64;
    unsafe { client.GetDevicePeriod(Some(&mut default_hns), None) }
        .map_err(|e| format!("IAudioClient::GetDevicePeriod (loopback) failed: {e}"))?;
    let def_frames = hns_to_frames(default_hns, mix_rate).max(64);

    Ok(DeviceProfile {
        device_id: id,
        device_name: format!("{name} (Loopback)"),
        channels,
        sample_rate: mix_rate,
        min_period_frames: def_frames,
        max_period_frames: def_frames,
        default_period_frames: def_frames,
        fundamental_period_frames: def_frames,
        preferred_period_frames: def_frames,
        wasapi_format: mix_fmt,
        supports_audioclient3: false,
        negotiated_mode: AudioMode::Shared,
        stream_latency_frames: def_frames,
        fallback_reason: None,
    })
}

/// Returns `true` when `config.input_device_id` selects a WASAPI loopback target that resolves
/// to the same concrete Windows `eRender` endpoint as `config.output_device_id`.
pub fn loopback_shares_render_endpoint(
    enumerator: &IMMDeviceEnumerator,
    config: &DriverConfig,
) -> bool {
    let Some(loopback_target) =
        parse_input_source(config.input_device_id.as_deref()).loopback_target_id()
    else {
        return false;
    };
    let Ok(out_dev) = resolve_device(enumerator, eRender, config.output_device_id.as_deref())
    else {
        return false;
    };
    let Ok(lb_dev) = resolve_device(enumerator, eRender, loopback_target) else {
        return false;
    };
    match (get_device_id(&out_dev), get_device_id(&lb_dev)) {
        (Ok(out_id), Ok(lb_id)) => out_id.eq_ignore_ascii_case(&lb_id),
        _ => false,
    }
}

/// Probes the configured playback (render) endpoint.
/// Automatically downgrades Exclusive -> Shared when loopback targets the exact same playback
/// endpoint (Windows forbids simultaneous Exclusive render + Shared loopback on one endpoint).
pub fn probe_render_device(config: &DriverConfig) -> Result<DeviceProfile, String> {
    let _com = ComGuard::new_mta()?;
    let enumerator = create_device_enumerator()?;
    let (mode_override, fallback_reason) =
        if config.mode == AudioMode::Exclusive && loopback_shares_render_endpoint(&enumerator, config)
        {
            (
                Some(AudioMode::Shared),
                Some(ExclusiveFallbackReason::LoopbackRequiresShared),
            )
        } else {
            (None, None)
        };
    probe_device(
        &enumerator,
        eRender,
        config.output_device_id.as_deref(),
        config,
        mode_override,
        fallback_reason,
    )
}

/// Probes the configured capture or loopback input endpoint, returning `Ok(None)` if input is disabled.
pub fn probe_capture_device(config: &DriverConfig) -> Result<Option<DeviceProfile>, String> {
    let source = parse_input_source(config.input_device_id.as_deref());
    if !source.is_enabled() {
        return Ok(None);
    }
    let _com = ComGuard::new_mta()?;
    let enumerator = create_device_enumerator()?;
    match source {
        InputSource::Disabled => Ok(None),
        InputSource::Capture(id) => {
            probe_device(&enumerator, eCapture, Some(id), config, None, None).map(Some)
        }
        InputSource::LoopbackDefault => probe_loopback_device(&enumerator, None).map(Some),
        InputSource::LoopbackDevice(id) => probe_loopback_device(&enumerator, Some(id)).map(Some),
    }
}

/// Checks whether the render endpoint can run at `sample_rate` under `config.mode`.
pub fn can_support_sample_rate(config: &DriverConfig, device_id: &str, sample_rate: u32) -> bool {
    let Ok(_com) = ComGuard::new_mta() else {
        return false;
    };
    let Ok(enumerator) = create_device_enumerator() else {
        return false;
    };
    let Ok(device) = resolve_device(&enumerator, eRender, Some(device_id)) else {
        return false;
    };
    let Ok(client) = activate_audio_client(&device) else {
        return false;
    };
    let Ok(mix_raw) = (unsafe { client.GetMixFormat() }) else {
        return false;
    };
    let _mix_guard = CoTaskMemBox(mix_raw);
    let Ok((_, channels, mix_rate)) = parse_wave_format(mix_raw) else {
        return false;
    };

    match config.mode {
        AudioMode::Shared => sample_rate == mix_rate,
        AudioMode::Exclusive => {
            negotiate_exclusive_format(&client, sample_rate, channels, config.sample_type).is_some()
        }
    }
}

/// Enumerates all active Windows playback and capture endpoints.
pub fn enumerate_endpoints() -> Result<Vec<EndpointInfo>, String> {
    drypath_common::enumerate_endpoints()
}

struct InitializedClient {
    audio_client: IAudioClient,
    event: OwnedHandle,
    format: WasapiSampleFormat,
    channels: u16,
    sample_rate: u32,
    buffer_frames: u32,
    period_frames: u32,
    stream_latency_frames: u32,
    actual_mode: AudioMode,
    fallback_reason: Option<ExclusiveFallbackReason>,
}

fn try_initialize_shared_ac3(
    device: &IMMDevice,
    desired_period_frames: u32,
    min_required_buffer_frames: Option<u32>,
    use_raw: bool,
) -> Option<(IAudioClient, WasapiSampleFormat, u16, u32, u32)> {
    let client = activate_audio_client(device).ok()?;
    if use_raw && !try_enable_raw_stream_properties(&client) {
        return None;
    }
    let mix_raw = unsafe { client.GetMixFormat() }.ok()?;
    let _mix_guard = CoTaskMemBox(mix_raw);
    let (mix_fmt, channels, mix_rate) = parse_wave_format(mix_raw).ok()?;
    let ac3 = client.cast::<IAudioClient3>().ok()?;

    let (mut def_f, mut fund_f, mut min_f, mut max_f) = (0, 0, 0, 0);
    unsafe {
        ac3.GetSharedModeEnginePeriod(mix_raw, &mut def_f, &mut fund_f, &mut min_f, &mut max_f)
    }
    .ok()?;
    if min_f == 0 {
        return None;
    }

    let chosen_period = align_period_frames(desired_period_frames, min_f, max_f, fund_f.max(1));
    unsafe {
        ac3.InitializeSharedAudioStream(
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            chosen_period,
            mix_raw,
            None,
        )
    }
    .ok()?;

    let buf_ok = min_required_buffer_frames.is_none_or(|min_buf| {
        unsafe { client.GetBufferSize() }
            .map(|b| b >= min_buf)
            .unwrap_or(false)
    });
    if !buf_ok {
        return None;
    }

    Some((client, mix_fmt, channels, mix_rate, chosen_period))
}

fn try_initialize_shared_classic(
    device: &IMMDevice,
    min_required_buffer_frames: Option<u32>,
    use_raw: bool,
) -> Result<(IAudioClient, WasapiSampleFormat, u16, u32, u32), String> {
    let client = activate_audio_client(device)?;
    if use_raw && !try_enable_raw_stream_properties(&client) {
        return Err("RAW mode unsupported".to_string());
    }
    let mix_raw = unsafe { client.GetMixFormat() }
        .map_err(|e| format!("IAudioClient::GetMixFormat failed: {e}"))?;
    let _mix_guard = CoTaskMemBox(mix_raw);
    let (mix_fmt, channels, mix_rate) = parse_wave_format(mix_raw)?;

    let mut def_hns = 0i64;
    let _ = unsafe { client.GetDevicePeriod(Some(&mut def_hns), None) };
    let chosen_period = hns_to_frames(def_hns, mix_rate).max(64);
    let requested_buf_hns = min_required_buffer_frames
        .map(|f| frames_to_hns(f.saturating_mul(2), mix_rate))
        .unwrap_or(0);
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            requested_buf_hns,
            0,
            mix_raw,
            None,
        )
    }
    .map_err(|e| format_wasapi_error("IAudioClient::Initialize(Shared) failed", &e))?;

    Ok((client, mix_fmt, channels, mix_rate, chosen_period))
}

fn initialize_shared_client(
    device: &IMMDevice,
    desired_period_frames: u32,
    min_required_buffer_frames: Option<u32>,
) -> Result<(IAudioClient, WasapiSampleFormat, u16, u32, u32), String> {
    // Prefer IAudioClient3 with Raw Mode (bypasses Nahimic/Realtek APOs), then standard
    // IAudioClient3, then classic Shared Initialize (Raw -> standard).
    if let Some(res) =
        try_initialize_shared_ac3(device, desired_period_frames, min_required_buffer_frames, true)
    {
        return Ok(res);
    }
    if let Some(res) =
        try_initialize_shared_ac3(device, desired_period_frames, min_required_buffer_frames, false)
    {
        return Ok(res);
    }
    if let Ok(res) = try_initialize_shared_classic(device, min_required_buffer_frames, true) {
        return Ok(res);
    }
    try_initialize_shared_classic(device, min_required_buffer_frames, false)
}

fn initialize_client_common(
    device: &IMMDevice,
    mode: AudioMode,
    requested_sample_rate: u32,
    desired_period_frames: u32,
    preferred_sample_type: SampleType,
    allow_exclusive_fallback: bool,
) -> Result<InitializedClient, String> {
    let (
        client,
        actual_format,
        actual_channels,
        actual_rate,
        period_frames,
        actual_mode,
        fallback_reason,
    ) = match mode {
        AudioMode::Shared => {
            let (c, fmt, ch, rate, period) =
                initialize_shared_client(device, desired_period_frames, None)?;
            (c, fmt, ch, rate, period, AudioMode::Shared, None)
        }
        AudioMode::Exclusive => {
            let mut client = activate_audio_client(device)?;
            let mix_raw = unsafe { client.GetMixFormat() }
                .map_err(|e| format!("IAudioClient::GetMixFormat failed: {e}"))?;
            let _mix_guard = CoTaskMemBox(mix_raw);
            let (_, channels, _) = parse_wave_format(mix_raw)?;

            let (wfx, wasapi_fmt) = negotiate_exclusive_format(
                &client,
                requested_sample_rate,
                channels,
                preferred_sample_type,
            )
            .ok_or_else(|| {
                format!(
                    "Exclusive mode does not support {requested_sample_rate} Hz / {channels} ch"
                )
            })?;

            let mut min_hns = 0i64;
            unsafe { client.GetDevicePeriod(None, Some(&mut min_hns)) }
                .map_err(|e| format!("GetDevicePeriod failed: {e}"))?;
            let req_hns =
                frames_to_hns(desired_period_frames, requested_sample_rate).max(min_hns);

            let init_res = unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    req_hns,
                    req_hns,
                    &wfx.Format as *const WAVEFORMATEX,
                    None,
                )
            };

            let exclusive_result: Result<(IAudioClient, u32), windows_core::Error> = match init_res
            {
                Ok(()) => unsafe { client.GetBufferSize() }.map(|b| (client, b)),
                Err(e) if e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => {
                    let aligned_frames = unsafe { client.GetBufferSize() }.map_err(|e2| {
                        format!("GetBufferSize after alignment error failed: {e2}")
                    })?;
                    let aligned_hns = frames_to_hns(aligned_frames, requested_sample_rate);
                    // Microsoft WASAPI spec requires re-activating a fresh IAudioClient before retry.
                    client = activate_audio_client(device)?;
                    unsafe {
                        client.Initialize(
                            AUDCLNT_SHAREMODE_EXCLUSIVE,
                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                            aligned_hns,
                            aligned_hns,
                            &wfx.Format as *const WAVEFORMATEX,
                            None,
                        )
                    }
                    .map(|()| (client, aligned_frames))
                }
                Err(e) => Err(e),
            };

            match exclusive_result {
                Ok((excl_client, actual_period)) => (
                    excl_client,
                    wasapi_fmt,
                    channels,
                    requested_sample_rate,
                    actual_period,
                    AudioMode::Exclusive,
                    None,
                ),
                Err(err) => {
                    if allow_exclusive_fallback
                        && let Some(reason) = classify_exclusive_fallback(&err)
                    {
                        let (c, fmt, ch, rate, period) = initialize_shared_client(
                            device,
                            desired_period_frames,
                            Some(desired_period_frames),
                        )?;
                        (c, fmt, ch, rate, period, AudioMode::Shared, Some(reason))
                    } else {
                        return Err(format_wasapi_error(
                            "IAudioClient::Initialize(Exclusive) failed",
                            &err,
                        ));
                    }
                }
            }
        }
    };

    let event = OwnedHandle::new_event(false)?;
    unsafe { client.SetEventHandle(event.raw()) }
        .map_err(|e| format!("IAudioClient::SetEventHandle failed: {e}"))?;

    let buffer_frames =
        unsafe { client.GetBufferSize() }.map_err(|e| format!("GetBufferSize failed: {e}"))?;
    let latency_hns = unsafe { client.GetStreamLatency() }.unwrap_or(0);
    let stream_latency_frames = hns_to_frames(latency_hns, actual_rate);

    Ok(InitializedClient {
        audio_client: client,
        event,
        format: actual_format,
        channels: actual_channels,
        sample_rate: actual_rate,
        buffer_frames,
        period_frames,
        stream_latency_frames,
        actual_mode,
        fallback_reason,
    })
}

/// Opens and initializes a WASAPI render stream on the current COM-initialized thread.
pub fn open_render_stream(
    device_id: Option<&str>,
    mode: AudioMode,
    requested_sample_rate: u32,
    desired_period_frames: u32,
    preferred_sample_type: SampleType,
    allow_exclusive_fallback: bool,
) -> Result<ActiveRenderStream, String> {
    let enumerator = create_device_enumerator()?;
    let device = resolve_device(&enumerator, eRender, device_id)?;
    let init = initialize_client_common(
        &device,
        mode,
        requested_sample_rate,
        desired_period_frames,
        preferred_sample_type,
        allow_exclusive_fallback,
    )?;

    let render_client: IAudioRenderClient = unsafe { init.audio_client.GetService() }
        .map_err(|e| format!("GetService(IAudioRenderClient) failed: {e}"))?;

    let (audio_clock, clock_frequency) =
        match unsafe { init.audio_client.GetService::<IAudioClock>() } {
            Ok(clock) => {
                let freq = unsafe { clock.GetFrequency() }.unwrap_or(0);
                (Some(clock), freq)
            }
            Err(_) => (None, 0),
        };

    Ok(ActiveRenderStream {
        audio_client: init.audio_client,
        render_client,
        audio_clock,
        clock_frequency,
        event: init.event,
        format: init.format,
        channels: init.channels,
        sample_rate: init.sample_rate,
        buffer_frames: init.buffer_frames,
        period_frames: init.period_frames,
        stream_latency_frames: init.stream_latency_frames,
        mode: init.actual_mode,
        fallback_reason: init.fallback_reason,
    })
}

fn open_loopback_capture_stream(
    enumerator: &IMMDeviceEnumerator,
    target_render_id: Option<&str>,
    requested_sample_rate: u32,
) -> Result<ActiveCaptureStream, String> {
    let device = resolve_device(enumerator, eRender, target_render_id)?;
    let probe_client = activate_audio_client(&device)?;
    let mix_raw = unsafe { probe_client.GetMixFormat() }
        .map_err(|e| format!("IAudioClient::GetMixFormat (loopback) failed: {e}"))?;
    let _mix_guard = CoTaskMemBox(mix_raw);
    let (mix_fmt, channels, mix_rate) = parse_wave_format(mix_raw)?;
    let mut default_hns = 0i64;
    let _ = unsafe { probe_client.GetDevicePeriod(Some(&mut default_hns), None) };
    drop(probe_client);

    // Try initializing with AUTOCONVERTPCM when the render stream runs at a different sample rate
    // (Hybrid Exclusive output at 44.1/96 kHz + Shared loopback at 48 kHz), preferring EVENTCALLBACK
    // and falling back cleanly to timer-paced loopback if a driver rejects event-driven loopback.
    let need_src = requested_sample_rate > 0 && requested_sample_rate != mix_rate;
    let src_wfx = need_src.then(|| {
        build_extensible_format(requested_sample_rate, channels, WasapiSampleFormat::Float32)
    });

    let try_init = |use_src: bool, use_event: bool| -> Result<(IAudioClient, WasapiSampleFormat, u32), windows_core::Error> {
        let client = activate_audio_client(&device).map_err(|_| windows_core::Error::from_thread())?;
        let mut flags = AUDCLNT_STREAMFLAGS_LOOPBACK;
        if use_event {
            flags |= AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        }
        let (wfx_ptr, actual_fmt, actual_rate) = if use_src && let Some(ref wfx) = src_wfx {
            flags |= AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            (
                &wfx.Format as *const WAVEFORMATEX,
                WasapiSampleFormat::Float32,
                requested_sample_rate,
            )
        } else {
            (mix_raw as *const WAVEFORMATEX, mix_fmt, mix_rate)
        };
        unsafe {
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, wfx_ptr, None)?;
        }
        Ok((client, actual_fmt, actual_rate))
    };

    let mut attempts: Vec<(bool, bool)> = Vec::with_capacity(4);
    if need_src {
        attempts.push((true, true));
        attempts.push((true, false));
    }
    attempts.push((false, true));
    attempts.push((false, false));

    let mut initialized = None;
    let mut last_err = None;
    for (use_src, use_event) in attempts {
        match try_init(use_src, use_event) {
            Ok((client, fmt, rate)) => {
                initialized = Some((client, fmt, rate, use_event));
                break;
            }
            Err(err) => last_err = Some(err),
        }
    }

    let (client, actual_format, actual_rate, use_event) = initialized.ok_or_else(|| {
        match last_err {
            Some(e) => format_wasapi_error("IAudioClient::Initialize(Loopback) failed", &e),
            None => "IAudioClient::Initialize(Loopback) failed".to_string(),
        }
    })?;

    let event = if use_event {
        let ev = OwnedHandle::new_event(false)?;
        unsafe { client.SetEventHandle(ev.raw()) }
            .map_err(|e| format!("IAudioClient::SetEventHandle (loopback) failed: {e}"))?;
        Some(ev)
    } else {
        None
    };

    let buffer_frames =
        unsafe { client.GetBufferSize() }.map_err(|e| format!("GetBufferSize (loopback) failed: {e}"))?;
    let period_frames = hns_to_frames(default_hns, actual_rate).max(64);
    let latency_hns = unsafe { client.GetStreamLatency() }.unwrap_or(0);
    let stream_latency_frames = hns_to_frames(latency_hns, actual_rate);

    let capture_client: IAudioCaptureClient = unsafe { client.GetService() }
        .map_err(|e| format!("GetService(IAudioCaptureClient loopback) failed: {e}"))?;

    // Start the lightweight silent render keepalive so Windows clocks loopback even during silence.
    let keepalive = LoopbackKeepalive::start(&device, mix_raw);

    Ok(ActiveCaptureStream {
        audio_client: client,
        capture_client,
        event,
        keepalive,
        is_loopback: true,
        format: actual_format,
        channels,
        sample_rate: actual_rate,
        buffer_frames,
        period_frames,
        stream_latency_frames,
        mode: AudioMode::Shared,
        fallback_reason: None,
    })
}

/// Opens and initializes a WASAPI capture or loopback stream on the current COM-initialized thread.
pub fn open_capture_stream(
    device_id: Option<&str>,
    mode: AudioMode,
    requested_sample_rate: u32,
    desired_period_frames: u32,
    preferred_sample_type: SampleType,
    allow_exclusive_fallback: bool,
) -> Result<ActiveCaptureStream, String> {
    let enumerator = create_device_enumerator()?;
    match parse_input_source(device_id) {
        InputSource::LoopbackDefault => {
            return open_loopback_capture_stream(&enumerator, None, requested_sample_rate);
        }
        InputSource::LoopbackDevice(target_id) => {
            return open_loopback_capture_stream(
                &enumerator,
                Some(target_id),
                requested_sample_rate,
            );
        }
        InputSource::Disabled | InputSource::Capture(_) => {}
    }

    let device = resolve_device(&enumerator, eCapture, device_id)?;
    let init = initialize_client_common(
        &device,
        mode,
        requested_sample_rate,
        desired_period_frames,
        preferred_sample_type,
        allow_exclusive_fallback,
    )?;

    let capture_client: IAudioCaptureClient = unsafe { init.audio_client.GetService() }
        .map_err(|e| format!("GetService(IAudioCaptureClient) failed: {e}"))?;

    Ok(ActiveCaptureStream {
        audio_client: init.audio_client,
        capture_client,
        event: Some(init.event),
        keepalive: None,
        is_loopback: false,
        format: init.format,
        channels: init.channels,
        sample_rate: init.sample_rate,
        buffer_frames: init.buffer_frames,
        period_frames: init.period_frames,
        stream_latency_frames: init.stream_latency_frames,
        mode: init.actual_mode,
        fallback_reason: init.fallback_reason,
    })
}

#[cfg(test)]
pub(crate) static LIVE_AUDIO_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn period_alignment_respects_bounds_and_fundamental() {
        assert_eq!(align_period_frames(128, 128, 480, 128), 128);
        assert_eq!(align_period_frames(100, 128, 480, 16), 128);
        assert_eq!(align_period_frames(200, 128, 480, 48), 192);
        assert_eq!(align_period_frames(9999, 128, 480, 48), 480);
    }

    #[test]
    fn hns_frame_conversions() {
        assert_eq!(frames_to_hns(480, 48_000), 100_000);
        assert_eq!(hns_to_frames(100_000, 48_000), 480);
    }

    #[test]
    fn exclusive_fallback_error_classification() {
        let in_use = windows_core::Error::from_hresult(AUDCLNT_E_DEVICE_IN_USE);
        assert_eq!(
            classify_exclusive_fallback(&in_use),
            Some(ExclusiveFallbackReason::DeviceInUse)
        );

        let disallowed = windows_core::Error::from_hresult(AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED);
        assert_eq!(
            classify_exclusive_fallback(&disallowed),
            Some(ExclusiveFallbackReason::ExclusiveNotAllowed)
        );

        let invalidated = windows_core::Error::from_hresult(AUDCLNT_E_DEVICE_INVALIDATED);
        assert_eq!(classify_exclusive_fallback(&invalidated), None);
    }

    #[test]
    fn enumerate_windows_endpoints_smoke() {
        let list = enumerate_endpoints().expect("enumerate WASAPI endpoints");
        for ep in &list {
            assert!(!ep.id.is_empty());
            assert!(!ep.name.is_empty());
        }
    }

    #[test]
    fn loopback_stream_delivers_packets_with_silent_keepalive() {
        let _audio_guard = LIVE_AUDIO_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _com = ComGuard::new_mta().expect("COM init");
        let list = enumerate_endpoints().expect("enumerate");
        if !list
            .iter()
            .any(|e| e.direction == drypath_common::EndpointDirection::Output)
        {
            // Headless CI machine with no active audio render endpoints: skip gracefully.
            return;
        }

        let stream = match open_capture_stream(
            Some(drypath_common::LOOPBACK_DEFAULT_ID),
            AudioMode::Shared,
            48_000,
            128,
            SampleType::Float32,
            false,
        ) {
            Ok(s) => s,
            Err(err) if err.contains("AUDCLNT_E_DEVICE_IN_USE") => {
                eprintln!("Skipping live loopback test: default render device locked exclusively ({err})");
                return;
            }
            Err(err) => panic!("open default loopback stream: {err}"),
        };

        assert!(stream.is_loopback);
        assert_eq!(stream.mode, AudioMode::Shared);
        assert!(stream.channels >= 1);
        assert!(stream.keepalive.is_some());

        unsafe { stream.audio_client.Start() }.expect("start loopback stream");

        let mut total_frames = 0u64;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(600);
        while std::time::Instant::now() < deadline && total_frames < 256 {
            if let Some(ref ka) = stream.keepalive {
                ka.pump_silence();
            }
            if let Some(ref ev) = stream.event {
                unsafe {
                    windows::Win32::System::Threading::WaitForSingleObject(ev.raw(), 50);
                }
            } else {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            while let Ok(pkt) = unsafe { stream.capture_client.GetNextPacketSize() } {
                if pkt == 0 {
                    break;
                }
                let mut ptr = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                if unsafe {
                    stream
                        .capture_client
                        .GetBuffer(&mut ptr, &mut frames, &mut flags, None, None)
                }
                .is_ok()
                {
                    total_frames += frames as u64;
                    let _ = unsafe { stream.capture_client.ReleaseBuffer(frames) };
                } else {
                    break;
                }
            }
        }

        let _ = unsafe { stream.audio_client.Stop() };
        assert!(
            total_frames >= 256,
            "expected silent keepalive to keep loopback delivering frames, got {total_frames}"
        );
    }
}
